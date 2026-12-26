//! Local owner-controlled intake. Closing intake never cancels admitted work.
//! Counts describe this worker, not physical GPU residency or utilization.
use serde::Serialize;
use std::sync::{Arc, Mutex, MutexGuard};

#[derive(Clone)]
pub struct Admission(Arc<Mutex<State>>);

#[derive(Clone, Debug, Serialize)]
pub struct State {
    pub accepting_new_work: bool,
    #[serde(skip)]
    pub accepting_shared_work: bool,
    #[serde(skip)]
    shared_epoch: u64,
    pub queued: usize,
    pub active: usize,
    pub queue_capacity: usize,
    pub accepted: u64,
    pub completed: u64,
    pub failed: u64,
    pub canceled_before_start: u64,
    pub rejected_draining: u64,
    pub rejected_queue: u64,
}

#[derive(Debug)]
pub struct Draining;

impl std::fmt::Display for Draining {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("node intake is draining; no new inference or preload admitted")
    }
}
impl std::error::Error for Draining {}

#[derive(Debug)]
pub struct SharedClosed;
impl std::fmt::Display for SharedClosed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("shared worker consent is closed; explicit owner resume required")
    }
}
impl std::error::Error for SharedClosed {}

#[derive(Clone, Copy)]
enum Stage {
    Queued,
    Active,
    Finished,
}

pub struct Ticket {
    owner: Admission,
    stage: Stage,
}

impl Admission {
    pub fn new(queue_capacity: usize) -> Self {
        Self(Arc::new(Mutex::new(State {
            accepting_new_work: true,
            accepting_shared_work: false,
            shared_epoch: 0,
            queued: 0,
            active: 0,
            queue_capacity,
            accepted: 0,
            completed: 0,
            failed: 0,
            canceled_before_start: 0,
            rejected_draining: 0,
            rejected_queue: 0,
        })))
    }

    pub fn lock(&self) -> MutexGuard<'_, State> {
        // No external/user code is executed while holding this lock.
        self.0.lock().unwrap()
    }

    pub fn snapshot(&self) -> State {
        self.lock().clone()
    }

    pub fn set_accepting(&self, accepting: bool) -> State {
        let mut state = self.lock();
        state.accepting_new_work = accepting;
        if !accepting {
            Self::revoke_locked(&mut state);
        }
        state.clone()
    }

    pub(crate) fn revoke_locked(state: &mut State) {
        state.accepting_shared_work = false;
        state.shared_epoch = state.shared_epoch.wrapping_add(1);
    }

    pub fn revoke_shared(&self) -> State {
        let mut state = self.lock();
        Self::revoke_locked(&mut state);
        state.clone()
    }

    /// Explicit owner activation begins closed. A pause/revocation occurring
    /// while verification or warm-up is running invalidates this epoch.
    pub fn begin_shared_activation(&self) -> Result<u64, Draining> {
        let mut state = self.lock();
        if !state.accepting_new_work {
            return Err(Draining);
        }
        Self::revoke_locked(&mut state);
        Ok(state.shared_epoch)
    }

    pub fn finish_shared_activation(&self, epoch: u64) -> bool {
        let mut state = self.lock();
        if !state.accepting_new_work || state.shared_epoch != epoch {
            return false;
        }
        state.accepting_shared_work = true;
        true
    }

    /// Use under the same admission lock as queue reservation and try_send.
    /// Stale readiness or a concurrent revoke cannot admit new shared work.
    pub fn require_activation(&self, state: &mut State, epoch: u64) -> Result<(), SharedClosed> {
        if !state.accepting_new_work || state.accepting_shared_work || state.shared_epoch != epoch {
            state.rejected_draining = state.rejected_draining.saturating_add(1);
            return Err(SharedClosed);
        }
        Ok(())
    }

    pub fn shared_ready(&self, epoch: u64) -> bool {
        let state = self.lock();
        state.accepting_new_work && state.accepting_shared_work && state.shared_epoch == epoch
    }

    pub fn require_shared(&self, state: &mut State, epoch: u64) -> Result<(), SharedClosed> {
        if !state.accepting_new_work || !state.accepting_shared_work || state.shared_epoch != epoch
        {
            state.rejected_draining = state.rejected_draining.saturating_add(1);
            return Err(SharedClosed);
        }
        Ok(())
    }

    /// Reserve while holding the same lock as the intake switch; caller must
    /// retain the lock through try_send. If sending fails, mark the ticket
    /// rejected under this guard before dropping it. A worker can only transition after.
    pub fn reserve(&self, state: &mut State) -> Result<Ticket, Draining> {
        if !state.accepting_new_work {
            state.rejected_draining = state.rejected_draining.saturating_add(1);
            return Err(Draining);
        }
        state.queued += 1;
        Ok(Ticket {
            owner: self.clone(),
            stage: Stage::Queued,
        })
    }
}

impl Ticket {
    pub fn start(&mut self) {
        let mut state = self.owner.lock();
        state.queued -= 1;
        state.active += 1;
        self.stage = Stage::Active;
    }

    pub fn finish(&mut self, succeeded: bool) {
        let mut state = self.owner.lock();
        state.active -= 1;
        if succeeded {
            state.completed = state.completed.saturating_add(1);
        } else {
            state.failed = state.failed.saturating_add(1);
        }
        self.stage = Stage::Finished;
    }

    /// Call only after try_send failed with the original held intake lock.
    pub fn reject_queue(&mut self, state: &mut State) {
        state.queued -= 1;
        state.rejected_queue = state.rejected_queue.saturating_add(1);
        self.stage = Stage::Finished;
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        match self.stage {
            Stage::Queued => {
                let mut state = self.owner.lock();
                state.queued -= 1;
                state.canceled_before_start = state.canceled_before_start.saturating_add(1);
            }
            Stage::Active => {
                let mut state = self.owner.lock();
                state.active -= 1;
                state.failed = state.failed.saturating_add(1);
            }
            Stage::Finished => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intake_close_preserves_admitted_work_and_resume() {
        let gate = Admission::new(2);
        let mut a = {
            let mut state = gate.lock();
            let ticket = gate.reserve(&mut state).unwrap();
            state.accepted += 1;
            ticket
        };
        let mut b = {
            let mut state = gate.lock();
            let ticket = gate.reserve(&mut state).unwrap();
            state.accepted += 1;
            ticket
        };
        a.start();
        let closed = gate.set_accepting(false);
        assert_eq!((closed.active, closed.queued), (1, 1));
        assert!(!closed.accepting_new_work);
        {
            let mut state = gate.lock();
            assert!(gate.reserve(&mut state).is_err());
        }
        a.finish(true);
        b.start();
        b.finish(true);
        let state = gate.snapshot();
        assert_eq!((state.active, state.queued, state.completed), (0, 0, 2));
        assert_eq!(state.rejected_draining, 1);
        assert!(gate.set_accepting(true).accepting_new_work);
    }

    #[test]
    fn queue_rejection_and_drop_do_not_leak_counts() {
        let gate = Admission::new(1);
        let mut rejected = {
            let mut state = gate.lock();
            gate.reserve(&mut state).unwrap()
        };
        rejected.reject_queue(&mut gate.lock());
        drop(rejected);
        let canceled = {
            let mut state = gate.lock();
            let ticket = gate.reserve(&mut state).unwrap();
            state.accepted += 1;
            ticket
        };
        drop(canceled);
        let state = gate.snapshot();
        assert_eq!((state.active, state.queued), (0, 0));
        assert_eq!(state.accepted, 1);
        assert_eq!(state.canceled_before_start, 1);
        assert_eq!(state.rejected_queue, 1);
    }
    #[test]
    fn shared_consent_starts_closed_and_local_resume_does_not_open_it() {
        let gate = Admission::new(2);
        assert!(gate.snapshot().accepting_new_work);
        assert!(!gate.snapshot().accepting_shared_work);
        assert!(gate.require_shared(&mut gate.lock(), 0).is_err());
        let epoch = gate.begin_shared_activation().unwrap();
        assert!(!gate.snapshot().accepting_shared_work);
        assert!(gate.finish_shared_activation(epoch));
        let mut ticket = {
            let mut state = gate.lock();
            gate.require_shared(&mut state, epoch).unwrap();
            let ticket = gate.reserve(&mut state).unwrap();
            state.accepted += 1;
            ticket
        };
        gate.set_accepting(false);
        gate.set_accepting(true);
        assert!(gate.snapshot().accepting_new_work);
        assert!(!gate.snapshot().accepting_shared_work);
        assert!(gate.require_shared(&mut gate.lock(), epoch).is_err());
        ticket.start();
        ticket.finish(true);
        assert_eq!(gate.snapshot().completed, 1);
        assert!(!Admission::new(2).snapshot().accepting_shared_work);
    }

    #[test]
    fn revoke_during_warmup_invalidates_activation_epoch() {
        let gate = Admission::new(2);
        let old = gate.begin_shared_activation().unwrap();
        gate.revoke_shared();
        assert!(gate.require_activation(&mut gate.lock(), old).is_err());
        assert!(!gate.finish_shared_activation(old));
        let old = gate.begin_shared_activation().unwrap();
        gate.set_accepting(false);
        gate.set_accepting(true);
        assert!(!gate.finish_shared_activation(old));
        let current = gate.begin_shared_activation().unwrap();
        assert!(gate.finish_shared_activation(current));
        gate.revoke_shared();
        assert!(!gate.finish_shared_activation(current));
        let renewed = gate.begin_shared_activation().unwrap();
        assert!(gate.finish_shared_activation(renewed));
        assert!(gate.require_shared(&mut gate.lock(), current).is_err());
        assert!(gate.shared_ready(renewed));
    }
}

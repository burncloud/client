use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

/// One pacer per direction, shared by every job. A cancelled waiter releases
/// its place without leaving a future reservation against another download.
pub(super) struct Limits {
    pub rate: u64,
    gate: tokio::sync::Mutex<Option<tokio::time::Instant>>,
}
impl Limits {
    pub fn new(rate: u64) -> Self {
        Self {
            rate,
            gate: tokio::sync::Mutex::new(None),
        }
    }
    pub async fn pace(&self, n: u64) {
        if self.rate > 0 {
            let mut last = self.gate.lock().await;
            let cost = Duration::from_secs_f64(n as f64 / self.rate as f64);
            // The previous piece's transmission and disk time count towards
            // the interval. Credit at most one piece after a long idle period.
            let due = last.unwrap_or_else(tokio::time::Instant::now) + cost;
            if due > tokio::time::Instant::now() {
                tokio::time::sleep_until(due).await;
            }
            *last = Some(tokio::time::Instant::now());
        }
    }
}

#[derive(Default)]
struct History {
    active: BTreeMap<u64, Value>,
    last: Option<Value>,
}
#[derive(Default)]
pub(super) struct Stats {
    pub uploaded: AtomicU64,
    pub downloaded: AtomicU64,
    next: AtomicU64,
    history: Arc<Mutex<History>>,
}
impl Stats {
    pub fn snapshots(&self) -> (Vec<Value>, Option<Value>) {
        let s = self.history.lock().unwrap();
        (s.active.values().cloned().collect(), s.last.clone())
    }
    pub fn begin(&self, name: &str, digest: &str, size: u64) -> Progress {
        let progress = Progress {
            id: self.next.fetch_add(1, Ordering::Relaxed),
            history: self.history.clone(),
            start: Instant::now(),
            model: name.into(),
            digest: digest.into(),
            size,
            origin: 0,
            reused: 0,
            sources: BTreeMap::new(),
            retries: 0,
            hedges: 0,
            finished: false,
        };
        progress.update("finding peers");
        progress
    }
}
pub(super) struct Progress {
    id: u64,
    history: Arc<Mutex<History>>,
    start: Instant,
    model: String,
    digest: String,
    size: u64,
    pub origin: u64,
    pub reused: u64,
    pub sources: BTreeMap<String, (String, u64)>,
    pub retries: u32,
    pub hedges: u32,
    pub finished: bool,
}
impl Progress {
    pub fn update(&self, status: &str) -> Value {
        let mut peer_bytes = 0;
        let sources = self
            .sources
            .iter()
            .map(|(node, (route, n))| {
                peer_bytes += n;
                json!({"node_id":node,"route":route,"bytes":n})
            })
            .collect::<Vec<_>>();
        let transfer = peer_bytes + self.origin;
        let elapsed = self.start.elapsed().as_secs_f64().max(0.001);
        let v = json!({"model":self.model,"digest":self.digest,"total":self.size,"completed":transfer+self.reused,
            "peer_bytes":peer_bytes,"origin_bytes":self.origin,"reused_bytes":self.reused,
            "retries":self.retries,"hedges":self.hedges,"sources":sources,"peers":sources.len(),"speed_bps":(transfer as f64/elapsed) as u64,
            "elapsed_ms":self.start.elapsed().as_millis() as u64,"status":status});
        self.history
            .lock()
            .unwrap()
            .active
            .insert(self.id, v.clone());
        v
    }
}
impl Drop for Progress {
    fn drop(&mut self) {
        self.update(if self.finished {
            "success"
        } else {
            "interrupted"
        });
        let mut s = self.history.lock().unwrap();
        s.last = s.active.remove(&self.id);
    }
}

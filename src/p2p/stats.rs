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
    sources: BTreeMap<String, RouteSamples>,
    pub retries: u32,
    pub hedges: u32,
    pub finished: bool,
}
/// Verified payload bytes classified by the route sampled when each piece
/// completes. A sample is not packet-level accounting: the selected path can
/// change while a piece is in flight, and the route reader can return unknown.
#[derive(Default)]
struct RouteSamples {
    last: &'static str,
    direct: u64,
    relay: u64,
    unknown: u64,
}
impl RouteSamples {
    fn record(&mut self, route: &str, bytes: u64) {
        self.last = match route {
            "direct" => {
                self.direct += bytes;
                "direct"
            }
            "relay" => {
                self.relay += bytes;
                "relay"
            }
            _ => {
                self.unknown += bytes;
                "unknown"
            }
        };
    }
    fn total(&self) -> u64 {
        self.direct + self.relay + self.unknown
    }
    fn observed(&self) -> &'static str {
        if self.direct > 0 && self.relay > 0 {
            "mixed"
        } else if self.unknown > 0 || self.total() == 0 {
            "unknown"
        } else if self.direct > 0 {
            "direct"
        } else {
            "relay"
        }
    }
}
impl Progress {
    /// Record only a successfully verified, newly written piece.
    pub fn record_peer(&mut self, node: String, route: &str, bytes: u64) {
        self.sources.entry(node).or_default().record(route, bytes);
    }
    pub fn update(&self, status: &str) -> Value {
        let mut peer_bytes = 0;
        let sources = self
            .sources
            .iter()
            .map(|(node, samples)| {
                let bytes = samples.total();
                peer_bytes += bytes;
                json!({"node_id":node,"route":samples.observed(),"last_route":samples.last,"bytes":bytes,
                    "sampled_route_bytes":{"direct":samples.direct,"relay":samples.relay,"unknown":samples.unknown}})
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_switch_does_not_relabel_prior_verified_bytes() {
        let stats = Stats::default();
        let mut p = stats.begin("model", "digest", 100);
        p.reused = 11;
        p.origin = 13;
        p.record_peer("a".into(), "relay", 20);
        let first = p.update("downloading");
        assert_eq!(first["sources"][0]["route"], "relay");
        p.record_peer("a".into(), "direct", 25);
        p.record_peer("b".into(), "direct", 31);
        let second = p.update("downloading");
        let a = &second["sources"][0];
        assert_eq!(a["route"], "mixed");
        assert_eq!(a["last_route"], "direct");
        assert_eq!(a["bytes"], 45);
        assert_eq!(
            a["sampled_route_bytes"],
            json!({"direct":25,"relay":20,"unknown":0})
        );
        assert_eq!(second["sources"][1]["route"], "direct");
        assert_eq!(second["peer_bytes"], 76);
        assert_eq!(second["completed"], 100);
        p.finished = true;
        drop(p);
        let (active, last) = stats.snapshots();
        assert!(active.is_empty());
        assert_eq!(last.unwrap()["sources"], second["sources"]);
    }

    #[test]
    fn unknown_route_sample_is_not_attributed_to_direct_or_relay() {
        let stats = Stats::default();
        let mut p = stats.begin("model", "digest", 100);
        p.record_peer("a".into(), "direct", 4);
        p.record_peer("a".into(), "unknown", 6);
        p.record_peer("a".into(), "direct", 10);
        let sample = p.update("downloading");
        let a = &sample["sources"][0];
        assert_eq!(a["route"], "unknown");
        assert_eq!(a["last_route"], "direct");
        assert_eq!(
            a["sampled_route_bytes"],
            json!({"direct":14,"relay":0,"unknown":6})
        );
        assert_eq!(a["bytes"], 20);
        assert_eq!(sample["peer_bytes"], 20);
        p.record_peer("a".into(), "relay", 7);
        let a = &p.update("downloading")["sources"][0];
        assert_eq!(a["route"], "mixed");
        assert_eq!(a["last_route"], "relay");
        assert_eq!(a["bytes"], 27);
    }
}

use hyperdeck_core::paths::now_unix_ms;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

pub const MAX_EVENTS: usize = 20;
pub const REPLAY_WINDOW: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BridgeEvent {
    pub seq: i64,
    pub name: String,
    pub text: String,
    #[serde(skip)]
    pub origin: Option<String>,
    #[serde(skip)]
    pub at_ms: i64,
}

#[derive(Clone)]
struct QueuedEvent {
    event: BridgeEvent,
    published_at: Instant,
}

struct StreamInner {
    events: VecDeque<QueuedEvent>,
    seq: i64,
}

pub struct BridgeStream {
    inner: Mutex<StreamInner>,
    tx: broadcast::Sender<()>,
    now_override: Option<Arc<dyn Fn() -> (Instant, i64) + Send + Sync>>,
}

impl BridgeStream {
    pub fn new() -> Arc<Self> {
        let (tx, _) = broadcast::channel(64);
        Arc::new(Self {
            inner: Mutex::new(StreamInner {
                events: VecDeque::with_capacity(MAX_EVENTS + 1),
                seq: 0,
            }),
            tx,
            now_override: None,
        })
    }

    pub fn with_clock<F>(clock: F) -> Arc<Self>
    where
        F: Fn() -> (Instant, i64) + Send + Sync + 'static,
    {
        let (tx, _) = broadcast::channel(64);
        Arc::new(Self {
            inner: Mutex::new(StreamInner {
                events: VecDeque::with_capacity(MAX_EVENTS + 1),
                seq: 0,
            }),
            tx,
            now_override: Some(Arc::new(clock)),
        })
    }

    fn clock_now(&self) -> (Instant, i64) {
        match &self.now_override {
            Some(f) => f(),
            None => (Instant::now(), now_unix_ms()),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<()> {
        self.tx.subscribe()
    }

    pub fn seq(&self) -> i64 {
        self.inner.lock().unwrap().seq
    }

    pub fn publish(&self, name: &str, text: &str, origin: Option<&str>) -> BridgeEvent {
        let (now_inst, now_ms) = self.clock_now();
        let ev = {
            let mut guard = self.inner.lock().unwrap();
            guard.seq += 1;
            let e = BridgeEvent {
                seq: guard.seq,
                name: name.to_string(),
                text: text.to_string(),
                origin: origin.map(str::to_string),
                at_ms: now_ms,
            };
            Self::remove_expired(&mut guard.events, now_inst);
            guard.events.push_back(QueuedEvent {
                event: e.clone(),
                published_at: now_inst,
            });
            while guard.events.len() > MAX_EVENTS {
                guard.events.pop_front();
            }
            e
        };
        let _ = self.tx.send(());
        ev
    }

    pub fn since(&self, seq: i64, for_device: Option<&str>) -> Vec<BridgeEvent> {
        let (now_inst, _) = self.clock_now();
        let mut guard = self.inner.lock().unwrap();
        Self::remove_expired(&mut guard.events, now_inst);
        Self::events_after(&guard.events, seq, for_device)
    }

    pub fn resume(
        &self,
        last_event_id: Option<i64>,
        for_device: Option<&str>,
    ) -> (i64, Vec<BridgeEvent>) {
        let (now_inst, _) = self.clock_now();
        let mut guard = self.inner.lock().unwrap();
        Self::remove_expired(&mut guard.events, now_inst);
        match last_event_id {
            Some(last) if last <= guard.seq => {
                (guard.seq, Self::events_after(&guard.events, last, for_device))
            }
            _ => (guard.seq, Vec::new()),
        }
    }

    pub fn still_queued(&self, seq: i64) -> bool {
        let (now_inst, _) = self.clock_now();
        let mut guard = self.inner.lock().unwrap();
        Self::remove_expired(&mut guard.events, now_inst);
        guard.events.iter().any(|e| e.event.seq == seq)
    }

    pub fn prune_expired(&self) {
        let (now_inst, _) = self.clock_now();
        let mut guard = self.inner.lock().unwrap();
        Self::remove_expired(&mut guard.events, now_inst);
    }

    pub fn clear(&self) {
        let mut guard = self.inner.lock().unwrap();
        guard.events.clear();
    }

    fn events_after(
        events: &VecDeque<QueuedEvent>,
        seq: i64,
        device: Option<&str>,
    ) -> Vec<BridgeEvent> {
        events
            .iter()
            .map(|q| &q.event)
            .filter(|e| {
                e.seq > seq && device.is_none_or(|d| e.origin.as_deref() != Some(d))
            })
            .cloned()
            .collect()
    }

    fn remove_expired(events: &mut VecDeque<QueuedEvent>, now: Instant) {
        while let Some(front) = events.front() {
            if now.saturating_duration_since(front.published_at) >= REPLAY_WINDOW {
                events.pop_front();
            } else {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_filters_own_device_and_handles_restart_and_expiry() {
        let base = Instant::now();
        let offset = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let o2 = offset.clone();
        let stream = BridgeStream::with_clock(move || {
            let ms = o2.load(std::sync::atomic::Ordering::Acquire);
            (base + Duration::from_millis(ms), 1_000_000 + ms as i64)
        });

        stream.publish("clipboard", "from-mac", None);
        stream.publish("clipboard", "from-devA", Some("devA"));
        stream.publish("clipboard", "from-devB", Some("devB"));

        // Resume from seq 0 for devA omits devA's own event
        let (seq, replay) = stream.resume(Some(0), Some("devA"));
        assert_eq!(seq, 3);
        let texts: Vec<&str> = replay.iter().map(|e| e.text.as_str()).collect();
        assert_eq!(texts, vec!["from-mac", "from-devB"]);

        // Last-Event-ID > current seq (previous agent run) returns empty replay from current seq
        let (seq2, replay2) = stream.resume(Some(99), Some("devA"));
        assert_eq!(seq2, 3);
        assert!(replay2.is_empty());

        // Past ReplayWindow expires events
        offset.store(125_000, std::sync::atomic::Ordering::Release);
        assert!(!stream.still_queued(1));
        assert!(stream.since(0, None).is_empty());
    }
}

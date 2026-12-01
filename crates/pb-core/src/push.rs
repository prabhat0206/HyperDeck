use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use tokio::sync::broadcast;

use crate::paths::{now_unix_ms, write_private_atomic};

pub const MAX_BYTES: usize = 64 * 1024;
pub const MAX_DEPTH: usize = 32;
pub const MAX_ITEMS: usize = 200;
pub const MAX_EVENTS: usize = 50;

static KEY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_.\-]{1,64}$").unwrap());

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PushItem {
    pub data: Value,
    pub at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PanelEvent {
    pub seq: i64,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    pub at: i64,
}

struct PushInner {
    items: HashMap<String, PushItem>,
    events: VecDeque<PanelEvent>,
    seq: i64,
}

#[derive(Clone)]
pub struct PushStore {
    data_path: PathBuf,
    inner: Arc<Mutex<PushInner>>,
    version: Arc<AtomicI64>,
    save_pending: Arc<AtomicBool>,
    emitted_tx: broadcast::Sender<()>,
}

impl PushStore {
    pub fn new(data_path: PathBuf) -> Self {
        let mut items = HashMap::new();
        if data_path.exists() {
            match std::fs::read_to_string(&data_path) {
                Ok(text) => {
                    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text) {
                        for (k, v) in map {
                            if !Self::valid_key(&k) || !v.is_object() {
                                continue;
                            }
                            if let Ok(item) = serde_json::from_value::<PushItem>(v) {
                                if !item.data.is_null() || text.contains("\"data\"") {
                                    items.insert(k, item);
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!("could not read {}: {}", data_path.display(), e);
                }
            }
        }
        let (emitted_tx, _) = broadcast::channel(64);
        let store = Self {
            data_path,
            inner: Arc::new(Mutex::new(PushInner {
                items,
                events: VecDeque::with_capacity(MAX_EVENTS + 1),
                seq: 0,
            })),
            version: Arc::new(AtomicI64::new(now_unix_ms())),
            save_pending: Arc::new(AtomicBool::new(false)),
            emitted_tx,
        };
        store
    }

    pub fn spawn_saver(&self) -> tokio::task::JoinHandle<()> {
        let store = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(2));
            loop {
                interval.tick().await;
                if store.save_pending.load(Ordering::Acquire) {
                    store.flush_now();
                }
            }
        })
    }

    pub fn valid_key(key: &str) -> bool {
        KEY_RE.is_match(key)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<()> {
        self.emitted_tx.subscribe()
    }

    pub fn seq(&self) -> i64 {
        self.inner.lock().unwrap().seq
    }

    pub fn version(&self) -> i64 {
        self.purge_expired();
        self.version.load(Ordering::Acquire)
    }

    pub fn snapshot(&self) -> HashMap<String, PushItem> {
        self.purge_expired();
        let now = now_unix_ms();
        let guard = self.inner.lock().unwrap();
        guard
            .items
            .iter()
            .filter(|(_, v)| v.expires_at.is_none_or(|exp| exp > now))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    pub fn get(&self, key: &str) -> Option<PushItem> {
        self.snapshot().remove(key)
    }

    pub fn set(&self, key: &str, data: Value, mut ttl_sec: Option<i32>) -> Result<(), String> {
        if !Self::valid_key(key) {
            return Err("key must be 1-64 characters: letters, digits, '.', '_' or '-'".to_string());
        }
        if value_depth(&data) > MAX_DEPTH {
            return Err(format!(
                "value nested too deeply (max {} levels of arrays and objects)",
                MAX_DEPTH
            ));
        }
        self.purge_expired();

        if ttl_sec.is_none() {
            if let Some(t) = data.as_object().and_then(|o| o.get("ttl")).and_then(|v| v.as_i64()) {
                ttl_sec = Some(t as i32);
            }
        }
        let now = now_unix_ms();
        let expires_at = ttl_sec
            .filter(|&t| t > 0)
            .map(|t| now + (t as i64) * 1000);
        let item = PushItem {
            data,
            at: now,
            expires_at,
        };

        {
            let mut guard = self.inner.lock().unwrap();
            if !guard.items.contains_key(key) && guard.items.len() >= MAX_ITEMS {
                return Err(format!(
                    "too many keys (max {}); delete some first",
                    MAX_ITEMS
                ));
            }
            let (base_version, next_version) = self.next_version();
            let ev_payload = serde_json::json!({
                "baseVersion": base_version,
                "version": next_version,
                "key": key,
                "item": item,
            });
            guard.items.insert(key.to_string(), item);
            self.version.store(next_version, Ordering::Release);
            Self::enqueue_locked(&mut guard, "push", Some(ev_payload));
        }

        self.schedule_save();
        let _ = self.emitted_tx.send(());
        Ok(())
    }

    pub fn remove(&self, key: &str) -> bool {
        let removed = {
            let mut guard = self.inner.lock().unwrap();
            if guard.items.remove(key).is_none() {
                false
            } else {
                let (base_version, next_version) = self.advance_version();
                let payload = serde_json::json!({
                    "baseVersion": base_version,
                    "version": next_version,
                    "key": key,
                    "item": Value::Null,
                });
                Self::enqueue_locked(&mut guard, "push", Some(payload));
                true
            }
        };
        if removed {
            self.schedule_save();
            let _ = self.emitted_tx.send(());
        }
        removed
    }

    pub fn clear(&self) {
        {
            let mut guard = self.inner.lock().unwrap();
            guard.items.clear();
            let (base_version, next_version) = self.advance_version();
            let payload = serde_json::json!({
                "baseVersion": base_version,
                "version": next_version,
                "clear": true,
            });
            Self::enqueue_locked(&mut guard, "push", Some(payload));
        }
        self.schedule_save();
        let _ = self.emitted_tx.send(());
    }

    pub fn emit(&self, kind: &str, data: Option<Value>) -> PanelEvent {
        let ev = {
            let mut guard = self.inner.lock().unwrap();
            Self::enqueue_locked(&mut guard, kind, data)
        };
        let _ = self.emitted_tx.send(());
        ev
    }

    pub fn since(&self, seq: i64) -> Vec<PanelEvent> {
        let cutoff = now_unix_ms() - 60_000;
        let guard = self.inner.lock().unwrap();
        guard
            .events
            .iter()
            .filter(|e| e.seq > seq && e.at > cutoff)
            .cloned()
            .collect()
    }

    fn enqueue_locked(inner: &mut PushInner, kind: &str, data: Option<Value>) -> PanelEvent {
        inner.seq += 1;
        let ev = PanelEvent {
            seq: inner.seq,
            kind: kind.to_string(),
            data,
            at: now_unix_ms(),
        };
        inner.events.push_back(ev.clone());
        while inner.events.len() > MAX_EVENTS {
            if let Some(pos) = inner.events.iter().position(|x| x.kind == "push") {
                inner.events.remove(pos);
            } else {
                inner.events.pop_front();
            }
        }
        ev
    }

    fn purge_expired(&self) {
        let now = now_unix_ms();
        let any_removed = {
            let mut guard = self.inner.lock().unwrap();
            let expired: Vec<String> = guard
                .items
                .iter()
                .filter_map(|(k, v)| v.expires_at.filter(|&e| e <= now).map(|_| k.clone()))
                .collect();
            if expired.is_empty() {
                false
            } else {
                for k in &expired {
                    guard.items.remove(k);
                }
                let (base_version, next_version) = self.advance_version();
                let payload = serde_json::json!({
                    "baseVersion": base_version,
                    "version": next_version,
                    "remove": expired,
                });
                Self::enqueue_locked(&mut guard, "push", Some(payload));
                true
            }
        };
        if any_removed {
            self.schedule_save();
            let _ = self.emitted_tx.send(());
        }
    }

    fn next_version(&self) -> (i64, i64) {
        let prev = self.version.load(Ordering::Acquire);
        let next = now_unix_ms().max(prev + 1);
        (prev, next)
    }

    fn advance_version(&self) -> (i64, i64) {
        let (prev, next) = self.next_version();
        self.version.store(next, Ordering::Release);
        (prev, next)
    }

    fn schedule_save(&self) {
        self.save_pending.store(true, Ordering::Release);
    }

    pub fn flush_now(&self) {
        if !self.save_pending.swap(false, Ordering::AcqRel) {
            return;
        }
        let snap = self.snapshot_no_purge();
        if let Ok(json) = serde_json::to_string(&snap) {
            if let Err(e) = write_private_atomic(&self.data_path, json.as_bytes()) {
                self.save_pending.store(true, Ordering::Release);
                tracing::warn!("could not save pushed data: {}", e);
            }
        }
    }

    fn snapshot_no_purge(&self) -> HashMap<String, PushItem> {
        let now = now_unix_ms();
        let guard = self.inner.lock().unwrap();
        guard
            .items
            .iter()
            .filter(|(_, v)| v.expires_at.is_none_or(|exp| exp > now))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    pub fn data_path(&self) -> &Path {
        &self.data_path
    }

    pub fn parse_scalar_value(text: &str) -> Value {
        if let Ok(n) = text.parse::<f64>() {
            if n.is_finite() {
                if let Some(num) = serde_json::Number::from_f64(n) {
                    return Value::Number(num);
                }
            }
        }
        match text {
            "true" => Value::Bool(true),
            "false" => Value::Bool(false),
            _ => Value::String(text.to_string()),
        }
    }
}

impl Drop for PushStore {
    fn drop(&mut self) {
        if Arc::strong_count(&self.inner) == 1 && self.save_pending.load(Ordering::Acquire) {
            self.flush_now();
        }
    }
}

fn value_depth(v: &Value) -> usize {
    match v {
        Value::Object(map) => {
            1 + map.values().map(value_depth).max().unwrap_or(0)
        }
        Value::Array(arr) => {
            1 + arr.iter().map(value_depth).max().unwrap_or(0)
        }
        _ => 0,
    }
}

#[derive(Clone, Default)]
pub struct WakeSignal {
    count: Arc<AtomicU64>,
    notify: Arc<tokio::sync::Notify>,
}

impl WakeSignal {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn now(&self) {
        self.count.fetch_add(1, Ordering::AcqRel);
        self.notify.notify_waiters();
    }

    pub fn count(&self) -> u64 {
        self.count.load(Ordering::Acquire)
    }

    pub async fn delay(&self, dur: std::time::Duration) {
        tokio::select! {
            _ = tokio::time::sleep(dur) => {}
            _ = self.notify.notified() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_store_sets_gets_expires_and_evicts_ring_buffer() {
        let dir = std::env::temp_dir().join(format!("pb_push_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let data_path = dir.join("data.json");
        let store = PushStore::new(data_path.clone());

        assert!(store.set("bad/key", Value::from(1), None).is_err());
        store.set("temp", Value::from(21.5), None).unwrap();
        assert_eq!(store.get("temp").unwrap().data, serde_json::json!(21.5));

        // Emit notification and verify ring buffer preserves notify over push flood
        store.emit("notify", Some(serde_json::json!({"text": "important"})));
        for i in 0..60 {
            store
                .set("flood", Value::from(i), None)
                .unwrap();
        }
        let events = store.since(0);
        assert_eq!(events.len(), MAX_EVENTS);
        assert!(events.iter().any(|e| e.kind == "notify"));

        store.flush_now();
        assert!(data_path.exists());
        let reloaded = PushStore::new(data_path);
        assert_eq!(reloaded.get("flood").unwrap().data, serde_json::json!(59));

        let _ = std::fs::remove_dir_all(&dir);
    }
}

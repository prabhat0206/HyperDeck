use hyperdeck_core::config::ConfigStore;
use hyperdeck_core::traits::TextPasteboard;
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

use crate::bridge_stream::BridgeStream;

pub const MAX_BYTES: usize = 64 * 1024;
const POLL_MS: u64 = 400;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardResult {
    Stored,
    Off,
    TooLarge,
    Failed,
}

struct BridgeInner {
    primed: bool,
    settling: bool,
    warned_refused: bool,
    last_count: i64,
    last_received: Option<(i64, [u8; 32])>,
}

impl Default for BridgeInner {
    fn default() -> Self {
        Self {
            primed: false,
            settling: false,
            warned_refused: false,
            last_count: 0,
            last_received: None,
        }
    }
}

pub struct ClipboardBridge {
    pasteboard: Arc<dyn TextPasteboard>,
    config: ConfigStore,
    stream: Arc<BridgeStream>,
    inner: Mutex<BridgeInner>,
    refused: AtomicBool,
    shutdown: Arc<Notify>,
}

impl ClipboardBridge {
    pub fn new(
        pasteboard: Arc<dyn TextPasteboard>,
        config: ConfigStore,
        stream: Arc<BridgeStream>,
    ) -> Arc<Self> {
        Arc::new(Self {
            pasteboard,
            config,
            stream,
            inner: Mutex::new(BridgeInner::default()),
            refused: AtomicBool::new(false),
            shutdown: Arc::new(Notify::new()),
        })
    }

    pub fn stop(&self) {
        self.shutdown.notify_waiters();
    }

    pub fn refused(&self) -> bool {
        self.refused.load(Ordering::Acquire)
    }

    pub fn receive_from_phone(&self, text: &str, device_id: Option<&str>) -> ClipboardResult {
        if text.len() > MAX_BYTES {
            return ClipboardResult::TooLarge;
        }
        let mut guard = self.inner.lock().unwrap();
        if !self.config.get().bridge.clipboard {
            return ClipboardResult::Off;
        }
        let Some(count) = self.pasteboard.write_text(text) else {
            return ClipboardResult::Failed;
        };
        guard.last_received = Some((count, hash_text(text)));
        self.stream.publish("clipboard", text, device_id);
        ClipboardResult::Stored
    }

    pub fn write_local_only(&self, text: &str) -> bool {
        let mut guard = self.inner.lock().unwrap();
        let Some(count) = self.pasteboard.write_text(text) else {
            return false;
        };
        guard.last_received = Some((count, hash_text(text)));
        true
    }

    pub fn poll_once(&self) {
        let mut guard = self.inner.lock().unwrap();
        if !self.config.get().bridge.clipboard {
            guard.primed = false;
            guard.settling = false;
            guard.last_received = None;
            guard.warned_refused = false;
            self.refused.store(false, Ordering::Release);
            self.stream.clear();
            return;
        }
        self.stream.prune_expired();

        let Ok(count) = self.pasteboard.change_count() else {
            return;
        };
        if !guard.primed {
            guard.primed = true;
            guard.last_count = count;
            guard.last_received = None;
            guard.settling = false;
            if self.pasteboard.access_denied() {
                self.warn_refused(
                    &mut guard,
            "macOS is set to deny HyperDeck the clipboard (Privacy & Security, Paste from Other Apps)",
                );
            }
            return;
        }
        if count != guard.last_count {
            guard.last_count = count;
            guard.settling = true;
            return;
        }
        if !guard.settling {
            return;
        }

        let Ok(text_opt) = self.pasteboard.read_shareable_text(MAX_BYTES) else {
            return;
        };
        let read_refused = self.pasteboard.last_read_refused();
        let Ok(cur_count) = self.pasteboard.change_count() else {
            return;
        };
        if cur_count != count {
            return;
        }

        if let Some(ref text) = text_opt {
            if text.len() <= MAX_BYTES {
                let is_echo = guard
                    .last_received
                    .is_some_and(|(rc, rh)| rc == count && rh == hash_text(text));
                if !is_echo && self.pasteboard.can_share(count).unwrap_or(false) {
                    self.stream.publish("clipboard", text, None);
                }
            }
        }

        guard.settling = false;
        guard.last_received = None;
        if text_opt.is_some() {
            self.refused.store(false, Ordering::Release);
        } else if read_refused {
            self.warn_refused(
                &mut guard,
                "the clipboard holds text but macOS gave HyperDeck none (Privacy & Security, Paste from Other Apps may deny it)",
            );
        }
    }

    fn warn_refused(&self, guard: &mut BridgeInner, why: &str) {
        self.refused.store(true, Ordering::Release);
        if guard.warned_refused {
            return;
        }
        guard.warned_refused = true;
        tracing::warn!(
            "clipboard bridge: {}; nothing copied on this Mac reaches the phone",
            why
        );
    }

    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = self.shutdown.notified() => break,
                    _ = tokio::time::sleep(Duration::from_millis(POLL_MS)) => {}
                }
                let me = self.clone();
                let _ = tokio::task::spawn_blocking(move || me.poll_once()).await;
            }
        })
    }
}

fn hash_text(text: &str) -> [u8; 32] {
    Sha256::digest(text.as_bytes()).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockPasteboard {
        inner: Mutex<MockInner>,
    }
    struct MockInner {
        count: i64,
        text: Option<String>,
        withheld: bool,
        refused: bool,
        denied: bool,
    }
    impl MockPasteboard {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                inner: Mutex::new(MockInner {
                    count: 1,
                    text: Some("initial".into()),
                    withheld: false,
                    refused: false,
                    denied: false,
                }),
            })
        }
        fn copy(&self, text: &str, withheld: bool) {
            let mut g = self.inner.lock().unwrap();
            g.count += 1;
            g.text = Some(text.to_string());
            g.withheld = withheld;
        }
    }
    impl TextPasteboard for MockPasteboard {
        fn change_count(&self) -> Result<i64, String> {
            Ok(self.inner.lock().unwrap().count)
        }
        fn read_shareable_text(&self, max_bytes: usize) -> Result<Option<String>, String> {
            let g = self.inner.lock().unwrap();
            if g.withheld || g.refused {
                return Ok(None);
            }
            Ok(g.text.clone().filter(|t| t.len() <= max_bytes))
        }
        fn can_share(&self, change_count: i64) -> Result<bool, String> {
            let g = self.inner.lock().unwrap();
            Ok(!g.withheld && g.count == change_count)
        }
        fn last_read_refused(&self) -> bool {
            self.inner.lock().unwrap().refused
        }
        fn access_denied(&self) -> bool {
            self.inner.lock().unwrap().denied
        }
        fn write_text(&self, text: &str) -> Option<i64> {
            let mut g = self.inner.lock().unwrap();
            g.count += 1;
            g.text = Some(text.to_string());
            g.withheld = false;
            Some(g.count)
        }
    }

    #[test]
    fn settle_and_echo_suppression_and_concealed_guard() {
        let dir = std::env::temp_dir().join(format!("pb_cb_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.json");
        std::fs::write(&cfg_path, r#"{"bridge":{"clipboard":true}}"#).unwrap();
        let cfg = ConfigStore::new(cfg_path);
        let stream = BridgeStream::new();
        let pb = MockPasteboard::new();
        let bridge = ClipboardBridge::new(pb.clone(), cfg, stream.clone());

        // Prime ignores initial clipboard content
        bridge.poll_once();
        assert!(stream.since(0, None).is_empty());

        // Phone write sets pasteboard and publishes only to other phones, without echoing back
        assert_eq!(
            bridge.receive_from_phone("from-phone", Some("dev1")),
            ClipboardResult::Stored
        );
        assert_eq!(stream.since(0, Some("dev1")).len(), 0);
        assert_eq!(stream.since(0, Some("dev2")).len(), 1);
        bridge.poll_once();
        assert_eq!(stream.seq(), 1);

        // Local copy settles across two polls and suppresses concealed markers
        pb.copy("secret-pw", true);
        bridge.poll_once();
        bridge.poll_once();
        assert_eq!(stream.seq(), 1);

        pb.copy("public-text", false);
        bridge.poll_once(); // sees new count -> settling
        assert_eq!(stream.seq(), 1);
        bridge.poll_once(); // settled -> publishes
        assert_eq!(stream.seq(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

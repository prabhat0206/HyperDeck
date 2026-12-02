use base64::Engine;
use hyperdeck_core::config::ConfigStore;
use hyperdeck_core::paths::now_unix_ms;
use hyperdeck_core::state::PhoneRegistry;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Mutex as AsyncMutex, Notify};

use crate::clipboard_bridge::ClipboardBridge;
use crate::mac_notifier::MacNotifier;
use crate::one_time_code::OneTimeCode;

const MAX_TITLE: usize = 200;
const MAX_TEXT: usize = 2000;
const MAX_APP: usize = 100;
const MAX_QUEUED: usize = 50;
const BURST_LIMIT: usize = 10;
const BURST_WINDOW_MS: i64 = 10_000;
const MAX_REMEMBERED: usize = 500;
const MAX_ICONS: usize = 100;
const PHONE_FRESH_MS: i64 = 10 * 60_000;

pub const ICON_MAX_BYTES: usize = 32 * 1024;
pub const ICON_MAX_PIXELS: u32 = 256;

#[derive(Debug, Clone)]
pub struct PhoneNotification {
    pub key: String,
    pub app: String,
    pub package: String,
    pub title: String,
    pub text: String,
    pub category: String,
    pub time: i64,
    pub icon_png: Option<Vec<u8>>,
}

pub struct NotificationIcon;

impl NotificationIcon {
    pub fn try_decode(base64_str: Option<&str>) -> Option<Vec<u8>> {
        let b64 = base64_str?;
        if b64.is_empty() || b64.len() > ICON_MAX_BYTES * 4 / 3 + 8 {
            return None;
        }
        let png = base64::engine::general_purpose::STANDARD
            .decode(b64.as_bytes())
            .ok()?;
        Self::is_small_png(&png).then_some(png)
    }

    pub fn is_small_png(png: &[u8]) -> bool {
        if png.len() < 33 || png.len() > ICON_MAX_BYTES {
            return false;
        }
        if &png[0..8] != b"\x89PNG\r\n\x1a\n" || &png[12..16] != b"IHDR" {
            return false;
        }
        let width = u32::from_be_bytes(png[16..20].try_into().unwrap());
        let height = u32::from_be_bytes(png[20..24].try_into().unwrap());
        (1..=ICON_MAX_PIXELS).contains(&width) && (1..=ICON_MAX_PIXELS).contains(&height)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotifyResult {
    Queued,
    Duplicate,
    Off,
}

#[derive(Clone)]
struct QueuedPost {
    title: String,
    subtitle: String,
    body: String,
    icon: Option<Vec<u8>>,
    id: Option<String>,
}

#[derive(Default)]
struct BurstWindow {
    times: Vec<i64>,
    held: usize,
    held_since: i64,
}

#[derive(Default)]
struct BridgeInner {
    queue: VecDeque<QueuedPost>,
    seen: HashMap<String, String>,
    seen_order: VecDeque<String>,
    windows: HashMap<String, BurstWindow>,
    icons: HashMap<String, Vec<u8>>,
    icon_order: VecDeque<String>,
}

pub struct NotificationBridge {
    notifier: Arc<dyn MacNotifier>,
    config: ConfigStore,
    clipboard: Option<Arc<ClipboardBridge>>,
    phones: Arc<PhoneRegistry>,
    inner: Mutex<BridgeInner>,
    drain_gate: AsyncMutex<()>,
    wake: Arc<Notify>,
    shutdown: Arc<Notify>,
    clock_override_ms: Option<Arc<AtomicI64>>,
    icon_check: Duration,
}

impl NotificationBridge {
    pub fn new(
        notifier: Arc<dyn MacNotifier>,
        config: ConfigStore,
        clipboard: Option<Arc<ClipboardBridge>>,
        phones: Arc<PhoneRegistry>,
    ) -> Arc<Self> {
        Arc::new(Self {
            notifier,
            config,
            clipboard,
            phones,
            inner: Mutex::new(BridgeInner::default()),
            drain_gate: AsyncMutex::new(()),
            wake: Arc::new(Notify::new()),
            shutdown: Arc::new(Notify::new()),
            clock_override_ms: None,
            icon_check: Duration::from_secs(30),
        })
    }

    pub fn with_clock(
        notifier: Arc<dyn MacNotifier>,
        config: ConfigStore,
        clipboard: Option<Arc<ClipboardBridge>>,
        phones: Arc<PhoneRegistry>,
        clock_ms: Arc<AtomicI64>,
    ) -> Arc<Self> {
        Arc::new(Self {
            notifier,
            config,
            clipboard,
            phones,
            inner: Mutex::new(BridgeInner::default()),
            drain_gate: AsyncMutex::new(()),
            wake: Arc::new(Notify::new()),
            shutdown: Arc::new(Notify::new()),
            clock_override_ms: Some(clock_ms),
            icon_check: Duration::from_secs(30),
        })
    }

    pub fn stop(&self) {
        self.shutdown.notify_waiters();
    }

    fn now_ms(&self) -> i64 {
        match &self.clock_override_ms {
            Some(c) => c.load(Ordering::Acquire),
            None => now_unix_ms(),
        }
    }

    pub fn enabled(&self) -> bool {
        self.config.get().bridge.notifications
    }

    pub fn receive(&self, n: &PhoneNotification, device_id: Option<&str>) -> NotifyResult {
        let bridge = self.config.get().bridge;
        if !bridge.notifications {
            return NotifyResult::Off;
        }
        let is_call = n.category == "call" || n.category == "missed_call";
        let app_raw = if n.app.trim().is_empty() {
            n.package.as_str()
        } else {
            n.app.as_str()
        };
        let app = cut(app_raw, MAX_APP);
        let title = cut(&n.title, MAX_TITLE);
        let text = cut(&n.text, MAX_TEXT);
        let now = self.now_ms();
        let icon = self.remember_icon(n);

        {
            let mut inner = self.inner.lock().unwrap();
            let seen_key = format!("{}|{}", device_id.unwrap_or(""), n.key);
            let hash = sha256_hex(format!("{}\n{}\n{}", title, text, n.category).as_bytes());
            if inner.seen.get(&seen_key).is_some_and(|old| old == &hash) {
                return NotifyResult::Duplicate;
            }
            if !inner.seen.contains_key(&seen_key) {
                inner.seen_order.push_back(seen_key.clone());
                while inner.seen_order.len() > MAX_REMEMBERED {
                    if let Some(drop_k) = inner.seen_order.pop_front() {
                        inner.seen.remove(&drop_k);
                    }
                }
            }
            inner.seen.insert(seen_key, hash);
        }

        let mut copied = false;
        if !is_call && bridge.codes_active() {
            if let Some(ref cb) = self.clipboard {
                let from_text = OneTimeCode::search(&n.text);
                let code = from_text.code.or_else(|| {
                    if from_text.ambiguous {
                        None
                    } else {
                        OneTimeCode::find(&n.title)
                    }
                });
                if let Some(c) = code {
                    copied = cb.write_local_only(&c);
                }
            }
        }

        {
            let post = self.format_post(
                &app,
                &title,
                &text,
                &n.category,
                device_id,
                copied,
                now,
                icon,
                is_call.then(|| replace_id(device_id, &n.key)),
            );
            let mut inner = self.inner.lock().unwrap();
            let w = inner.windows.entry(app).or_default();
            w.times.retain(|&t| now - t < BURST_WINDOW_MS);
            if w.times.len() >= BURST_LIMIT {
                if w.held == 0 {
                    w.held_since = now;
                }
                w.held += 1;
            } else {
                w.times.push(now);
                inner.queue.push_back(post);
                while inner.queue.len() > MAX_QUEUED {
                    inner.queue.pop_front();
                }
            }
        }

        self.wake.notify_one();
        NotifyResult::Queued
    }

    #[allow(clippy::too_many_arguments)]
    fn format_post(
        &self,
        app: &str,
        title: &str,
        text: &str,
        category: &str,
        device_id: Option<&str>,
        code_copied: bool,
        now: i64,
        icon: Option<Vec<u8>>,
        id: Option<String>,
    ) -> QueuedPost {
        let mut parts: Vec<String> = Vec::new();
        if category == "call" {
            parts.push("Incoming call".to_string());
        } else if category == "missed_call" || !title.is_empty() {
            parts.push(app.to_string());
        }
        let recent: Vec<_> = self
            .phones
            .all()
            .into_iter()
            .filter(|p| now - p.last_seen <= PHONE_FRESH_MS)
            .collect();
        if recent.len() > 1 {
            if let Some(dev) = device_id {
                if let Some(model) = recent
                    .iter()
                    .find(|p| p.id == dev)
                    .map(|p| p.model.as_str())
                    .filter(|m| !m.is_empty())
                {
                    parts.push(model.to_string());
                }
            }
        }
        if code_copied {
            parts.push("Code copied".to_string());
        }
        QueuedPost {
            title: if title.is_empty() {
                app.to_string()
            } else {
                title.to_string()
            },
            subtitle: parts.join(" · "),
            body: text.to_string(),
            icon,
            id,
        }
    }

    pub async fn drain_async(&self) {
        let _gate = self.drain_gate.lock().await;
        loop {
            if !self.enabled() {
                self.drop_pending();
                return;
            }
            let next = { self.inner.lock().unwrap().queue.pop_front() };
            let Some(post) = next else { break };
            self.show(&post).await;
        }

        let now = self.now_ms();
        let due: Vec<(String, usize)> = {
            let mut inner = self.inner.lock().unwrap();
            let mut out = Vec::new();
            for (app, w) in &mut inner.windows {
                if w.held > 0 && now - w.held_since >= BURST_WINDOW_MS {
                    out.push((app.clone(), w.held));
                    w.held = 0;
                }
            }
            inner
                .windows
                .retain(|_, w| w.held > 0 || w.times.iter().any(|&t| now - t < BURST_WINDOW_MS));
            out
        };

        for (app, count) in due {
            if !self.enabled() {
                self.drop_pending();
                return;
            }
            let post = QueuedPost {
                title: format!("{} more from {}", count, app),
                subtitle: String::new(),
                body: String::new(),
                icon: None,
                id: None,
            };
            self.show(&post).await;
        }
    }

    fn drop_pending(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.queue.clear();
        inner.windows.clear();
        inner.icons.clear();
        inner.icon_order.clear();
    }

    fn next_summary_delay(&self) -> Option<Duration> {
        let inner = self.inner.lock().unwrap();
        let now = self.now_ms();
        let soonest = inner
            .windows
            .values()
            .filter(|w| w.held > 0)
            .map(|w| w.held_since + BURST_WINDOW_MS - now)
            .min()?;
        Some(Duration::from_millis(soonest.max(0) as u64))
    }

    fn holds_icons(&self) -> bool {
        !self.inner.lock().unwrap().icons.is_empty()
    }

    async fn show(&self, post: &QueuedPost) {
        let ok = self
            .notifier
            .post_async(
                &post.title,
                &post.subtitle,
                &post.body,
                post.icon.as_deref(),
                post.id.as_deref(),
            )
            .await;
        if !ok {
            tracing::warn!("a phone notification could not be shown");
        }
    }

    fn remember_icon(&self, n: &PhoneNotification) -> Option<Vec<u8>> {
        if n.package.is_empty() {
            return n.icon_png.clone();
        }
        let mut inner = self.inner.lock().unwrap();
        if let Some(ref fresh) = n.icon_png {
            if !inner.icons.contains_key(&n.package) {
                inner.icon_order.push_back(n.package.clone());
            }
            inner.icons.insert(n.package.clone(), fresh.clone());
            while inner.icon_order.len() > MAX_ICONS {
                if let Some(drop_pkg) = inner.icon_order.pop_front() {
                    inner.icons.remove(&drop_pkg);
                }
            }
            Some(fresh.clone())
        } else {
            inner.icons.get(&n.package).cloned()
        }
    }

    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        if self.enabled() {
            self.notifier.warm();
        }
        tokio::spawn(async move {
            loop {
                let wait_dur = self
                    .next_summary_delay()
                    .unwrap_or_else(|| {
                        if self.holds_icons() {
                            self.icon_check
                        } else {
                            Duration::from_secs(3600)
                        }
                    });
                tokio::select! {
                    _ = self.shutdown.notified() => break,
                    _ = self.wake.notified() => {
                        self.drain_async().await;
                    }
                    _ = tokio::time::sleep(wait_dur) => {
                        self.drain_async().await;
                    }
                }
            }
        })
    }
}

fn replace_id(device_id: Option<&str>, key: &str) -> String {
    let hex = sha256_hex(format!("{}|{}", device_id.unwrap_or(""), key).as_bytes());
    hex[..24].to_ascii_lowercase()
}

fn sha256_hex(bytes: &[u8]) -> String {
    let d = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in d {
        out.push_str(&format!("{:02X}", b));
    }
    out
}

fn cut(s: &str, max: usize) -> String {
    let clean = s.replace('\0', " ");
    match clean.char_indices().nth(max.saturating_sub(1)) {
        Some(_) if clean.chars().count() > max => {
            let idx = clean
                .char_indices()
                .nth(max - 1)
                .map(|(i, _)| i)
                .unwrap_or(clean.len());
            format!("{}…", &clean[..idx])
        }
        _ => clean,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::pin::Pin;

    struct MockNotifier {
        posted: Mutex<Vec<(String, String, String, Option<String>)>>,
    }
    impl MockNotifier {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                posted: Mutex::new(Vec::new()),
            })
        }
    }
    impl MacNotifier for MockNotifier {
        fn post_async<'a>(
            &'a self,
            title: &'a str,
            subtitle: &'a str,
            body: &'a str,
            _icon_png: Option<&'a [u8]>,
            replace_id: Option<&'a str>,
        ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
            self.posted.lock().unwrap().push((
                title.to_string(),
                subtitle.to_string(),
                body.to_string(),
                replace_id.map(str::to_string),
            ));
            Box::pin(async { true })
        }
    }

    #[tokio::test]
    async fn dedups_burst_limits_and_formats_incoming_calls() {
        let dir = std::env::temp_dir().join(format!("pb_nb_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.json");
        std::fs::write(&cfg_path, r#"{"bridge":{"notifications":true}}"#).unwrap();
        let cfg = ConfigStore::new(cfg_path);
        let notifier = MockNotifier::new();
        let phones = Arc::new(PhoneRegistry::default());
        let clock = Arc::new(AtomicI64::new(100_000));
        let nb = NotificationBridge::with_clock(notifier.clone(), cfg, None, phones, clock.clone());

        let n = PhoneNotification {
            key: "k1".into(),
            app: "Phone".into(),
            package: "com.android.dialer".into(),
            title: "Alice".into(),
            text: "Calling...".into(),
            category: "call".into(),
            time: 1,
            icon_png: None,
        };
        assert_eq!(nb.receive(&n, Some("dev1")), NotifyResult::Queued);
        assert_eq!(nb.receive(&n, Some("dev1")), NotifyResult::Duplicate);

        for i in 0..12 {
            let m = PhoneNotification {
                key: format!("msg{}", i),
                app: "Chat".into(),
                package: "org.chat".into(),
                title: "Bob".into(),
                text: format!("hi {}", i),
                category: "message".into(),
                time: i as i64,
                icon_png: None,
            };
            nb.receive(&m, Some("dev1"));
        }
        nb.drain_async().await;
        // 1 call + 10 Chat messages shown before burst cap; 2 held back
        assert_eq!(notifier.posted.lock().unwrap().len(), 11);
        assert_eq!(notifier.posted.lock().unwrap()[0].1, "Incoming call");
        assert!(notifier.posted.lock().unwrap()[0].3.is_some());

        // Advance clock past burst window -> summary post emitted
        clock.store(111_000, Ordering::Release);
        nb.drain_async().await;
        let all = notifier.posted.lock().unwrap();
        assert_eq!(all.len(), 12);
        assert_eq!(all[11].0, "2 more from Chat");

        let _ = std::fs::remove_dir_all(&dir);
    }
}

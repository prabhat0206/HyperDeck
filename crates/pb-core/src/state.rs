use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;
use tokio::sync::broadcast;

use crate::paths::now_unix_ms;

#[derive(Clone)]
pub struct StateSignal {
    version: Arc<AtomicI64>,
    tx: broadcast::Sender<()>,
}

impl Default for StateSignal {
    fn default() -> Self {
        Self::new()
    }
}

impl StateSignal {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(64);
        Self {
            version: Arc::new(AtomicI64::new(0)),
            tx,
        }
    }

    pub fn version(&self) -> i64 {
        self.version.load(Ordering::Acquire)
    }

    pub fn poke(&self) {
        self.version.fetch_add(1, Ordering::AcqRel);
        let _ = self.tx.send(());
    }

    pub fn subscribe(&self) -> broadcast::Receiver<()> {
        self.tx.subscribe()
    }
}

struct CachedFrame {
    frame: String,
    built_at: Instant,
    built_seq: i64,
    built_signal: i64,
}

pub struct StateFrameCache {
    max_age_ms: u128,
    inner: Mutex<Option<CachedFrame>>,
}

impl StateFrameCache {
    pub fn new(max_age_ms: u128) -> Self {
        Self {
            max_age_ms,
            inner: Mutex::new(None),
        }
    }

    pub fn get_or_build<F>(&self, event_seq: i64, signal: i64, build: F) -> String
    where
        F: FnOnce() -> Value,
    {
        let mut guard = self.inner.lock().unwrap();
        let now = Instant::now();
        if let Some(ref c) = *guard {
            if c.built_seq == event_seq
                && c.built_signal == signal
                && now.duration_since(c.built_at).as_millis() < self.max_age_ms
            {
                return c.frame.clone();
            }
        }
        let payload = build();
        let json = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
        let frame = format!("event: state\ndata: {}\n\n", json);
        *guard = Some(CachedFrame {
            frame: frame.clone(),
            built_at: now,
            built_seq: event_seq,
            built_signal: signal,
        });
        frame
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PhoneViewport {
    pub width: i32,
    pub height: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PhoneSeen {
    pub id: String,
    pub model: String,
    pub last_seen: i64,
    pub via: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web_view: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub viewport: Option<PhoneViewport>,
}

#[derive(Default)]
pub struct PhoneRegistry {
    seen: RwLock<HashMap<String, PhoneSeen>>,
    warned: Mutex<HashMap<String, Option<String>>>,
}

impl PhoneRegistry {
    pub fn touch(&self, id: &str, model: Option<&str>, via: &str, web_view: Option<&str>) -> Option<String> {
        if id.trim().is_empty()
            || id.len() > 32
            || !id.chars().all(|c| c.is_ascii_alphanumeric())
        {
            return None;
        }
        let clean_model = match model.map(str::trim).filter(|s| !s.is_empty()) {
            Some(m) => m
                .chars()
                .filter(|&c| c >= ' ' && c <= '~')
                .take(40)
                .collect(),
            None => "Android phone".to_string(),
        };
        let normalized_wv = WebViewDoctor::normalize(web_view);
        let prev_vp = self
            .seen
            .read()
            .unwrap()
            .get(id)
            .and_then(|p| p.viewport.clone());

        let current = PhoneSeen {
            id: id.to_string(),
            model: clean_model.clone(),
            last_seen: now_unix_ms(),
            via: via.to_string(),
            web_view: normalized_wv.clone(),
            viewport: prev_vp,
        };
        self.seen.write().unwrap().insert(id.to_string(), current);

        let problem = WebViewDoctor::diagnose(normalized_wv.as_deref(), Some(&clean_model));
        let mut w = self.warned.lock().unwrap();
        let prev = w.get(id).cloned().flatten();
        w.insert(id.to_string(), problem.clone());
        if problem != prev {
            problem
        } else {
            None
        }
    }

    pub fn set_viewport(&self, id: &str, width: Option<i32>, height: Option<i32>) {
        let (Some(w), Some(h)) = (width, height) else {
            return;
        };
        if !(100..=8192).contains(&w) || !(100..=8192).contains(&h) {
            return;
        }
        let mut map = self.seen.write().unwrap();
        if let Some(entry) = map.get_mut(id) {
            entry.viewport = Some(PhoneViewport { width: w, height: h });
        }
    }

    pub fn all(&self) -> Vec<PhoneSeen> {
        self.seen.read().unwrap().values().cloned().collect()
    }
}

pub struct WebViewDoctor;

#[derive(Debug, Clone)]
pub struct WebViewInfo {
    pub package: String,
    pub version: String,
    pub major: i32,
}

impl WebViewDoctor {
    pub const MIN_MAJOR: i32 = 105;
    pub const RUN_MAJOR: i32 = 80;
    pub const FRESH_MS: i64 = 2 * 60_000;

    pub fn parse(raw: Option<&str>) -> Option<WebViewInfo> {
        let raw = raw?.trim();
        if raw.is_empty() || raw.len() > 80 {
            return None;
        }
        let slash = raw.find('/')?;
        if slash == 0 || slash != raw.rfind('/')? || slash == raw.len() - 1 {
            return None;
        }
        let pkg = &raw[..slash];
        let ver = &raw[slash + 1..];
        if !Self::valid_pkg(pkg) || !Self::valid_ver(ver) {
            return None;
        }
        let digits = ver
            .bytes()
            .take_while(|b| b.is_ascii_digit())
            .count();
        if digits == 0 {
            return None;
        }
        if digits < ver.len() && !matches!(ver.as_bytes()[digits], b'.' | b'-' | b'+') {
            return None;
        }
        let major: i32 = ver[..digits].parse().ok()?;
        if !(1..=999).contains(&major) {
            return None;
        }
        Some(WebViewInfo {
            package: pkg.to_string(),
            version: ver.to_string(),
            major,
        })
    }

    pub fn normalize(raw: Option<&str>) -> Option<String> {
        Self::parse(raw).map(|w| format!("{}/{}", w.package, w.version))
    }

    pub fn diagnose(web_view: Option<&str>, model: Option<&str>) -> Option<String> {
        let w = Self::parse(web_view)?;
        if w.major >= Self::MIN_MAJOR {
            return None;
        }
        let who = model
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("The phone");
        let lower_pkg = w.package.to_ascii_lowercase();
        let how = if lower_pkg.starts_with("com.android.chrome") || lower_pkg.starts_with("com.chrome.") {
            "Update Google Chrome from Google Play (it provides WebView on this device)."
        } else if lower_pkg.starts_with("com.google.android.webview") {
            "Update Android System WebView from Google Play."
        } else {
            "Install or update Android System WebView (or Google Chrome), then select it in Developer options › WebView implementation."
        };
        let needs = if w.major < Self::RUN_MAJOR {
            format!("the panel needs Chromium {}+ to run at all", Self::RUN_MAJOR)
        } else {
            format!("widget scaling needs Chromium {}+", Self::MIN_MAJOR)
        };
        Some(format!(
            "{} has an outdated WebView ({}, {}); {}. {}",
            who, w.major, w.package, needs, how
        ))
    }

    pub fn diagnose_recent(phones: &[PhoneSeen], now: i64) -> Option<String> {
        let mut sorted = phones.to_vec();
        sorted.sort_by(|a, b| b.last_seen.cmp(&a.last_seen));
        for p in sorted {
            let age = now - p.last_seen;
            if age < 0 || age > Self::FRESH_MS {
                continue;
            }
            if let Some(problem) = Self::diagnose(p.web_view.as_deref(), Some(&p.model)) {
                return Some(problem);
            }
        }
        None
    }

    fn valid_pkg(pkg: &str) -> bool {
        let b = pkg.as_bytes();
        (3..=60).contains(&b.len())
            && b[0].is_ascii_alphabetic()
            && pkg.contains('.')
            && b.iter()
                .all(|&c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
    }

    fn valid_ver(ver: &str) -> bool {
        let b = ver.as_bytes();
        (1..=32).contains(&b.len())
            && b.iter()
                .all(|&c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'+' | b'-'))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PhoneBatteryReport {
    pub level: i32,
    pub plugged: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temp: Option<f64>,
    pub at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usb: Option<String>,
}

#[derive(Default)]
pub struct BatteryTracker {
    last_report: RwLock<Option<PhoneBatteryReport>>,
}

impl BatteryTracker {
    pub fn report(
        &self,
        level: i32,
        plugged: bool,
        temp: Option<f64>,
        source: Option<&str>,
        usb: Option<&str>,
    ) {
        let r = PhoneBatteryReport {
            level: level.clamp(0, 100),
            plugged,
            temp,
            at: now_unix_ms(),
            source: source
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_ascii_lowercase),
            usb: usb
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_ascii_lowercase),
        };
        *self.last_report.write().unwrap() = Some(r);
    }

    pub fn last_report(&self) -> Option<PhoneBatteryReport> {
        self.last_report.read().unwrap().clone()
    }

    pub fn usb_problem(&self, adb_sees_phone: bool) -> Option<String> {
        let r = self.last_report()?;
        let now = now_unix_ms();
        let age = now - r.at;
        if adb_sees_phone || age < 0 || age > 2 * 60_000 {
            return None;
        }
        let usb_str = r.usb.as_deref()?;
        let tokens: Vec<&str> = usb_str
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        let connected = tokens.contains(&"connected");
        if connected && tokens.contains(&"adb") {
            Some("The phone says it is connected over USB with debugging on, but adb does not see it. Try another USB port (straight on the computer, not a hub), or restart adb (adb kill-server).".to_string())
        } else if connected {
            Some("The phone is connected over USB but USB debugging is off. Turn it on in the phone's Developer options.".to_string())
        } else if r.plugged && r.source.as_deref() != Some("wireless") {
            Some("The phone is charging but has no USB data connection: the cable or the port only carries power. Try another cable or port; until then the panel runs over Wi-Fi.".to_string())
        } else {
            None
        }
    }
}

#[derive(Default)]
pub struct PhonePresence {
    pub phone_last_seen_ms: AtomicI64,
    pub android_app_version: RwLock<Option<String>>,
}

impl PhonePresence {
    pub fn mark_seen(&self) {
        self.phone_last_seen_ms
            .store(now_unix_ms(), Ordering::Release);
    }

    pub fn is_connected(&self) -> bool {
        let last = self.phone_last_seen_ms.load(Ordering::Acquire);
        last > 0 && now_unix_ms() - last < 5000
    }

    pub fn set_android_version(&self, ver: &str) {
        if !ver.is_empty() && ver.len() < 32 {
            *self.android_app_version.write().unwrap() = Some(ver.to_string());
        }
    }

    pub fn set_android_version_if_unset(&self, ver: &str) {
        let mut guard = self.android_app_version.write().unwrap();
        if guard.is_none() && !ver.is_empty() && ver.len() < 32 {
            *guard = Some(ver.to_string());
        }
    }

    pub fn android_version(&self) -> Option<String> {
        self.android_app_version.read().unwrap().clone()
    }
}

use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;
use std::time::Instant;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct GpuInfo {
    pub name: String,
    pub util: Option<f64>,
    pub temp: Option<f64>,
    pub power: Option<f64>,
    pub power_limit: Option<f64>,
    pub vram_used: Option<f64>,
    pub vram_total: Option<f64>,
    pub fan: Option<f64>,
    pub clock: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub integrated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hot_spot: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mem_temp: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mem_clock: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shared_used: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shared_total: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub power_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fan_rpm: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temp_max: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct DiskInfo {
    pub name: String,
    pub used_gb: f64,
    pub total_gb: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct PrivacySnapshot {
    pub mic: Option<bool>,
    pub camera: Option<bool>,
    pub mic_apps: Vec<String>,
    pub camera_apps: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct PcSnapshot {
    pub cpu: Option<f64>,
    pub cpu_temp: Option<f64>,
    pub cpu_name: String,
    pub ram_used_gb: f64,
    pub ram_total_gb: f64,
    pub gpu: Option<Value>,
    pub net_down_bps: f64,
    pub net_up_bps: f64,
    pub disks: Vec<Value>,
    pub uptime_sec: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpus: Option<Vec<Value>>,
    pub cpu_power: Option<f64>,
    pub seq: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioSnapshot {
    pub volume: i32,
    pub muted: bool,
    pub can_control: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PingSnapshot {
    pub host: String,
    pub ms: Option<f64>,
    pub avg_ms: Option<f64>,
    pub loss_pct: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NetworkAdapterInfo {
    pub name: String,
    pub description: String,
    pub auto: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcGroup {
    pub name: String,
    pub title: String,
    pub count: usize,
    pub cpu: f64,
    pub mem_mb: f64,
    pub locked: bool,
    pub has_icon: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcInstance {
    pub pid: i32,
    pub cpu: f64,
    pub mem_mb: f64,
    pub started_at: Option<i64>,
    pub session: Option<String>,
    pub window: Option<String>,
    pub args: Option<String>,
    pub locked: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcDetail {
    pub name: String,
    pub title: String,
    pub locked: bool,
    pub instances: Vec<ProcInstance>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KillResult {
    pub killed: usize,
    pub failed: usize,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppListEntry {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandResult {
    pub output: String,
    pub at: i64,
    pub ok: bool,
    pub running: bool,
    pub duration_ms: f64,
}

/// Phase 2 trait boundary for native macOS telemetry, audio, lock state, and input.
pub trait SystemTelemetryProvider: Send + Sync {
    fn pc_snapshot(&self) -> Option<PcSnapshot> {
        None
    }
    fn ping_snapshot(&self) -> Option<PingSnapshot> {
        None
    }
    fn audio_snapshot(&self) -> Option<AudioSnapshot> {
        None
    }
    fn privacy_snapshot(&self) -> Option<Value> {
        None
    }
    fn network_adapters(&self) -> Vec<NetworkAdapterInfo> {
        Vec::new()
    }
}

/// Phase 2 trait boundary for macOS session lock reading (`CGSessionCopyCurrentDictionary`).
pub trait SessionLockProvider: Send + Sync {
    fn is_locked(&self) -> Option<bool>;
}

/// User keyboard/mouse idle seconds provider (`CGEventSourceSecondsSinceLastEventType` on macOS).
pub trait IdleSecondsProvider: Send + Sync {
    fn idle_seconds(&self) -> f64;
}

/// Optional callback from `hyperdeck-macos::ProcessMonitor::detail` into `hyperdeck-integrations::SessionMonitor`
/// to annotate running PIDs with active AI session names.
pub trait ProcessSessionLookup: Send + Sync {
    fn session_name_for_pid(&self, pid: i32) -> Option<String>;
}

/// Optional callback for `ControlDeck` integration (`hyperdeck-extras` in Phase 4) when media focus/radio preemption runs.
pub trait MediaFocusCoordinator: Send + Sync {
    fn stop_all_radios(&self) {}
}

/// Text pasteboard abstraction (`MacPasteboard` on macOS via `NSPasteboard` FFI, mock in tests).
pub trait TextPasteboard: Send + Sync {
    fn change_count(&self) -> Result<i64, String>;
    fn read_shareable_text(&self, max_bytes: usize) -> Result<Option<String>, String>;
    fn can_share(&self, change_count: i64) -> Result<bool, String>;
    fn last_read_refused(&self) -> bool;
    fn access_denied(&self) -> bool;
    fn write_text(&self, text: &str) -> Option<i64>;
}

#[derive(Debug, Clone)]
pub struct AlbumArt {
    pub bytes: Vec<u8>,
    pub mime: &'static str,
}

#[derive(Debug, Clone)]
pub struct MediaSnapshot {
    pub app: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub playing: bool,
    pub pos_ms: i64,
    pub dur_ms: i64,
    pub art_id: i32,
    pub can_seek: bool,
    pub playback_rate: f64,
    pub sampled_at: Option<Instant>,
}

impl MediaSnapshot {
    pub fn age_ms(&self) -> i64 {
        match self.sampled_at {
            Some(at) => at.elapsed().as_millis().min(i64::MAX as u128) as i64,
            None => 0,
        }
    }
}

impl Serialize for MediaSnapshot {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut st = serializer.serialize_struct("MediaSnapshot", 11)?;
        st.serialize_field("app", &self.app)?;
        st.serialize_field("title", &self.title)?;
        st.serialize_field("artist", &self.artist)?;
        st.serialize_field("album", &self.album)?;
        st.serialize_field("playing", &self.playing)?;
        st.serialize_field("posMs", &self.pos_ms)?;
        st.serialize_field("durMs", &self.dur_ms)?;
        st.serialize_field("artId", &self.art_id)?;
        st.serialize_field("canSeek", &self.can_seek)?;
        st.serialize_field("playbackRate", &self.playback_rate)?;
        st.serialize_field("ageMs", &self.age_ms())?;
        st.end()
    }
}

pub fn normalize_playback_rate(rate: Option<f64>) -> f64 {
    match rate {
        Some(r) if r.is_finite() && r > 0.0 => r,
        _ => 1.0,
    }
}

pub fn advance_position_ms(
    position_ms: i64,
    elapsed_ms: f64,
    playing: bool,
    playback_rate: Option<f64>,
    duration_ms: i64,
) -> i64 {
    let mut pos = position_ms as f64;
    if playing && elapsed_ms.is_finite() && elapsed_ms > 0.0 {
        pos += elapsed_ms * normalize_playback_rate(playback_rate);
    }
    if pos.is_nan() || pos <= 0.0 {
        return 0;
    }
    if duration_ms > 0 && pos >= duration_ms as f64 {
        return duration_ms;
    }
    if pos >= i64::MAX as f64 {
        i64::MAX
    } else {
        pos.round() as i64
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeckResult {
    pub ok: bool,
    pub error: Option<String>,
    pub lease: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mics: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub camera: Option<String>,
}

impl DeckResult {
    pub fn ok() -> Self {
        Self {
            ok: true,
            error: None,
            lease: None,
            mics: None,
            camera: None,
        }
    }

    pub fn err(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(msg.into()),
            lease: None,
            mics: None,
            camera: None,
        }
    }
}

#[derive(Default)]
pub struct NoopSystemTelemetry;
impl SystemTelemetryProvider for NoopSystemTelemetry {}

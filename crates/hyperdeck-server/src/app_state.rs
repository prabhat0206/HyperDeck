use hyperdeck_adb::AdbReverse;
use hyperdeck_bridge::bridge_stream::BridgeStream;
use hyperdeck_bridge::clipboard_bridge::ClipboardBridge;
use hyperdeck_bridge::notification_bridge::NotificationBridge;
use hyperdeck_core::config::ConfigStore;
use hyperdeck_core::helpers::ValueRateGate;
use hyperdeck_core::avatar_store::AvatarStore;
use hyperdeck_core::media_stores::{ShortcutIconUploads, WallpaperStore};
use hyperdeck_core::pairing::PairingCodes;
use hyperdeck_core::paths::AppPaths;
use hyperdeck_core::push::{PushStore, WakeSignal};
use hyperdeck_core::security::{LanCertificate, UsbLink};
use hyperdeck_core::state::{
    BatteryTracker, PhonePresence, PhoneRegistry, StateFrameCache, StateSignal,
};
use hyperdeck_core::traits::{IdleSecondsProvider, SystemTelemetryProvider};
use hyperdeck_extras::batteries::BatteryMonitor;
use hyperdeck_extras::calendar::CalendarMonitor;
use hyperdeck_extras::cameras::CameraFeeds;
use hyperdeck_extras::charge_guard::ChargeGuard;
use hyperdeck_extras::console::{AppConsole, PhoneMic, SpectrumAnalyzer};
use hyperdeck_extras::control_deck::ControlDeck;
use hyperdeck_extras::docker::DockerMonitor;
use hyperdeck_extras::feeds::FeedMonitor;
use hyperdeck_extras::home_assistant::HomeAssistant;
use hyperdeck_extras::mqtt::{MqttActions, MqttConnection, MqttFeed};
use hyperdeck_extras::obs::ObsMonitor;
use hyperdeck_extras::photos::PhotoFrame;
use hyperdeck_extras::rule_engine::RuleEngine;
use hyperdeck_extras::slack::SlackMonitor;
use hyperdeck_extras::steam::{SteamLibrary, SteamMonitor};
use hyperdeck_extras::stocks::{GubaFeed, StockService};
use hyperdeck_integrations::approvals::ApprovalStore;
use hyperdeck_integrations::discord::DiscordMonitor;
use hyperdeck_integrations::github::GitHubMonitor;
use hyperdeck_integrations::llamaswap::LlamaSwapMonitor;
use hyperdeck_integrations::lyrics::LyricsService;
use hyperdeck_integrations::media::MediaMonitor;
use hyperdeck_integrations::openclaw::OpenClawClient;
use hyperdeck_integrations::openclaw_voice::OpenClawVoiceEngine;
use hyperdeck_integrations::plex::PlexControl;
use hyperdeck_integrations::quotas::QuotaMonitor;
use hyperdeck_integrations::sessions::SessionMonitor;
use hyperdeck_integrations::spotify::SpotifyControl;
use hyperdeck_macos::apps::AppCatalog;
use hyperdeck_macos::audio::AudioControl;
use hyperdeck_macos::command_runner::CommandRunner;
use hyperdeck_macos::dictation::Dictation;
use hyperdeck_macos::processes::ProcessMonitor;
use hyperdeck_macos::shortcuts::ShortcutRunner;
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListenerKind {
    Local,
    Usb,
    Lan,
}

#[derive(Clone, Copy, Debug)]
pub struct ListenerMeta {
    pub kind: ListenerKind,
    pub local_port: u16,
    pub is_https: bool,
}

impl ListenerMeta {
    pub fn via(&self) -> &'static str {
        match self.kind {
            ListenerKind::Usb => "USB",
            ListenerKind::Local => "local",
            ListenerKind::Lan => "Wi-Fi",
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteTimingRow {
    pub route: String,
    pub count: u64,
    pub p50_ms: i64,
    pub p95_ms: i64,
    pub max_ms: i64,
    pub slow: u64,
}

#[derive(Default)]
struct TimingSeries {
    count: u64,
    slow: u64,
    max_ms: i64,
    recent: VecDeque<i64>,
}

#[derive(Default)]
pub struct RequestTimings {
    samples: Mutex<HashMap<String, TimingSeries>>,
}

impl RequestTimings {
    pub const SLOW_MS: i64 = 300;
    const MAX_ROUTES: usize = 64;
    const KEEP: usize = 200;

    pub fn add(&self, route: &str, ms: i64) {
        let mut map = self.samples.lock().unwrap();
        let key = if !map.contains_key(route) && map.len() >= Self::MAX_ROUTES {
            "(other)"
        } else {
            route
        };
        let s = map
            .entry(key.to_string())
            .or_insert_with(|| TimingSeries {
                count: 0,
                slow: 0,
                max_ms: 0,
                recent: VecDeque::with_capacity(Self::KEEP),
            });
        s.count += 1;
        if ms >= Self::SLOW_MS {
            s.slow += 1;
        }
        if ms > s.max_ms {
            s.max_ms = ms;
        }
        if s.recent.len() >= Self::KEEP {
            s.recent.pop_front();
        }
        s.recent.push_back(ms);
    }

    pub fn summary(&self) -> Vec<RouteTimingRow> {
        let map = self.samples.lock().unwrap();
        let mut rows: Vec<RouteTimingRow> = map
            .iter()
            .filter(|(_, s)| !s.recent.is_empty())
            .map(|(route, s)| {
                let mut sorted: Vec<i64> = s.recent.iter().copied().collect();
                sorted.sort_unstable();
                let n = sorted.len();
                let p50_ms = if n % 2 == 0 {
                    (sorted[n / 2 - 1] + sorted[n / 2]) / 2
                } else {
                    sorted[n / 2]
                };
                let p95_idx = ((0.95 * (n - 1) as f64) + 0.5).floor() as usize;
                let p95_ms = sorted[p95_idx.min(n - 1)];
                RouteTimingRow {
                    route: route.clone(),
                    count: s.count,
                    p50_ms,
                    p95_ms,
                    max_ms: s.max_ms,
                    slow: s.slow,
                }
            })
            .collect();
        rows.sort_by(|a, b| b.count.cmp(&a.count));
        rows
    }
}

#[derive(Clone)]
pub struct AppState {
    pub local_port: u16,
    pub same_origins: Vec<String>,
    pub paths: AppPaths,
    pub cfg: ConfigStore,
    pub push: PushStore,
    pub wake: WakeSignal,
    pub usb: Arc<UsbLink>,
    pub cert: LanCertificate,
    pub active_lan_port: Option<u16>,
    pub lan_port_bound: u16,
    pub lan_port_problem: Option<String>,
    pub pairing: Arc<PairingCodes>,
    pub presence: Arc<PhonePresence>,
    pub phones: Arc<PhoneRegistry>,
    pub batteries: Arc<BatteryTracker>,
    pub wallpaper: Arc<WallpaperStore>,
    /// the Mac's appearance, accent and desktop picture, for a panel that follows them (`mac_look.rs`)
    pub mac_look: Arc<crate::mac_look::MacLook>,
    pub avatars: Arc<AvatarStore>,
    pub icons: Arc<ShortcutIconUploads>,
    pub state_signal: StateSignal,
    pub state_frames: Arc<StateFrameCache>,
    pub ios_state_frames: Arc<StateFrameCache>,
    pub adb: Arc<AdbReverse>,
    pub telemetry: Arc<dyn SystemTelemetryProvider>,
    pub audio: Arc<AudioControl>,
    pub procs: Arc<ProcessMonitor>,
    pub apps: Arc<AppCatalog>,
    pub shortcuts: Arc<ShortcutRunner>,
    pub command_runner: Arc<CommandRunner>,
    pub dictation: Arc<Dictation>,
    pub value_rate_gate: Arc<ValueRateGate>,
    pub discord: Arc<DiscordMonitor>,
    pub sessions: Arc<SessionMonitor>,
    pub github: Arc<GitHubMonitor>,
    pub quotas: Arc<QuotaMonitor>,
    pub llamaswap: Arc<LlamaSwapMonitor>,
    pub openclaw: Arc<OpenClawClient>,
    pub openclaw_voice: Arc<OpenClawVoiceEngine>,
    pub approvals: Arc<ApprovalStore>,
    pub media: Arc<MediaMonitor>,
    pub lyrics: Arc<LyricsService>,
    pub spotify: Arc<SpotifyControl>,
    pub plex: Arc<PlexControl>,
    pub idle: Arc<dyn IdleSecondsProvider>,
    pub bridge_stream: Arc<BridgeStream>,
    pub clipboard_bridge: Arc<ClipboardBridge>,
    pub notification_bridge: Arc<NotificationBridge>,
    pub docker: Arc<DockerMonitor>,
    pub ha: Arc<HomeAssistant>,
    pub obs: Arc<ObsMonitor>,
    pub mqtt_feed: Arc<MqttFeed>,
    pub mqtt_conn: Arc<MqttConnection>,
    pub mqtt_actions: Arc<MqttActions>,
    pub charge_guard: Arc<ChargeGuard>,
    pub control_deck: Arc<ControlDeck>,
    pub rule_engine: Arc<RuleEngine>,
    pub calendar: Arc<CalendarMonitor>,
    pub feeds: Arc<FeedMonitor>,
    pub photos: Arc<PhotoFrame>,
    pub cameras: Arc<CameraFeeds>,
    pub steam: Arc<SteamMonitor>,
    pub steam_library: Arc<SteamLibrary>,
    pub slack: Arc<SlackMonitor>,
    pub device_batteries: Arc<BatteryMonitor>,
    pub app_console: Arc<AppConsole>,
    pub stocks: Arc<StockService>,
    pub guba: Arc<GubaFeed>,
    pub spectrum: Arc<SpectrumAnalyzer>,
    pub phone_mic: Arc<PhoneMic>,
    pub timings: Arc<RequestTimings>,
    pub icon_commit: Arc<Mutex<()>>,
    pub shutdown_notify: Arc<Notify>,
    pub restart_requested: Arc<AtomicBool>,
    pub http_client: reqwest::Client,
}

impl AppState {
    pub fn request_shutdown(&self, restart: bool) {
        if restart {
            self.restart_requested.store(true, Ordering::Release);
        }
        self.shutdown_notify.notify_waiters();
    }

    pub fn phone_allowed(
        &self,
        meta: ListenerMeta,
        method: &str,
        path: &str,
        origin: &str,
        auth: Option<&str>,
    ) -> bool {
        if !meta.is_https {
            return false;
        }
        match meta.kind {
            ListenerKind::Usb => {
                self.usb.authorize(method, path, origin, auth) == hyperdeck_core::security::UsbAccess::Allowed
            }
            ListenerKind::Lan => {
                let lan = self.cfg.get().lan;
                hyperdeck_core::security::authorize_lan_request(&lan, method, path, origin, auth, None)
                    == hyperdeck_core::security::LanAccess::Phone
            }
            ListenerKind::Local => false,
        }
    }
}

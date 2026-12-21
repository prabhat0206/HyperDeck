use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, RwLock};

use crate::catalog;
use crate::helpers::{
    normalize_rule_days, normalize_shortcut_value, parse_wol_args, public_widget_options,
    stack_children, validate_console_profile,
};
use crate::icon_text::{cap_chars, repair_icon, slug};
use crate::jsonc::{parse_jsonc, parse_jsonc_value};
use crate::paths::{
    bump_file_mtime_if_not_newer, copy_private, file_mtime_dotnet_ticks, write_private_atomic,
};

static HH_MM_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([01]\d|2[0-3]):[0-5]\d$").unwrap());
static CAMERA_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9]{6,32}$").unwrap());
static STOCK_CODE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:(?:sh|sz|bj)[0-9]{6}|hk[0-9]{5}|us[a-z][a-z0-9]{0,7})$").unwrap()
});
static KEY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_.\-]{1,64}$").unwrap());

pub const DEFAULT_PAGES: [&str; 6] = ["home", "ai", "work", "system", "procs", "deck"];
pub const WEATHER_MODELS: [&str; 8] = [
    "gfs_seamless",
    "ecmwf_ifs025",
    "icon_seamless",
    "ukmo_seamless",
    "gem_seamless",
    "jma_seamless",
    "meteofrance_seamless",
    "cma_grapes_global",
];
pub const LANGUAGES: [&str; 25] = [
    "auto", "en", "tr", "de", "fr", "es", "it", "pt", "pt-BR", "ro", "nl", "pl", "ru", "el", "vi",
    "zh", "ja", "ko", "id", "th", "uk", "hi", "cs", "ar", "zh-Hant",
];
pub const RULE_TRIGGERS: [&str; 21] = [
    "session-waiting",
    "session-busy",
    "media-playing",
    "process-running",
    "app-in-front",
    "mic-in-use",
    "camera-in-use",
    "obs-live",
    "calendar-event",
    "cpu-above",
    "cpu-temp-above",
    "phone-battery-temp-above",
    "idle",
    "time",
    "push",
    "quota-above",
    "review-requested",
    "ci-failed",
    "battery-low",
    "ping-high",
    "always",
];
pub const RULE_ACTIONS: [&str; 5] = ["goto", "notify", "push", "shortcut", "night"];
pub const MIC_SOURCES: [&str; 6] = [
    "mic-camcorder",
    "mic",
    "mic-unprocessed",
    "mic-voice-recognition",
    "mic-voice-communication",
    "voice-performance",
];

// ---- Custom Serde helpers matching Config.cs converters

fn de_opt_in_bool<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    let v = Value::deserialize(d)?;
    Ok(matches!(v, Value::Bool(true)))
}

fn de_optional_true<'de, D: Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
    let v = Value::deserialize(d)?;
    Ok(if v == Value::Bool(true) { Some(true) } else { None })
}

fn de_lenient_string<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let v = Value::deserialize(d)?;
    Ok(v.as_str().unwrap_or("").to_string())
}

fn de_string_or_empty<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let v = Value::deserialize(d)?;
    Ok(v.as_str().unwrap_or("").to_string())
}

fn de_weather_unit<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let v = Value::deserialize(d)?;
    Ok(normalize_weather_unit(v.as_str()))
}

pub fn normalize_weather_unit(val: Option<&str>) -> String {
    if val
        .map(|s| s.trim().eq_ignore_ascii_case("fahrenheit"))
        .unwrap_or(false)
    {
        "fahrenheit".to_string()
    } else {
        "celsius".to_string()
    }
}

fn de_weather_model<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let v = Value::deserialize(d)?;
    Ok(normalize_weather_model(v.as_str()))
}

pub fn normalize_weather_model(val: Option<&str>) -> String {
    let trimmed = val.unwrap_or("").trim();
    WEATHER_MODELS
        .iter()
        .find(|m| m.eq_ignore_ascii_case(trimmed))
        .map(|s| (*s).to_string())
        .unwrap_or_default()
}

pub fn normalize_hour12(val: Option<&str>) -> String {
    match val.unwrap_or("").trim().to_ascii_lowercase().as_str() {
        "true" | "12h" => "true".to_string(),
        "auto" => "auto".to_string(),
        _ => "false".to_string(),
    }
}

fn de_hour12<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let v = Value::deserialize(d)?;
    Ok(match v {
        Value::Bool(true) => "true".to_string(),
        Value::Bool(false) => "false".to_string(),
        Value::String(ref s) => normalize_hour12(Some(s)),
        _ => "false".to_string(),
    })
}

fn ser_hour12<S: Serializer>(v: &str, s: S) -> Result<S::Ok, S::Error> {
    match v {
        "true" => s.serialize_bool(true),
        "auto" => s.serialize_str("auto"),
        _ => s.serialize_bool(false),
    }
}

fn de_llamaswap_refresh<'de, D: Deserializer<'de>>(d: D) -> Result<i32, D::Error> {
    let v = Value::deserialize(d)?;
    Ok(match v {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i as i32
            } else if let Some(f) = n.as_f64().filter(|f| f.is_finite()) {
                f.clamp(10.0, 3600.0).round() as i32
            } else {
                60
            }
        }
        _ => 60,
    })
}

fn de_llamaswap_section<'de, D: Deserializer<'de>>(d: D) -> Result<LlamaSwapConfig, D::Error> {
    let v = Value::deserialize(d)?;
    if v.is_object() {
        Ok(serde_json::from_value(v).unwrap_or_default())
    } else {
        Ok(LlamaSwapConfig::default())
    }
}

fn de_batteries_section<'de, D: Deserializer<'de>>(d: D) -> Result<BatteriesConfig, D::Error> {
    let v = Value::deserialize(d)?;
    if v.is_object() {
        Ok(serde_json::from_value(v).unwrap_or_default())
    } else {
        Ok(BatteriesConfig::default())
    }
}

fn default_lhm_port() -> i32 {
    8085
}
fn default_weather_city() -> String {
    "Tallinn".to_string()
}
fn default_weather_lat() -> f64 {
    59.437
}
fn default_weather_lon() -> f64 {
    24.745
}
fn default_weather_unit() -> String {
    "celsius".to_string()
}
fn default_ping_host() -> Option<String> {
    Some("1.1.1.1".to_string())
}
fn default_night_start() -> String {
    "00:30".to_string()
}
fn default_night_end() -> String {
    "07:30".to_string()
}
fn default_night_brightness() -> f64 {
    0.02
}
fn default_dim() -> i32 {
    45
}
fn default_auto() -> String {
    "auto".to_string()
}
fn default_monday() -> String {
    "monday".to_string()
}
fn default_false_str() -> String {
    "false".to_string()
}
fn default_90() -> i32 {
    90
}
fn default_70() -> i32 {
    70
}
fn default_30() -> i32 {
    30
}
fn default_5() -> i32 {
    5
}
fn default_20() -> i32 {
    20
}
fn default_15() -> i32 {
    15
}
fn default_10() -> i32 {
    10
}
fn default_3() -> i32 {
    3
}
fn default_off() -> String {
    "off".to_string()
}
fn default_landscape() -> String {
    "landscape".to_string()
}
fn default_default() -> String {
    "default".to_string()
}
fn default_accent() -> String {
    "#2dd4bf".to_string()
}
fn default_dots() -> String {
    "dots".to_string()
}
fn default_bottom() -> String {
    "bottom".to_string()
}
fn default_lan_port() -> i32 {
    8766
}
fn default_repo() -> String {
    "prabhat0206/HyperDeck".to_string()
}
fn default_providers() -> Vec<String> {
    vec![
        "claude".to_string(),
        "codex".to_string(),
        "antigravity".to_string(),
        "grok".to_string(),
    ]
}
fn default_2() -> i32 {
    2
}
fn default_8() -> i32 {
    8
}
fn default_60() -> i32 {
    60
}
fn default_plex_player() -> Option<String> {
    Some("http://127.0.0.1:32500".to_string())
}
fn default_shortcut_color() -> String {
    "#6b7280".to_string()
}
fn default_100_f64() -> f64 {
    100.0
}
fn default_one_f64() -> f64 {
    1.0
}
fn default_rule_when() -> String {
    "session-waiting".to_string()
}
fn default_rule_then() -> String {
    "goto".to_string()
}
fn default_50() -> i32 {
    50
}
fn default_80() -> i32 {
    80
}
fn default_ha() -> String {
    "ha".to_string()
}
fn default_mic_source() -> String {
    "mic-camcorder".to_string()
}
fn default_mic_endpoint() -> String {
    "CABLE Input".to_string()
}
fn default_150() -> i32 {
    150
}
fn default_obs_url() -> String {
    "ws://127.0.0.1:4455".to_string()
}
fn default_folder() -> String {
    "folder".to_string()
}
fn default_tcp() -> String {
    "tcp".to_string()
}
fn default_1883() -> i32 {
    1883
}
fn default_mqtt_ws_path() -> String {
    "/mqtt".to_string()
}
fn default_mqtt_button() -> Option<String> {
    Some("button".to_string())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AgentConfig {
    pub codex_bar: CodexBarConfig,
    pub controls: ControlDeckConfig,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_serial: Option<String>,
    pub ignored_device_serials: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adb_path: Option<String>,
    pub libre_hardware_monitor_port: i32,
    pub nvidia_smi: bool,
    pub weather: WeatherConfig,
    pub ping: PingConfig,
    pub night: NightConfig,
    pub display: DisplayConfig,
    pub lan: LanConfig,
    pub updates: UpdateConfig,
    pub claude: ClaudeConfig,
    pub stocks: Vec<String>,
    pub work_buddy: WorkBuddyConfig,
    pub cursor: CursorConfig,
    pub bridge: BridgeConfig,
    #[serde(deserialize_with = "de_batteries_section")]
    pub batteries: BatteriesConfig,
    pub pi: PiConfig,
    pub gentle_shell: GentleShellConfig,
    pub antigravity: AntigravityConfig,
    pub warp: WarpConfig,
    #[serde(deserialize_with = "de_llamaswap_section")]
    pub llama_swap: LlamaSwapConfig,
    #[serde(rename = "opencode")]
    pub open_code: OpenCodeConfig,
    #[serde(rename = "openclaw")]
    pub open_claw: OpenClawConfig,
    pub pages: Vec<PageConfig>,
    pub shortcuts: Vec<Shortcut>,
    pub rules: Vec<RuleConfig>,
    pub charge: ChargeConfig,
    pub phones: Vec<PhoneConfig>,
    pub calendars: Vec<CalendarSource>,
    pub feeds: Vec<FeedSource>,
    pub photos: PhotoFrameConfig,
    pub cameras: CameraConfig,
    pub home_assistant: HomeAssistantConfig,
    pub obs: ObsConfig,
    pub discord: DiscordConfig,
    pub console: ConsoleConfig,
    pub steam: SteamConfig,
    pub slack: SlackConfig,
    pub mqtt: MqttConfig,
    pub smart_devices: SmartDevicesConfig,
    pub phone_mic: PhoneMicConfig,
    pub voice_avatar: VoiceAvatarConfig,
    /// Set once the first-run setup in Settings was finished or skipped, so it is not offered again.
    /// A settings file without the key predates the setup and belongs to someone already set up, so
    /// a missing key reads as true; the file written on a fresh install says `false` explicitly.
    #[serde(default = "default_true")]
    pub onboarded: bool,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            codex_bar: CodexBarConfig::default(),
            controls: ControlDeckConfig::default(),
            device_serial: None,
            ignored_device_serials: Vec::new(),
            adb_path: None,
            libre_hardware_monitor_port: default_lhm_port(),
            nvidia_smi: true,
            weather: WeatherConfig::default(),
            ping: PingConfig::default(),
            night: NightConfig::default(),
            display: DisplayConfig::default(),
            lan: LanConfig::default(),
            updates: UpdateConfig::default(),
            claude: ClaudeConfig::default(),
            stocks: Vec::new(),
            work_buddy: WorkBuddyConfig::default(),
            cursor: CursorConfig::default(),
            bridge: BridgeConfig::default(),
            batteries: BatteriesConfig::default(),
            pi: PiConfig::default(),
            gentle_shell: GentleShellConfig::default(),
            antigravity: AntigravityConfig::default(),
            warp: WarpConfig::default(),
            llama_swap: LlamaSwapConfig::default(),
            open_code: OpenCodeConfig::default(),
            open_claw: OpenClawConfig::default(),
            pages: Vec::new(),
            shortcuts: Vec::new(),
            rules: Vec::new(),
            charge: ChargeConfig::default(),
            phones: Vec::new(),
            calendars: Vec::new(),
            feeds: Vec::new(),
            photos: PhotoFrameConfig::default(),
            cameras: CameraConfig::default(),
            home_assistant: HomeAssistantConfig::default(),
            obs: ObsConfig::default(),
            discord: DiscordConfig::default(),
            console: ConsoleConfig::default(),
            steam: SteamConfig::default(),
            slack: SlackConfig::default(),
            mqtt: MqttConfig::default(),
            smart_devices: SmartDevicesConfig::default(),
            phone_mic: PhoneMicConfig::default(),
            voice_avatar: VoiceAvatarConfig::default(),
            onboarded: false,
        }
    }
}

impl AgentConfig {
    pub fn uses_usb_device(&self, serial: &str) -> bool {
        (self
            .device_serial
            .as_deref()
            .is_none_or(|d| d.is_empty() || d == serial))
            && !self.ignored_device_serials.iter().any(|s| s == serial)
    }

    pub fn pages_for(&self, device_id: Option<&str>) -> Vec<&PageConfig> {
        let ids = device_id.and_then(|dev| {
            self.phones
                .iter()
                .find(|p| p.id == dev)
                .and_then(|p| p.pages.as_ref())
                .filter(|v| !v.is_empty())
        });
        let Some(ids) = ids else {
            return self.pages.iter().collect();
        };
        let chosen: Vec<&PageConfig> = self
            .pages
            .iter()
            .filter(|p| ids.iter().any(|id| id == &p.id))
            .collect();
        if chosen.is_empty() {
            self.pages.iter().collect()
        } else {
            chosen
        }
    }

    pub fn home_page_for(&self, device_id: Option<&str>) -> Option<String> {
        let dev = device_id?;
        let home = self
            .phones
            .iter()
            .find(|p| p.id == dev)
            .and_then(|p| p.home_page.as_ref())?;
        if self
            .pages_for(Some(dev))
            .into_iter()
            .any(|p| &p.id == home && p.enabled)
        {
            Some(home.clone())
        } else {
            None
        }
    }

    pub fn widgets(&self, enabled_pages_only: bool) -> Vec<WidgetConfig> {
        let mut out = Vec::new();
        for p in &self.pages {
            if enabled_pages_only && !p.enabled {
                continue;
            }
            for w in p.widgets.as_deref().unwrap_or(&[]) {
                out.push(w.clone());
                for c in stack_children(w) {
                    if c.enabled {
                        out.push(WidgetConfig {
                            id: c.id,
                            widget_type: c.widget_type,
                            options: c.options,
                            ..Default::default()
                        });
                    }
                }
            }
        }
        out
    }

    pub fn allow_kill(&self) -> bool {
        self.widgets(true)
            .into_iter()
            .any(|w| w.widget_type == "processes" && w.opt_bool("allowKill") != Some(false))
    }

    pub fn show_quota_overview(&self) -> bool {
        self.widgets(true).into_iter().any(|w| {
            matches!(w.widget_type.as_str(), "codexbar" | "quotas")
                && w.opt_bool("showOverview") == Some(true)
        })
    }

    pub fn show_grok_quota(&self) -> bool {
        self.show_provider_quota("grok")
    }

    pub fn show_antigravity_quota(&self) -> bool {
        self.show_provider_quota("antigravity")
    }

    fn show_provider_quota(&self, id: &str) -> bool {
        self.widgets(true).into_iter().any(|w| match w.widget_type.as_str() {
            "codexbar" | "quotas" => self.widget_includes_provider(&w, id),
            "clock" => w.opt_bool("status") != Some(false) && self.widget_includes_provider(&w, id),
            "quotaring" => w.opt_str("provider") == Some(id),
            _ => false,
        })
    }

    fn widget_includes_provider(&self, w: &WidgetConfig, id: &str) -> bool {
        if let Some(Value::Array(arr)) = w.opt("providers") {
            return arr.iter().any(|e| e.as_str() == Some(id));
        }
        self.codex_bar.providers.iter().any(|p| p == id)
    }

    pub fn to_public<F>(
        &self,
        device_id: Option<&str>,
        mut shortcut_icon: F,
        wallpaper_rev: Option<i64>,
        standby_for_phone: bool,
        bridge_exists: Option<bool>,
    ) -> Value
    where
        F: FnMut(&Shortcut) -> (Option<i64>, bool),
    {
        let standby_active = standby_for_phone
            && self
                .device_serial
                .as_deref()
                .is_some_and(|s| !s.is_empty() && self.uses_usb_device(s));
        let display = self.display.for_phone(standby_active);
        let pages_for_dev = self.pages_for(device_id);

        let public_pages: Vec<Value> = pages_for_dev
            .iter()
            .map(|p| {
                let widgets: Vec<Value> = p
                    .widgets
                    .as_deref()
                    .unwrap_or(&[])
                    .iter()
                    .map(|w| {
                        serde_json::json!({
                            "id": w.id,
                            "type": w.widget_type,
                            "x": w.x,
                            "y": w.y,
                            "w": w.w,
                            "h": w.h,
                            "appearance": w.appearance,
                            "upright": w.upright,
                            "landscapeHidden": w.landscape_hidden,
                            "options": public_widget_options(w),
                        })
                    })
                    .collect();
                serde_json::json!({
                    "id": p.id,
                    "title": p.title,
                    "icon": p.icon,
                    "enabled": p.enabled,
                    "idleSec": p.idle_sec,
                    "appearance": p.appearance,
                    "photoBg": p.photo_bg,
                    "upright": p.upright,
                    "widgets": widgets,
                })
            })
            .collect();

        let public_cameras: Vec<Value> = self
            .cameras
            .sources
            .iter()
            .map(|c| serde_json::json!({ "id": c.id, "fps": c.fps }))
            .collect();

        let public_shortcuts: Vec<Value> = self
            .shortcuts
            .iter()
            .map(|s| {
                let (icon_rev, icon_upload) = shortcut_icon(s);
                let toggle = s.toggle
                    || s.cmd == "builtin:mute"
                    || s.cmd == "builtin:phone-mic"
                    || s.cmd == "builtin:openclaw-talk";
                let cycle = s.cmd == "builtin:cycle"
                    && s.cycle.as_ref().is_some_and(|c| !c.is_empty());
                serde_json::json!({
                    "id": s.id,
                    "label": s.label,
                    "icon": s.icon,
                    "color": s.color,
                    "iconSize": s.icon_size,
                    "toggle": toggle,
                    "hold": s.long_press.is_some(),
                    "cycle": cycle,
                    "iconRev": icon_rev,
                    "iconUpload": icon_upload,
                })
            })
            .collect();

        let public_rules: Vec<Value> = self
            .rules
            .iter()
            .map(|r| {
                serde_json::json!({
                    "id": r.id,
                    "name": r.name,
                    "enabled": r.enabled,
                    "when": r.when,
                    "then": r.then,
                })
            })
            .collect();

        let has_hadash = pages_for_dev.iter().any(|p| {
            p.widgets.as_deref().unwrap_or(&[]).iter().any(|w| {
                w.widget_type == "hadash"
                    || stack_children(w)
                        .iter()
                        .any(|c| c.widget_type == "hadash")
            })
        });
        let home_assistant = if has_hadash {
            Some(serde_json::json!({
                "url": ha_address_for_phone(self.home_assistant.url.as_deref()),
                "alternatives": Vec::<String>::new(),
            }))
        } else {
            None
        };

        let enabled_widgets_for_dev: Vec<WidgetConfig> = pages_for_dev
            .iter()
            .filter(|p| p.enabled)
            .flat_map(|p| p.widgets.as_deref().unwrap_or(&[]))
            .flat_map(|w| {
                let mut v = vec![w.clone()];
                for c in stack_children(w) {
                    if c.enabled {
                        v.push(WidgetConfig {
                            id: c.id,
                            widget_type: c.widget_type,
                            options: c.options,
                            ..Default::default()
                        });
                    }
                }
                v
            })
            .collect();

        let mqtt_actions = mqtt_actions_for_phone(&self.mqtt, &enabled_widgets_for_dev);
        let public_smart_lights: Vec<Value> = self
            .smart_devices
            .lights
            .iter()
            .map(|l| {
                serde_json::json!({
                    "id": l.id,
                    "name": l.name,
                    "bleName": l.ble_name,
                    "family": l.family,
                    "musicSync": l.music_sync,
                })
            })
            .collect();

        serde_json::json!({
            "weather": self.weather,
            "codexBar": self.codex_bar,
            "night": self.night,
            "display": display,
            "homePage": self.home_page_for(device_id),
            "wallpaperRev": wallpaper_rev.map(|r| r.to_string()),
            "voiceAvatar": self.voice_avatar,
            "pages": public_pages,
            "cameras": public_cameras,
            "shortcuts": public_shortcuts,
            "rules": public_rules,
            "charge": {
                "enabled": self.charge.enabled,
                "min": self.charge.min,
                "max": self.charge.max,
            },
            "opencode": {
                "alwaysCountdownSec": self.open_code.always_countdown_sec,
            },
            "openclaw": {
                "enabled": self.open_claw.enabled,
                "sessions": self.open_claw.sessions,
                "shareConversation": self.open_claw.share_conversation,
                "alwaysCountdownSec": self.open_claw.always_countdown_sec,
                "voiceEnabled": self.open_claw.voice.enabled,
                "voiceMode": self.open_claw.voice.mode,
                "playbackTarget": self.open_claw.voice.playback_target,
                "vadBargeIn": self.open_claw.voice.vad_barge_in,
                "interruptOnSpeech": self.open_claw.voice.interrupt_on_speech,
                "silenceTimeoutMs": self.open_claw.voice.silence_timeout_ms,
            },
            "workBuddy": {
                "phoneApprovals": self.work_buddy.phone_approvals,
                "sessions": self.work_buddy.sessions,
                "onlyWhenAway": self.work_buddy.only_when_away,
            },
            "bridge": {
                "clipboard": self.bridge.clipboard,
                "notifications": self.bridge.notifications,
                "copyCodes": self.bridge.copy_codes,
                "supported": bridge_exists.unwrap_or(cfg!(target_os = "macos")),
            },
            "homeAssistant": home_assistant,
            "mqttActions": mqtt_actions,
            "smartDevices": {
                "enabled": self.smart_devices.enabled,
                "lights": public_smart_lights,
            },
        })
    }
}

fn ha_address_for_phone(url: Option<&str>) -> Option<String> {
    let text = url?.trim();
    if text.is_empty() {
        return None;
    }
    let lower = text.to_ascii_lowercase();
    if !lower.starts_with("http://") && !lower.starts_with("https://") {
        return None;
    }
    if let Some(scheme_end) = text.find("://") {
        let rest = &text[scheme_end + 3..];
        let host_part = rest.split('/').next().unwrap_or("");
        if let Some(at_pos) = host_part.find('@') {
            return Some(format!(
                "{}{}",
                &text[..scheme_end + 3],
                &rest[at_pos + 1..]
            ));
        }
    }
    Some(text.to_string())
}

fn mqtt_actions_for_phone(mqtt: &MqttConfig, widgets: &[WidgetConfig]) -> Option<Value> {
    let mut wanted = HashSet::new();
    for w in widgets {
        if w.widget_type == "mqtt" && w.opt_bool("control") == Some(true) {
            if let Some(actions_str) = w.opt_str("actions") {
                for id in actions_str.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    wanted.insert(id.to_string());
                }
            }
        }
    }
    if wanted.is_empty() {
        return None;
    }
    let shown: Vec<Value> = mqtt
        .actions
        .iter()
        .filter(|a| a.id.as_deref().is_some_and(|id| wanted.contains(id)))
        .map(|a| {
            serde_json::json!({
                "id": a.id,
                "name": a.name,
                "kind": a.kind,
                "askFirst": a.ask_first,
                "stateKey": a.state_key,
                "range": a.range.as_ref().map(|r| serde_json::json!({
                    "min": r.min,
                    "max": r.max,
                    "step": r.step,
                })),
            })
        })
        .collect();
    if shown.is_empty() {
        None
    } else {
        Some(Value::Array(shown))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CodexBarConfig {
    pub providers: Vec<String>,
    pub rotate: bool,
    pub page_size: i32,
    pub rotate_interval: i32,
    pub codex_live_quota: bool,
}

impl Default for CodexBarConfig {
    fn default() -> Self {
        Self {
            providers: default_providers(),
            rotate: true,
            page_size: default_2(),
            rotate_interval: default_8(),
            codex_live_quota: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ControlDeckConfig {
    pub allow_listening: bool,
    #[serde(deserialize_with = "de_lenient_string")]
    pub listen_device: String,
    pub allow_power: bool,
    pub allow_online_radio_logos: bool,
    #[serde(deserialize_with = "de_opt_in_bool")]
    pub linux_levels: bool,
    #[serde(deserialize_with = "de_opt_in_bool")]
    pub linux_listening: bool,
    pub actions: Vec<DeckAction>,
    pub profiles: Vec<DeckProfile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spotify_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spotify_device: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mixer_executable: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mixer_library: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spotify_client_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spotify_refresh_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plex_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plex_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plex_player_url: Option<String>,
}

impl Default for ControlDeckConfig {
    fn default() -> Self {
        Self {
            allow_listening: false,
            listen_device: String::new(),
            allow_power: false,
            allow_online_radio_logos: false,
            linux_levels: false,
            linux_listening: false,
            actions: Vec::new(),
            profiles: Vec::new(),
            spotify_token: None,
            spotify_device: None,
            mixer_executable: None,
            mixer_library: None,
            spotify_client_id: None,
            spotify_refresh_token: None,
            plex_url: None,
            plex_token: None,
            plex_player_url: default_plex_player(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DeckAction {
    pub id: String,
    pub label: String,
    pub kind: String,
    pub target: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub argument: Option<String>,
    pub value: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    pub enabled: bool,
}

impl Default for DeckAction {
    fn default() -> Self {
        Self {
            id: String::new(),
            label: String::new(),
            kind: "shortcut".to_string(),
            target: String::new(),
            argument: None,
            value: 0,
            device: None,
            icon: None,
            enabled: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct DeckProfile {
    pub id: String,
    pub label: String,
    pub levels: Vec<DeckLevel>,
    pub actions: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    pub defaults: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct DeckLevel {
    pub kind: String,
    pub id: String,
    pub volume: i32,
    pub muted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WeatherConfig {
    pub city: String,
    pub lat: f64,
    pub lon: f64,
    #[serde(deserialize_with = "de_weather_unit")]
    pub unit: String,
    #[serde(deserialize_with = "de_weather_model")]
    pub model: String,
}

impl Default for WeatherConfig {
    fn default() -> Self {
        Self {
            city: default_weather_city(),
            lat: default_weather_lat(),
            lon: default_weather_lon(),
            unit: default_weather_unit(),
            model: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PingConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    pub adapters: Vec<String>,
}

impl Default for PingConfig {
    fn default() -> Self {
        Self {
            host: default_ping_host(),
            adapters: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct NightConfig {
    pub enabled: bool,
    pub start: String,
    pub end: String,
    pub brightness: f64,
}

impl Default for NightConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            start: default_night_start(),
            end: default_night_end(),
            brightness: default_night_brightness(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WallpaperConfig {
    pub dim: i32,
    pub blur: i32,
}

impl Default for WallpaperConfig {
    fn default() -> Self {
        Self {
            dim: default_dim(),
            blur: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct AppearanceConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub style: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub font: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub font_scale: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub radius: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gap: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub padding: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page_padding: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub border: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shadow: Option<bool>,
}

impl AppearanceConfig {
    pub fn normalize(&mut self, widget: bool) {
        self.style = self.style.take().filter(|s| {
            matches!(
                s.as_str(),
                "default" | "cards" | "flat" | "borderless" | "seamless" | "glass"
            )
        });
        self.font = self.font.take().filter(|s| {
            matches!(
                s.as_str(),
                "default" | "sans" | "rounded" | "condensed" | "serif" | "mono"
            )
        });
        self.font_scale = self.font_scale.map(|s| s.clamp(50, 200));
        self.radius = self.radius.map(|v| v.clamp(0, 32));
        self.gap = if widget {
            None
        } else {
            self.gap.map(|v| v.clamp(0, 24))
        };
        self.padding = self.padding.map(|v| v.clamp(0, 24));
        self.page_padding = if widget {
            None
        } else {
            self.page_padding.map(|v| v.clamp(0, 32))
        };
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DisplayConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub appearance: Option<AppearanceConfig>,
    pub wallpaper: WallpaperConfig,
    pub language: String,
    pub show_seconds: bool,
    pub week_start: String,
    #[serde(deserialize_with = "de_hour12", serialize_with = "ser_hour12")]
    pub hour12: String,
    pub idle_return_sec: i32,
    pub vibrate: bool,
    pub finish_toast: bool,
    pub finish_sound: bool,
    #[serde(deserialize_with = "de_opt_in_bool")]
    pub approval_sound: bool,
    pub finish_sound_volume: i32,
    pub volume_keys: bool,
    pub standby: String,
    pub standby_grace_sec: i32,
    pub orientation: String,
    pub tablet_rows: bool,
    pub theme: String,
    pub accent: String,
    pub art_tint: bool,
    pub auto_brightness: bool,
    pub night_when_dark: bool,
    pub night_when_unreachable: bool,
    pub unreachable_night_delay_min: i32,
    pub proximity_wake: bool,
    pub pixel_shift: bool,
    pub controls_top: bool,
    pub page_bar: String,
    pub page_bar_side: String,
    pub idle_dim_min: i32,
    pub pin: bool,
    pub home_screen: bool,
    pub keep_awake: bool,
    pub open_on_connect: bool,
    pub follow_computer_lock: bool,
    pub wake_on_unlock: bool,
    pub lock_phone_with_shortcut: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub home_page: Option<String>,
    pub switch_countdown_sec: i32,
    pub touch_grace_sec: i32,
    pub min_dwell_sec: i32,
    pub hold_max_min: i32,
}

impl Default for DisplayConfig {
    fn default() -> Self {
        Self {
            appearance: None,
            wallpaper: WallpaperConfig::default(),
            language: default_auto(),
            show_seconds: true,
            week_start: default_monday(),
            hour12: default_false_str(),
            idle_return_sec: default_90(),
            vibrate: true,
            finish_toast: true,
            finish_sound: false,
            approval_sound: false,
            finish_sound_volume: default_70(),
            volume_keys: true,
            standby: default_off(),
            standby_grace_sec: default_30(),
            orientation: default_landscape(),
            tablet_rows: false,
            theme: default_default(),
            accent: default_accent(),
            art_tint: true,
            auto_brightness: false,
            night_when_dark: false,
            night_when_unreachable: false,
            unreachable_night_delay_min: default_5(),
            proximity_wake: true,
            pixel_shift: false,
            controls_top: false,
            page_bar: default_dots(),
            page_bar_side: default_bottom(),
            idle_dim_min: 0,
            pin: false,
            home_screen: false,
            keep_awake: true,
            open_on_connect: true,
            follow_computer_lock: false,
            wake_on_unlock: false,
            lock_phone_with_shortcut: false,
            home_page: None,
            switch_countdown_sec: default_3(),
            touch_grace_sec: default_20(),
            min_dwell_sec: default_15(),
            hold_max_min: default_30(),
        }
    }
}

impl DisplayConfig {
    pub fn for_phone(&self, standby_for_phone: bool) -> Self {
        if self.standby == "off" || standby_for_phone {
            return self.clone();
        }
        let mut copy = self.clone();
        copy.standby = "off".to_string();
        copy
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LanConfig {
    pub enabled: bool,
    pub port: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub webhook_token: Option<String>,
}

impl Default for LanConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            port: default_lan_port(),
            token: None,
            webhook_token: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct UpdateConfig {
    pub auto: bool,
    pub repo: String,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            auto: true,
            repo: default_repo(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ClaudeConfig {
    pub phone_approvals: bool,
    pub timeout_sec: i32,
    pub share_conversation: bool,
    pub only_when_away: bool,
    pub reply_on_stop: bool,
    #[serde(deserialize_with = "de_opt_in_bool")]
    pub answer_questions: bool,
    #[serde(deserialize_with = "de_opt_in_bool")]
    pub typed_answers: bool,
    pub share_session_titles: bool,
    pub watch_wsl: bool,
    pub extra_credential_dirs: Vec<ClaudeCredentialDir>,
}

impl Default for ClaudeConfig {
    fn default() -> Self {
        Self {
            phone_approvals: true,
            timeout_sec: default_90(),
            share_conversation: false,
            only_when_away: false,
            reply_on_stop: false,
            answer_questions: false,
            typed_answers: false,
            share_session_titles: false,
            watch_wsl: false,
            extra_credential_dirs: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ClaudeCredentialDir {
    pub label: String,
    pub dir: String,
}

impl ClaudeCredentialDir {
    pub const MAX_LABEL: usize = 20;

    pub fn full_path(&self) -> String {
        if let Some(rest) = self.dir.strip_prefix('~') {
            let home = std::env::var("HOME").unwrap_or_default();
            format!("{}{}", home, rest)
        } else {
            self.dir.clone()
        }
    }

    pub fn key_of(path: &str) -> String {
        let trimmed = path.trim_end_matches('/');
        if cfg!(target_os = "macos") || cfg!(target_os = "windows") {
            trimmed.to_ascii_lowercase()
        } else {
            trimmed.to_string()
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct CursorConfig {
    pub sessions: bool,
    pub watch_wsl: bool,
    pub phone_approvals: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct BatteriesConfig {
    #[serde(deserialize_with = "de_opt_in_bool")]
    pub corsair: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct PiConfig {
    pub sessions: bool,
    pub share_session_titles: bool,
    #[serde(deserialize_with = "de_opt_in_bool")]
    pub phone_approvals: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct GentleShellConfig {
    #[serde(deserialize_with = "de_opt_in_bool")]
    pub sessions: bool,
    #[serde(deserialize_with = "de_opt_in_bool")]
    pub share_session_titles: bool,
    #[serde(deserialize_with = "de_opt_in_bool")]
    pub phone_approvals: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct AntigravityConfig {
    pub sessions: bool,
    pub share_session_titles: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct WarpConfig {
    #[serde(deserialize_with = "de_opt_in_bool")]
    pub sessions: bool,
    #[serde(deserialize_with = "de_opt_in_bool")]
    pub share_session_titles: bool,
    #[serde(deserialize_with = "de_opt_in_bool")]
    pub include_cloud_runs: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WorkBuddyConfig {
    pub phone_approvals: bool,
    pub sessions: bool,
    pub timeout_sec: i32,
    pub only_when_away: bool,
}

impl Default for WorkBuddyConfig {
    fn default() -> Self {
        Self {
            phone_approvals: false,
            sessions: false,
            timeout_sec: default_90(),
            only_when_away: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct OpenCodeConfig {
    pub phone_approvals: bool,
    pub sessions: bool,
    pub timeout_sec: i32,
    pub only_when_away: bool,
    pub always_countdown_sec: i32,
    pub watch_wsl: bool,
    pub share_session_titles: bool,
}

impl Default for OpenCodeConfig {
    fn default() -> Self {
        Self {
            phone_approvals: false,
            sessions: false,
            timeout_sec: default_90(),
            only_when_away: false,
            always_countdown_sec: default_10(),
            watch_wsl: false,
            share_session_titles: false,
        }
    }
}

fn default_openclaw_silence_ms() -> i32 {
    900
}

fn default_openclaw_playback_target() -> String {
    "phone".to_string()
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct OpenClawVoiceConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speaker_voice: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default = "default_openclaw_playback_target")]
    pub playback_target: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_device: Option<String>,
    pub vad_barge_in: bool,
    pub interrupt_on_speech: bool,
    pub silence_timeout_ms: i32,
    pub use_phone_mic_for_mac: bool,
}

impl Default for OpenClawVoiceConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: default_auto(),
            provider: None,
            model: None,
            speaker_voice: None,
            language: None,
            playback_target: default_openclaw_playback_target(),
            output_device: None,
            vad_barge_in: true,
            interrupt_on_speech: true,
            silence_timeout_ms: default_openclaw_silence_ms(),
            use_phone_mic_for_mac: false,
        }
    }
}

/// Voice widget avatar, chosen in Mac Settings > Voice avatar (the widget itself has no picker).
/// Built-in characters/backgrounds ship with the panel; imported ones are files in
/// `<config_dir>/avatars/` (see `avatar_store`) described by the entries here.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct VoiceAvatarConfig {
    /// "anime" (painted or 3D character) or "classic" (the original robot).
    pub style: String,
    pub character: String,
    pub background: String,
    pub characters: Vec<AvatarCharacter>,
    pub backgrounds: Vec<AvatarBackground>,
}

/// An imported 3D (VRM) character with per-model framing/lighting tweaks.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct AvatarCharacter {
    pub id: String,
    pub label: String,
    /// Camera zoom: 1 frames head and shoulders; larger is closer.
    pub zoom: f64,
    /// Vertical camera offset in metres (positive looks higher).
    pub height: f64,
    /// Light intensity multiplier.
    pub brightness: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct AvatarBackground {
    pub id: String,
    pub label: String,
}

pub const AVATAR_BUILTIN_CHARACTERS: [&str; 2] = ["lavender", "sample3d"];
pub const AVATAR_BUILTIN_BACKGROUNDS: [&str; 3] = ["sakura", "twilight", "plain"];

impl Default for VoiceAvatarConfig {
    fn default() -> Self {
        Self {
            style: "anime".to_string(),
            character: "lavender".to_string(),
            background: "sakura".to_string(),
            characters: Vec::new(),
            backgrounds: Vec::new(),
        }
    }
}

impl Default for AvatarCharacter {
    fn default() -> Self {
        Self { id: String::new(), label: String::new(), zoom: 1.0, height: 0.0, brightness: 1.0 }
    }
}

fn clean_avatar_label(label: &str, fallback: &str) -> String {
    let s: String = label.trim().chars().filter(|c| !c.is_control()).take(40).collect();
    if s.is_empty() { fallback.to_string() } else { s }
}

impl VoiceAvatarConfig {
    pub fn normalize(&mut self) {
        if self.style != "classic" {
            self.style = "anime".to_string();
        }
        let mut seen = HashSet::new();
        self.characters.retain(|c| crate::avatar_store::valid_id(&c.id) && c.id.starts_with('v') && seen.insert(c.id.clone()));
        for c in &mut self.characters {
            c.label = clean_avatar_label(&c.label, "Imported avatar");
            c.zoom = if c.zoom.is_finite() { c.zoom.clamp(0.6, 1.8) } else { 1.0 };
            c.height = if c.height.is_finite() { c.height.clamp(-0.3, 0.3) } else { 0.0 };
            c.brightness = if c.brightness.is_finite() { c.brightness.clamp(0.4, 1.8) } else { 1.0 };
        }
        let mut seen = HashSet::new();
        self.backgrounds.retain(|b| crate::avatar_store::valid_id(&b.id) && b.id.starts_with('b') && seen.insert(b.id.clone()));
        for b in &mut self.backgrounds {
            b.label = clean_avatar_label(&b.label, "Imported background");
        }
        if !AVATAR_BUILTIN_CHARACTERS.contains(&self.character.as_str()) && !self.characters.iter().any(|c| c.id == self.character) {
            self.character = "lavender".to_string();
        }
        if !AVATAR_BUILTIN_BACKGROUNDS.contains(&self.background.as_str()) && !self.backgrounds.iter().any(|b| b.id == self.background) {
            self.background = "sakura".to_string();
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct OpenClawConfig {
    pub enabled: bool,
    pub auto_discover: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gateway_url: Option<String>,
    pub auth_mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_fingerprint: Option<String>,
    pub sessions: bool,
    pub share_session_titles: bool,
    pub share_conversation: bool,
    pub phone_approvals: bool,
    pub only_when_away: bool,
    pub timeout_sec: i32,
    pub always_countdown_sec: i32,
    pub hooks: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_session_key: Option<String>,
    pub voice: OpenClawVoiceConfig,
}

impl Default for OpenClawConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            auto_discover: true,
            gateway_url: None,
            auth_mode: default_auto(),
            token: None,
            password: None,
            tls_fingerprint: None,
            sessions: true,
            share_session_titles: false,
            share_conversation: false,
            phone_approvals: true,
            only_when_away: false,
            timeout_sec: default_90(),
            always_countdown_sec: default_10(),
            hooks: true,
            agent_id: None,
            default_session_key: None,
            voice: OpenClawVoiceConfig::default(),
        }
    }
}

impl OpenClawConfig {
    fn clean_opt(val: Option<&str>, max: usize) -> Option<String> {
        let cleaned: String = val
            .unwrap_or("")
            .chars()
            .filter(|c| !c.is_control())
            .collect();
        let trimmed = cleaned.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(cap_chars(trimmed, max))
        }
    }

    pub fn normalized(mut c: Self) -> Self {
        c.gateway_url = Self::clean_opt(c.gateway_url.as_deref(), 512).filter(|u| {
            let low = u.to_ascii_lowercase();
            low.starts_with("ws://")
                || low.starts_with("wss://")
                || low.starts_with("http://")
                || low.starts_with("https://")
        });
        c.auth_mode = match c.auth_mode.trim().to_ascii_lowercase().as_str() {
            "token" => "token".to_string(),
            "password" => "password".to_string(),
            "none" => "none".to_string(),
            _ => "auto".to_string(),
        };
        c.token = c.token.and_then(|t| {
            if t.is_empty() {
                None
            } else {
                Some(cap_chars(t.trim(), 2048))
            }
        });
        c.password = c.password.and_then(|p| {
            if p.is_empty() {
                None
            } else {
                Some(cap_chars(&p, 2048))
            }
        });
        c.tls_fingerprint = MqttConfig::clean_fingerprint(c.tls_fingerprint.as_deref());
        c.timeout_sec = c.timeout_sec.clamp(10, 3600);
        c.always_countdown_sec = c.always_countdown_sec.clamp(0, 60);
        c.agent_id = Self::clean_opt(c.agent_id.as_deref(), 128);
        c.default_session_key = Self::clean_opt(c.default_session_key.as_deref(), 256);

        c.voice.mode = match c.voice.mode.trim().to_ascii_lowercase().as_str() {
            "realtime" => "realtime".to_string(),
            "stt-tts" | "stt_tts" => "stt-tts".to_string(),
            "transcription" => "transcription".to_string(),
            _ => "auto".to_string(),
        };
        c.voice.provider = Self::clean_opt(c.voice.provider.as_deref(), 64);
        c.voice.model = Self::clean_opt(c.voice.model.as_deref(), 128);
        c.voice.speaker_voice = Self::clean_opt(c.voice.speaker_voice.as_deref(), 128);
        c.voice.language = Self::clean_opt(c.voice.language.as_deref(), 16)
            .map(|l| l.to_ascii_lowercase());
        c.voice.playback_target = match c.voice.playback_target.trim().to_ascii_lowercase().as_str() {
            "mac" => "mac".to_string(),
            "both" => "both".to_string(),
            _ => "phone".to_string(),
        };
        c.voice.output_device = Self::clean_opt(c.voice.output_device.as_deref(), 128);
        c.voice.silence_timeout_ms = c.voice.silence_timeout_ms.clamp(200, 5000);
        c
    }

    pub fn redact_json(root: &mut Map<String, Value>) {
        let Some(Value::Object(oc)) = root.get_mut("openclaw") else {
            return;
        };
        let token_set = oc
            .get("token")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.is_empty());
        let password_set = oc
            .get("password")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.is_empty());
        oc.remove("token");
        oc.remove("password");
        oc.insert("tokenSet".to_string(), Value::Bool(token_set));
        oc.insert("passwordSet".to_string(), Value::Bool(password_set));
    }

    pub fn keep_secrets(proposed: &mut AgentConfig, stored: &OpenClawConfig) {
        if proposed.open_claw.token.is_none() {
            if let Some(ref tok) = stored.token {
                proposed.open_claw.token = Some(tok.clone());
            }
        }
        if proposed.open_claw.password.is_none() {
            if let Some(ref pw) = stored.password {
                proposed.open_claw.password = Some(pw.clone());
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct BridgeConfig {
    pub clipboard: bool,
    pub notifications: bool,
    pub copy_codes: bool,
}

impl BridgeConfig {
    pub fn codes_active(&self) -> bool {
        self.copy_codes && self.notifications
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LlamaSwapConfig {
    #[serde(deserialize_with = "de_lenient_string")]
    pub url: String,
    #[serde(deserialize_with = "de_llamaswap_refresh")]
    pub refresh_seconds: i32,
}

impl Default for LlamaSwapConfig {
    fn default() -> Self {
        Self {
            url: String::new(),
            refresh_seconds: default_60(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PageConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub appearance: Option<AppearanceConfig>,
    pub id: String,
    pub title: String,
    #[serde(deserialize_with = "de_string_or_empty")]
    pub icon: String,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_sec: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub widgets: Option<Vec<WidgetConfig>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub photo_bg: Option<PhotoBgConfig>,
    #[serde(
        default,
        deserialize_with = "de_optional_true",
        skip_serializing_if = "Option::is_none"
    )]
    pub upright: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub page_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<HashMap<String, Value>>,
}

impl Default for PageConfig {
    fn default() -> Self {
        Self {
            appearance: None,
            id: String::new(),
            title: String::new(),
            icon: String::new(),
            enabled: true,
            idle_sec: None,
            widgets: None,
            photo_bg: None,
            upright: None,
            template: None,
            page_type: None,
            options: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PhotoBgConfig {
    pub enabled: bool,
    pub dim: i32,
}

impl Default for PhotoBgConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            dim: default_dim(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WidgetConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub appearance: Option<AppearanceConfig>,
    pub id: String,
    #[serde(rename = "type")]
    pub widget_type: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<HashMap<String, Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upright: Option<GridPlace>,
    #[serde(
        default,
        deserialize_with = "de_optional_true",
        skip_serializing_if = "Option::is_none"
    )]
    pub landscape_hidden: Option<bool>,
}

impl Default for WidgetConfig {
    fn default() -> Self {
        Self {
            appearance: None,
            id: String::new(),
            widget_type: String::new(),
            x: 0,
            y: 0,
            w: 1,
            h: 1,
            options: None,
            upright: None,
            landscape_hidden: None,
        }
    }
}

impl WidgetConfig {
    pub fn opt(&self, key: &str) -> Option<&Value> {
        self.options.as_ref()?.get(key)
    }
    pub fn opt_str(&self, key: &str) -> Option<&str> {
        self.opt(key)?.as_str()
    }
    pub fn opt_bool(&self, key: &str) -> Option<bool> {
        self.opt(key)?.as_bool()
    }
    pub fn opt_i64(&self, key: &str) -> Option<i64> {
        self.opt(key)?.as_i64()
    }
    pub fn set_opt(&mut self, key: &str, val: Value) {
        self.options
            .get_or_insert_with(HashMap::new)
            .insert(key.to_string(), val);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GridPlace {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Default for GridPlace {
    fn default() -> Self {
        Self {
            x: 0,
            y: 0,
            w: 1,
            h: 1,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Shortcut {
    pub id: String,
    pub label: String,
    #[serde(deserialize_with = "de_string_or_empty")]
    pub icon: String,
    pub color: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon_size: Option<String>,
    pub cmd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steps: Option<Vec<String>>,
    pub toggle: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub off_cmd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub off_args: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub long_press: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cycle: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<ShortcutValue>,
}

impl Default for Shortcut {
    fn default() -> Self {
        Self {
            id: String::new(),
            label: String::new(),
            icon: String::new(),
            color: default_shortcut_color(),
            icon_size: None,
            cmd: String::new(),
            args: None,
            cwd: None,
            steps: None,
            toggle: false,
            state_key: None,
            off_cmd: None,
            off_args: None,
            long_press: None,
            cycle: None,
            value: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ShortcutValue {
    pub min: f64,
    pub max: f64,
    pub step: f64,
}

impl Default for ShortcutValue {
    fn default() -> Self {
        Self {
            min: 0.0,
            max: default_100_f64(),
            step: default_one_f64(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RuleConfig {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub when: String,
    #[serde(rename = "match", skip_serializing_if = "Option::is_none")]
    pub match_expr: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<f64>,
    pub then: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub level: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub push_value: Option<String>,
    pub while_active: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shortcut: Option<String>,
    pub priority: i32,
    pub for_sec: i32,
    pub cooldown_min: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub days: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub during: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub countdown_sec: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub op: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arg: Option<String>,
}

// Custom rename for "match" field
impl Default for RuleConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            enabled: true,
            when: default_rule_when(),
            match_expr: None,
            value: None,
            then: default_rule_then(),
            page: None,
            text: None,
            level: None,
            key: None,
            push_value: None,
            while_active: true,
            shortcut: None,
            priority: default_5(),
            for_sec: 0,
            cooldown_min: 0,
            days: None,
            during: None,
            countdown_sec: None,
            op: None,
            arg: None,
        }
    }
}

// Fix "match" field name in serde output via wrapper or attribute — note in Rust `match` is keyword, so rename!
// Let's double-check RuleConfig JSON: yes, `match` in Config.cs!

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ChargeConfig {
    pub enabled: bool,
    pub min: i32,
    pub max: i32,
    pub method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_shortcut: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub off_shortcut: Option<String>,
}

impl Default for ChargeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            min: default_50(),
            max: default_80(),
            method: default_ha(),
            entity: None,
            on_shortcut: None,
            off_shortcut: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct PhoneConfig {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pages: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub home_page: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct CalendarSource {
    pub name: String,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct FeedSource {
    pub name: String,
    pub url: String,
    pub category: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PhotoFrameConfig {
    pub source: String,
    pub folder: String,
    pub subfolders: bool,
    pub immich_url: String,
    pub immich_key: String,
    pub immich_album: String,
    pub immich_album_name: String,
}

impl Default for PhotoFrameConfig {
    fn default() -> Self {
        Self {
            source: default_folder(),
            folder: String::new(),
            subfolders: true,
            immich_url: String::new(),
            immich_key: String::new(),
            immich_album: String::new(),
            immich_album_name: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct CameraConfig {
    pub ffmpeg: String,
    pub sources: Vec<CameraSource>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CameraSource {
    pub id: String,
    pub name: String,
    pub url: String,
    pub transport: String,
    pub fps: i32,
}

impl Default for CameraSource {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            url: String::new(),
            transport: default_tcp(),
            fps: default_5(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct HomeAssistantConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ObsConfig {
    pub enabled: bool,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
}

impl Default for ObsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            url: default_obs_url(),
            password: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct DiscordConfig {
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    pub allow_control: bool,
    pub screen_share: bool,
    pub chat: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ConsoleConfig {
    pub profiles: Vec<ConsoleProfile>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ConsoleProfile {
    pub id: String,
    pub label: String,
    pub apps: String,
    pub keys: Vec<ConsoleKey>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dial_left: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dial_right: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dial_press: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ConsoleKey {
    pub label: String,
    pub keys: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct SteamConfig {
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steam_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct SlackConfig {
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

impl SlackConfig {
    pub fn redact_json(root: &mut Map<String, Value>) {
        let Some(Value::Object(slack)) = root.get_mut("slack") else {
            return;
        };
        let is_set = slack
            .get("token")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.is_empty());
        slack.remove("token");
        slack.insert("tokenSet".to_string(), Value::Bool(is_set));
    }

    pub fn keep_token(proposed: &mut AgentConfig, stored: &SlackConfig) -> bool {
        if proposed.slack.token.is_none() {
            if let Some(ref tok) = stored.token {
                proposed.slack.token = Some(tok.clone());
                return true;
            }
        }
        false
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct MqttSubscription {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MqttAction {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload_off: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub range: Option<ShortcutValue>,
    pub qos: i32,
    pub retain: bool,
    pub ask_first: bool,
}

impl Default for MqttAction {
    fn default() -> Self {
        Self {
            id: None,
            name: None,
            kind: default_mqtt_button(),
            topic: None,
            payload: None,
            payload_off: None,
            state_key: None,
            range: None,
            qos: 0,
            retain: false,
            ask_first: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MqttConfig {
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    pub port: i32,
    pub transport: String,
    pub web_socket_path: String,
    pub tls: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ca_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned_fingerprint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    pub keep_alive_sec: i32,
    pub clean_session: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub will_topic: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub will_payload: Option<String>,
    pub will_qos: i32,
    pub will_retain: bool,
    pub subscriptions: Vec<MqttSubscription>,
    pub actions: Vec<MqttAction>,
}

impl Default for MqttConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            host: None,
            port: default_1883(),
            transport: default_tcp(),
            web_socket_path: default_mqtt_ws_path(),
            tls: false,
            ca_file: None,
            pinned_fingerprint: None,
            client_id: None,
            username: None,
            password: None,
            keep_alive_sec: default_60(),
            clean_session: true,
            will_topic: None,
            will_payload: None,
            will_qos: 0,
            will_retain: false,
            subscriptions: Vec::new(),
            actions: Vec::new(),
        }
    }
}

impl MqttConfig {
    fn clean(text: Option<&str>, max: usize) -> Option<String> {
        let t: String = text
            .unwrap_or("")
            .chars()
            .filter(|c| !c.is_control())
            .collect();
        let t = t.trim();
        if t.is_empty() {
            None
        } else {
            Some(cap_chars(t, max))
        }
    }

    fn clean_fingerprint(text: Option<&str>) -> Option<String> {
        let hex: String = text
            .unwrap_or("")
            .chars()
            .filter(|&c| c != ':' && c != ' ' && c != '-')
            .collect::<String>()
            .to_ascii_lowercase();
        if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            Some(hex)
        } else {
            None
        }
    }

    fn valid_topic(topic: &str) -> bool {
        !topic.is_empty()
            && topic.chars().count() <= 256
            && !topic.starts_with('$')
            && !topic
                .chars()
                .any(|c| c.is_control() || c == '+' || c == '#')
    }

    fn valid_filter(filter: &str) -> bool {
        if filter.is_empty()
            || filter.chars().count() > 256
            || filter.chars().any(char::is_control)
            || filter.starts_with("$share/")
        {
            return false;
        }
        let levels: Vec<&str> = filter.split('/').collect();
        for (i, level) in levels.iter().enumerate() {
            if level.contains('#') && (*level != "#" || i + 1 != levels.len()) {
                return false;
            }
            if level.contains('+') && *level != "+" {
                return false;
            }
        }
        true
    }

    pub fn normalized(mut c: Self) -> Self {
        let host = c.host.as_deref().unwrap_or("").trim();
        c.host = if host.is_empty() {
            None
        } else {
            Some(cap_chars(host, 253))
        };
        if !(1..=65535).contains(&c.port) {
            c.port = 1883;
        }
        c.transport = if c.transport.trim().eq_ignore_ascii_case("websocket") {
            "websocket".to_string()
        } else {
            "tcp".to_string()
        };
        let mut path = c.web_socket_path.trim().to_string();
        if path.is_empty() {
            path = "/mqtt".to_string();
        }
        if !path.starts_with('/') {
            path = format!("/{}", path);
        }
        if path.chars().count() > 200
            || path
                .chars()
                .any(|ch| ch.is_control() || matches!(ch, ' ' | '?' | '#' | '\\'))
        {
            path = "/mqtt".to_string();
        }
        c.web_socket_path = path;
        c.ca_file = Self::clean(c.ca_file.as_deref(), 1024);
        c.pinned_fingerprint = Self::clean_fingerprint(c.pinned_fingerprint.as_deref());
        c.client_id = Self::clean(c.client_id.as_deref(), 128);
        c.username = Self::clean(c.username.as_deref(), 256);
        c.password = c.password.and_then(|p| {
            if p.is_empty() {
                None
            } else {
                Some(cap_chars(&p, 1024))
            }
        });
        c.keep_alive_sec = if c.keep_alive_sec <= 0 {
            60
        } else {
            c.keep_alive_sec.clamp(5, 600)
        };
        let will = Self::clean(c.will_topic.as_deref(), 256)
            .filter(|w| !w.chars().any(|ch| matches!(ch, '+' | '#' | '\0')));
        c.will_topic = will;
        c.will_payload = if c.will_topic.is_none() {
            None
        } else {
            c.will_payload.and_then(|p| {
                if p.is_empty() {
                    None
                } else {
                    Some(cap_chars(&p, 1024))
                }
            })
        };
        c.will_qos = c.will_qos.clamp(0, 2);
        if c.will_topic.is_none() {
            c.will_retain = false;
        }

        let mut sub_keys = HashSet::new();
        c.subscriptions = c
            .subscriptions
            .into_iter()
            .filter_map(|s| {
                let topic = s.topic.as_deref()?.trim().to_string();
                let key = s.key.as_deref()?.trim().to_string();
                if !Self::valid_filter(&topic) || !KEY_RE.is_match(&key) || !sub_keys.insert(key.clone()) {
                    return None;
                }
                Some(MqttSubscription {
                    topic: Some(topic),
                    key: Some(key),
                    field: Self::clean(s.field.as_deref(), 128),
                    unit: Self::clean(s.unit.as_deref(), 16),
                })
            })
            .take(32)
            .collect();

        let mut act_ids = HashSet::new();
        c.actions = c
            .actions
            .into_iter()
            .filter_map(|a| {
                let id = a.id.as_deref()?.trim().to_string();
                let topic = a.topic.as_deref()?.trim().to_string();
                if !KEY_RE.is_match(&id) || !Self::valid_topic(&topic) {
                    return None;
                }
                let kind = a
                    .kind
                    .as_deref()
                    .unwrap_or("button")
                    .trim()
                    .to_ascii_lowercase();
                if a.payload.as_ref().is_some_and(|p| p.chars().count() > 1024)
                    || a.payload_off
                        .as_ref()
                        .is_some_and(|p| p.chars().count() > 1024)
                {
                    return None;
                }
                let payload = a.payload.filter(|p| !p.is_empty()).unwrap_or_default();
                let state_key = a
                    .state_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|k| !k.is_empty())
                    .map(str::to_string);
                if state_key.as_ref().is_some_and(|k| !KEY_RE.is_match(k)) {
                    return None;
                }
                let mut action = MqttAction {
                    id: Some(id.clone()),
                    name: Self::clean(a.name.as_deref(), 64).or_else(|| Some(id.clone())),
                    kind: Some(kind.clone()),
                    topic: Some(topic),
                    payload: Some(payload.clone()),
                    payload_off: None,
                    state_key: None,
                    range: None,
                    qos: a.qos.clamp(0, 2),
                    retain: a.retain,
                    ask_first: a.ask_first,
                };
                match kind.as_str() {
                    "button" => {}
                    "toggle" => {
                        let off = a.payload_off.filter(|p| !p.is_empty())?;
                        let sk = state_key?;
                        if payload.is_empty() {
                            return None;
                        }
                        action.payload_off = Some(off);
                        action.state_key = Some(sk);
                    }
                    "slider" => {
                        let range = a.range?;
                        if !payload.contains("{value}") {
                            return None;
                        }
                        action.range = Some(crate::helpers::clamp_range(&range));
                        action.state_key = state_key;
                    }
                    _ => return None,
                }
                if !act_ids.insert(id) {
                    return None;
                }
                Some(action)
            })
            .take(32)
            .collect();

        c
    }

    pub fn redact_json(root: &mut Map<String, Value>) {
        let Some(Value::Object(mqtt)) = root.get_mut("mqtt") else {
            return;
        };
        let is_set = mqtt
            .get("password")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.is_empty());
        mqtt.remove("password");
        mqtt.insert("passwordSet".to_string(), Value::Bool(is_set));
    }

    fn broker_identity(c: &MqttConfig) -> (Option<String>, i32, Option<String>, String, String, bool) {
        let n = Self::normalized(MqttConfig {
            host: c.host.clone(),
            port: c.port,
            username: c.username.clone(),
            transport: c.transport.clone(),
            web_socket_path: c.web_socket_path.clone(),
            tls: c.tls,
            ..Default::default()
        });
        (
            n.host,
            n.port,
            n.username,
            n.transport,
            n.web_socket_path,
            n.tls,
        )
    }

    pub fn keep_password(proposed: &mut AgentConfig, stored: &MqttConfig) -> bool {
        if proposed.mqtt.password.is_none()
            && stored.password.is_some()
            && Self::broker_identity(&proposed.mqtt) == Self::broker_identity(stored)
        {
            proposed.mqtt.password = stored.password.clone();
            return true;
        }
        false
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct SmartDevicesConfig {
    pub enabled: bool,
    pub lights: Vec<SmartLightConfig>,
}

fn default_spi_chip() -> u8 {
    4
}
fn default_spi_pixels() -> u16 {
    60
}
fn default_spi_order() -> u8 {
    1
}
fn default_light_family() -> String {
    "auto".to_string()
}

fn default_music_sync_mode() -> String {
    "beatCycle".to_string()
}
fn default_music_primary_color() -> String {
    "#ff2a6d".to_string()
}
fn default_music_palette() -> Vec<String> {
    vec![
        "#ff2a6d".to_string(),
        "#ff9e00".to_string(),
        "#00f5d4".to_string(),
        "#3a86ff".to_string(),
    ]
}
fn default_music_floor() -> u8 {
    12
}
fn default_music_max() -> u8 {
    100
}
fn default_music_sensitivity() -> u8 {
    100
}
fn default_music_smoothing() -> u8 {
    45
}
fn default_music_beat_punch() -> u8 {
    55
}

pub fn normalize_hex_color(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_start_matches('#');
    if trimmed.len() == 6 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(format!("#{}", trimmed.to_ascii_lowercase()))
    } else {
        None
    }
}

pub fn normalize_music_sync_mode(raw: &str) -> String {
    match raw.trim() {
        "pulse"
        | "singleDynamic"
        | "singleFlash"
        | "beatCycle"
        | "frequencyBlend"
        | "energyShift"
        | "effectModulate" => raw.trim().to_string(),
        "pulseColor" => "pulse".to_string(),
        "single" | "dynamic" => "singleDynamic".to_string(),
        "flash" | "strobe" => "singleFlash".to_string(),
        "beat" => "beatCycle".to_string(),
        "bands" | "freq" => "frequencyBlend".to_string(),
        "energy" | "gradient" => "energyShift".to_string(),
        "effect" => "effectModulate".to_string(),
        _ => default_music_sync_mode(),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct SmartLightMusicSyncConfig {
    pub enabled: bool,
    #[serde(default = "default_music_sync_mode")]
    pub mode: String,
    #[serde(default = "default_music_primary_color")]
    pub primary_color: String,
    #[serde(default = "default_music_palette")]
    pub palette: Vec<String>,
    #[serde(default = "default_music_floor")]
    pub floor_brightness: u8,
    #[serde(default = "default_music_max")]
    pub max_brightness: u8,
    #[serde(default = "default_music_sensitivity")]
    pub sensitivity: u8,
    #[serde(default = "default_music_smoothing")]
    pub smoothing: u8,
    #[serde(default = "default_music_beat_punch")]
    pub beat_punch: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effect_mode: Option<u8>,
    pub delay_ms: u16,
    #[serde(default = "default_true")]
    pub auto_delay: bool,
    #[serde(default = "default_true")]
    pub auto_pause_silence: bool,
    pub app_filter: String,
}

impl Default for SmartLightMusicSyncConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: default_music_sync_mode(),
            primary_color: default_music_primary_color(),
            palette: default_music_palette(),
            floor_brightness: default_music_floor(),
            max_brightness: default_music_max(),
            sensitivity: default_music_sensitivity(),
            smoothing: default_music_smoothing(),
            beat_punch: default_music_beat_punch(),
            effect_mode: None,
            delay_ms: 0,
            auto_delay: true,
            auto_pause_silence: true,
            app_filter: String::new(),
        }
    }
}

impl SmartLightMusicSyncConfig {
    pub fn normalized(mut c: Self) -> Self {
        c.mode = normalize_music_sync_mode(&c.mode);
        c.primary_color = normalize_hex_color(&c.primary_color)
            .unwrap_or_else(default_music_primary_color);
        let mut pal: Vec<String> = c
            .palette
            .into_iter()
            .filter_map(|s| normalize_hex_color(&s))
            .take(8)
            .collect();
        if pal.is_empty() {
            pal = default_music_palette();
        }
        c.palette = pal;
        c.floor_brightness = c.floor_brightness.min(90);
        c.max_brightness = c.max_brightness.clamp(10, 100).max(c.floor_brightness);
        c.sensitivity = c.sensitivity.clamp(10, 200);
        c.smoothing = c.smoothing.min(95);
        c.beat_punch = c.beat_punch.min(100);
        c.delay_ms = c.delay_ms.min(500);
        c.app_filter = cap_chars(c.app_filter.trim(), 128);
        c
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SmartLightConfig {
    pub id: String,
    pub name: String,
    pub peripheral_id: String,
    pub ble_name: String,
    #[serde(default = "default_light_family")]
    pub family: String,
    #[serde(default = "default_true")]
    pub auto_connect: bool,
    #[serde(default = "default_spi_chip")]
    pub spi_chip: u8,
    #[serde(default = "default_spi_pixels")]
    pub spi_pixels: u16,
    #[serde(default = "default_spi_order")]
    pub spi_order: u8,
    #[serde(default)]
    pub music_sync: SmartLightMusicSyncConfig,
}

impl Default for SmartLightConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            peripheral_id: String::new(),
            ble_name: String::new(),
            family: default_light_family(),
            auto_connect: true,
            spi_chip: default_spi_chip(),
            spi_pixels: default_spi_pixels(),
            spi_order: default_spi_order(),
            music_sync: SmartLightMusicSyncConfig::default(),
        }
    }
}

impl SmartDevicesConfig {
    pub fn normalized(mut c: Self) -> Self {
        let mut seen_ids = HashSet::new();
        let mut seen_periphs = HashSet::new();
        let mut out = Vec::new();
        for mut l in c.lights.into_iter().take(32) {
            l.peripheral_id = l.peripheral_id.trim().to_string();
            if l.peripheral_id.is_empty()
                || l.peripheral_id.chars().count() > 128
                || l.peripheral_id.chars().any(|ch| ch.is_control())
            {
                continue;
            }
            let pkey = l.peripheral_id.to_ascii_lowercase();
            if !seen_periphs.insert(pkey) {
                continue;
            }
            l.ble_name = cap_chars(l.ble_name.trim(), 64);
            l.name = cap_chars(l.name.trim(), 64);
            if l.name.is_empty() {
                l.name = if !l.ble_name.is_empty() {
                    l.ble_name.clone()
                } else {
                    "LED Strip".to_string()
                };
            }
            let base_id = if !l.id.trim().is_empty() {
                slug(&l.id)
            } else {
                slug(&l.name)
            };
            let base_id = if base_id.is_empty() {
                "light".to_string()
            } else {
                cap_chars(&base_id, 48)
            };
            let mut unique_id = base_id.clone();
            let mut n = 2;
            while !seen_ids.insert(unique_id.clone()) {
                unique_id = format!("{}-{}", base_id, n);
                n += 1;
            }
            l.id = unique_id;
            let fam = l.family.trim();
            l.family = if fam.is_empty() || fam.eq_ignore_ascii_case("auto") {
                "auto".to_string()
            } else {
                cap_chars(fam, 32)
            };
            l.spi_chip = l.spi_chip.clamp(1, 20);
            l.spi_pixels = l.spi_pixels.clamp(1, 1024);
            l.spi_order = l.spi_order.clamp(1, 12);
            l.music_sync = SmartLightMusicSyncConfig::normalized(l.music_sync);
            out.push(l);
        }
        c.lights = out;
        c
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PhoneMicConfig {
    pub enabled: bool,
    pub source: String,
    pub endpoint: String,
    pub latency_ms: i32,
    pub max_buffer_ms: i32,
    pub gain: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_path: Option<String>,
    pub start_muted: bool,
}

impl Default for PhoneMicConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            source: default_mic_source(),
            endpoint: default_mic_endpoint(),
            latency_ms: default_50(),
            max_buffer_ms: default_150(),
            gain: default_one_f64(),
            server_path: None,
            start_muted: false,
        }
    }
}

fn new_token() -> String {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

fn normalize_llama_swap_url(u: &str) -> String {
    let u = u.trim();
    if u.is_empty() {
        return String::new();
    }
    let end = u.find(['?', '#']).unwrap_or(u.len());
    let (scheme, rest) = if let Some(sep) = u[..end].find("://") {
        let s = u[..sep].to_ascii_lowercase();
        if s != "http" && s != "https" {
            return String::new();
        }
        (s, &u[sep + 3..])
    } else {
        ("http".to_string(), u)
    };
    let cut = rest.find(['?', '#']).unwrap_or(rest.len());
    let rest = &rest[..cut];
    let (host, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx + 1..]),
        None => (rest, ""),
    };
    if host.is_empty() || host.chars().any(char::is_whitespace) {
        return String::new();
    }
    let path = path.trim_end_matches('/');
    let candidate = if path.is_empty() {
        format!("{}://{}", scheme, host)
    } else {
        format!("{}://{}/{}", scheme, host, path) + "/"
    };
    candidate
}

fn normalize_plex_url(value: Option<&str>) -> Option<String> {
    let text = value.unwrap_or("").trim().trim_end_matches('/');
    if text.is_empty()
        || text.chars().count() > 2048
        || text.chars().any(|c| c <= ' ' || c == '?' || c == '#')
    {
        return None;
    }
    let lower = text.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return None;
    }
    let rest = &text[text.find("://").unwrap() + 3..];
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    Some(text.to_string())
}

fn normalize_stock_code(code: &str) -> Option<String> {
    let v = code.trim().to_ascii_lowercase();
    if STOCK_CODE_RE.is_match(&v) {
        Some(v)
    } else {
        None
    }
}

pub fn normalize_config(mut c: AgentConfig, stale_ids: Option<&HashSet<String>>) -> AgentConfig {
    if !(1..=65535).contains(&c.libre_hardware_monitor_port) {
        c.libre_hardware_monitor_port = 8085;
    }
    c.weather.unit = normalize_weather_unit(Some(&c.weather.unit));
    c.weather.model = normalize_weather_model(Some(&c.weather.model));

    let mut seen_prov = HashSet::new();
    c.codex_bar.providers = c
        .codex_bar
        .providers
        .into_iter()
        .filter(|p| matches!(p.as_str(), "claude" | "codex" | "antigravity" | "grok"))
        .filter(|p| seen_prov.insert(p.clone()))
        .collect();
    c.codex_bar.page_size = c.codex_bar.page_size.clamp(0, 6);
    c.codex_bar.rotate_interval = c.codex_bar.rotate_interval.clamp(2, 300);

    c.controls.listen_device = c.controls.listen_device.trim().to_string();
    let mut act_seen = HashSet::new();
    c.controls.actions = c
        .controls
        .actions
        .into_iter()
        .filter(|a| !a.id.trim().is_empty())
        .filter(|a| act_seen.insert(a.id.clone()))
        .take(512)
        .map(|mut a| {
            if a.label.is_empty() {
                a.label = a.id.clone();
            }
            a
        })
        .collect();
    let mut prof_seen = HashSet::new();
    c.controls.profiles = c
        .controls
        .profiles
        .into_iter()
        .filter(|p| !p.id.trim().is_empty())
        .filter(|p| prof_seen.insert(p.id.clone()))
        .take(128)
        .map(|mut p| {
            p.levels.truncate(512);
            p.actions.retain(|a| !a.is_empty());
            p.actions.truncate(64);
            if p.label.is_empty() {
                p.label = p.id.clone();
            }
            p
        })
        .collect();
    c.controls.plex_url = normalize_plex_url(c.controls.plex_url.as_deref());
    c.controls.plex_player_url =
        normalize_plex_url(c.controls.plex_player_url.as_deref()).or_else(default_plex_player);
    c.controls.plex_token = c.controls.plex_token.and_then(|tok| {
        let clean: String = tok.chars().filter(|ch| !ch.is_control()).collect();
        let trimmed = clean.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(cap_chars(trimmed, 256))
        }
    });

    let mut ig_seen = HashSet::new();
    c.ignored_device_serials = c
        .ignored_device_serials
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && ig_seen.insert(s.clone()))
        .collect();

    let mut stock_seen = HashSet::new();
    c.stocks = c
        .stocks
        .into_iter()
        .filter_map(|s| normalize_stock_code(&s))
        .filter(|s| stock_seen.insert(s.clone()))
        .take(20)
        .collect();

    c.work_buddy.timeout_sec = c.work_buddy.timeout_sec.clamp(10, 3600);
    if let Some(ref mut ap) = c.display.appearance {
        ap.normalize(false);
    }
    c.display.hour12 = normalize_hour12(Some(&c.display.hour12));
    c.display.week_start = match c.display.week_start.as_str() {
        "auto" | "sunday" => c.display.week_start,
        _ => "monday".to_string(),
    };
    c.display.page_bar = match c.display.page_bar.as_str() {
        "dots" | "auto" | "bar" | "hidden" => c.display.page_bar,
        _ => "dots".to_string(),
    };
    c.display.page_bar_side = match c.display.page_bar_side.as_str() {
        "bottom" | "left" | "right" => c.display.page_bar_side,
        _ => "bottom".to_string(),
    };
    c.display.idle_return_sec = c.display.idle_return_sec.clamp(0, 3600);
    c.display.idle_dim_min = c.display.idle_dim_min.clamp(0, 1440);
    c.voice_avatar.normalize();
    c.display.wallpaper.dim = c.display.wallpaper.dim.clamp(0, 90);
    c.display.wallpaper.blur = c.display.wallpaper.blur.clamp(0, 20);
    c.display.unreachable_night_delay_min = c.display.unreachable_night_delay_min.clamp(1, 30);
    let lang = c.display.language.trim();
    c.display.language = LANGUAGES
        .iter()
        .find(|l| l.eq_ignore_ascii_case(lang))
        .map(|s| (*s).to_string())
        .unwrap_or_else(|| "auto".to_string());
    c.display.switch_countdown_sec = c.display.switch_countdown_sec.clamp(0, 30);
    c.display.touch_grace_sec = c.display.touch_grace_sec.clamp(0, 600);
    c.display.min_dwell_sec = c.display.min_dwell_sec.clamp(0, 600);
    c.display.hold_max_min = c.display.hold_max_min.clamp(0, 1440);
    c.display.finish_sound_volume = c.display.finish_sound_volume.clamp(10, 100);
    c.display.standby = match c.display.standby.trim().to_ascii_lowercase().as_str() {
        "power" => "power".to_string(),
        "data" => "data".to_string(),
        _ => "off".to_string(),
    };
    c.display.standby_grace_sec = c.display.standby_grace_sec.clamp(3, 600);

    let ping_host = c.ping.host.as_deref().unwrap_or("").trim().to_string();
    c.ping.host = if ping_host.chars().count() > 253
        || ping_host.chars().any(|ch| ch <= ' ' || ch > '~')
    {
        Some("1.1.1.1".to_string())
    } else {
        Some(ping_host)
    };
    let mut ad_seen = HashSet::new();
    c.ping.adapters = c
        .ping
        .adapters
        .into_iter()
        .map(|a| a.trim().to_string())
        .filter(|a| !a.is_empty() && ad_seen.insert(a.to_ascii_lowercase()))
        .take(16)
        .collect();

    c.claude.timeout_sec = c.claude.timeout_sec.clamp(10, 3600);
    let home_dir = std::env::var("HOME").unwrap_or_default();
    let default_claude = ClaudeCredentialDir::key_of(&format!("{}/.claude", home_dir));
    let mut dir_keys = HashSet::new();
    let mut label_keys = HashSet::new();
    c.claude.extra_credential_dirs = c
        .claude
        .extra_credential_dirs
        .into_iter()
        .filter_map(|d| {
            let label = d.label.trim().to_string();
            let dir = d.dir.trim().to_string();
            if label.is_empty() || label.chars().count() > ClaudeCredentialDir::MAX_LABEL {
                return None;
            }
            let cand = ClaudeCredentialDir { label, dir };
            let full = cand.full_path();
            if !Path::new(&full).is_absolute() {
                return None;
            }
            let key = ClaudeCredentialDir::key_of(&full);
            if key == default_claude
                || !dir_keys.insert(key)
                || !label_keys.insert(cand.label.to_ascii_lowercase())
            {
                return None;
            }
            Some(cand)
        })
        .take(10)
        .collect();

    c.llama_swap.url = normalize_llama_swap_url(&c.llama_swap.url);
    c.llama_swap.refresh_seconds = c.llama_swap.refresh_seconds.clamp(10, 3600);
    c.open_code.timeout_sec = c.open_code.timeout_sec.clamp(10, 3600);
    c.open_code.always_countdown_sec = c.open_code.always_countdown_sec.clamp(0, 60);
    if c.updates.repo.trim().is_empty()
        || c.updates.repo.trim().eq_ignore_ascii_case("ersinkoc/phonebox")
    {
        c.updates.repo = default_repo();
    }
    c.lan.port = c.lan.port.clamp(1024, 65535);
    if c.lan.token.as_deref().is_none_or(|s| s.trim().is_empty()) {
        c.lan.token = Some(new_token());
    }
    if c.lan
        .webhook_token
        .as_deref()
        .is_none_or(|s| s.trim().is_empty())
    {
        c.lan.webhook_token = Some(new_token());
    }
    c.night.brightness = if c.night.brightness.is_finite() {
        c.night.brightness.clamp(0.01, 1.0)
    } else {
        0.02
    };

    let (pages, original_page_ids) = normalize_pages(c.pages);
    c.pages = pages;

    let map_page_id = |id: &str| -> String {
        if let Some(exact) = original_page_ids.get(id) {
            exact.clone()
        } else if let Some(trimmed) = original_page_ids.get(id.trim()) {
            trimmed.clone()
        } else {
            id.trim().to_string()
        }
    };

    c.display.home_page = c
        .display
        .home_page
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| map_page_id(s).trim().to_string());

    // Shortcuts IDs & normalization
    let mut used_sc = HashSet::new();
    let mut reserved_sc = HashMap::new();
    for (idx, s) in c.shortcuts.iter().enumerate() {
        if !s.id.trim().is_empty() {
            let mut id = slug(&s.id);
            if id.is_empty() {
                id = "shortcut".to_string();
            }
            let mut unique = id.clone();
            let mut n = 2;
            while !used_sc.insert(unique.clone()) {
                unique = format!("{}-{}", id, n);
                n += 1;
            }
            reserved_sc.insert(idx, unique);
        }
    }

    for (idx, s) in c.shortcuts.iter_mut().enumerate() {
        s.label = s.label.trim().to_string();
        s.icon = repair_icon(&s.icon);
        if let Some(kept) = reserved_sc.get(&idx) {
            s.id = kept.clone();
        } else {
            let mut id = slug(&s.label);
            if id.is_empty() {
                id = "shortcut".to_string();
            }
            let mut unique = id.clone();
            let mut n = 2;
            while stale_ids.is_some_and(|st| st.contains(&unique)) || !used_sc.insert(unique.clone()) {
                unique = format!("{}-{}", id, n);
                n += 1;
            }
            s.id = unique;
        }
        if s.args.as_deref().is_some_and(|v| v.trim().is_empty()) {
            s.args = None;
        }
        if s.cwd.as_deref().is_some_and(|v| v.trim().is_empty()) {
            s.cwd = None;
        }
        s.steps = s.steps.take().and_then(|st| {
            let v: Vec<String> = st
                .into_iter()
                .map(|x| x.trim().to_string())
                .filter(|x| !x.is_empty())
                .take(50)
                .collect();
            if v.is_empty() { None } else { Some(v) }
        });
        if s.state_key.as_deref().is_some_and(|v| v.trim().is_empty()) {
            s.state_key = None;
        }
        if s.off_cmd.as_deref().is_some_and(|v| v.trim().is_empty()) {
            s.off_cmd = None;
        }
        if s.off_args.as_deref().is_some_and(|v| v.trim().is_empty()) {
            s.off_args = None;
        }
        s.icon_size = s.icon_size.as_deref().and_then(|sz| {
            let l = sz.trim().to_ascii_lowercase();
            matches!(l.as_str(), "m" | "l" | "max").then_some(l)
        });
    }

    let valid_sc_ids: HashSet<String> = c.shortcuts.iter().map(|s| s.id.clone()).collect();
    for s in &mut c.shortcuts {
        s.long_press = s.long_press.as_deref().and_then(|lp| {
            let t = lp.trim();
            if t.is_empty() || t == s.id || !valid_sc_ids.contains(t) {
                None
            } else {
                Some(t.to_string())
            }
        });
        if s.cmd == "builtin:cycle" {
            let own = s.id.clone();
            let filtered: Vec<String> = s
                .cycle
                .take()
                .unwrap_or_default()
                .into_iter()
                .map(|x| x.trim().to_string())
                .filter(|x| x != &own && valid_sc_ids.contains(x))
                .take(20)
                .collect();
            s.cycle = Some(filtered);
            s.toggle = false;
            s.state_key = None;
            s.off_cmd = None;
            s.off_args = None;
        } else {
            s.cycle = None;
        }
        s.value = normalize_shortcut_value(s);
    }

    // Phones
    let mut phone_seen = HashSet::new();
    c.phones = c
        .phones
        .into_iter()
        .filter(|p| !p.id.trim().is_empty() && phone_seen.insert(p.id.clone()))
        .take(20)
        .map(|mut ph| {
            ph.name = ph.name.trim().to_string();
            ph.pages = ph.pages.take().and_then(|list| {
                let mut seen = HashSet::new();
                let mapped: Vec<String> = list
                    .into_iter()
                    .filter(|id| !id.trim().is_empty())
                    .map(|id| map_page_id(&id))
                    .filter(|id| seen.insert(id.clone()))
                    .collect();
                if mapped.is_empty() {
                    None
                } else {
                    Some(mapped)
                }
            });
            ph.home_page = ph
                .home_page
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| map_page_id(s).trim().to_string());
            ph
        })
        .collect();

    c.mqtt = MqttConfig::normalized(c.mqtt);
    c.smart_devices = SmartDevicesConfig::normalized(c.smart_devices);
    c.open_claw = OpenClawConfig::normalized(c.open_claw);
    if !MIC_SOURCES.contains(&c.phone_mic.source.as_str()) {
        c.phone_mic.source = "mic-camcorder".to_string();
    }
    if c.phone_mic.endpoint.trim().is_empty() {
        c.phone_mic.endpoint = "CABLE Input".to_string();
    } else {
        c.phone_mic.endpoint = c.phone_mic.endpoint.trim().to_string();
    }
    c.phone_mic.latency_ms = c.phone_mic.latency_ms.clamp(10, 500);
    c.phone_mic.max_buffer_ms = c
        .phone_mic
        .max_buffer_ms
        .clamp(c.phone_mic.latency_ms + 20, 900);
    c.phone_mic.gain = if c.phone_mic.gain.is_finite() {
        c.phone_mic.gain.clamp(0.0, 8.0)
    } else {
        1.0
    };
    c.phone_mic.server_path = c
        .phone_mic
        .server_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    c.discord.client_id = c
        .discord
        .client_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    c.discord.client_secret = c
        .discord
        .client_secret
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    c.steam.steam_id = c
        .steam
        .steam_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    c.steam.api_key = c
        .steam
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    c.slack.token = c
        .slack
        .token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if c.obs.url.trim().is_empty() {
        c.obs.url = default_obs_url();
    }
    c.home_assistant.url = c
        .home_assistant
        .url
        .as_deref()
        .map(|s| s.trim().trim_end_matches('/'))
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    c.home_assistant.token = c
        .home_assistant
        .token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let mut console_ids = HashSet::new();
    c.console.profiles = c
        .console
        .profiles
        .into_iter()
        .take(200)
        .map(|mut p| {
            p.label = cap_chars(p.label.trim(), 40);
            p.apps = p.apps.trim().to_string();
            let raw_id = if p.id.trim().is_empty() {
                &p.label
            } else {
                &p.id
            };
            let mut id = slug(raw_id);
            if id.is_empty() {
                id = "app".to_string();
            }
            let mut unique = id.clone();
            let mut n = 2;
            while !console_ids.insert(unique.clone()) {
                unique = format!("{}-{}", id, n);
                n += 1;
            }
            p.id = unique;
            p.keys = p
                .keys
                .into_iter()
                .filter(|k| !k.keys.trim().is_empty())
                .take(100)
                .map(|mut k| {
                    k.keys = k.keys.trim().to_string();
                    let l = k.label.trim();
                    k.label = cap_chars(if l.is_empty() { &k.keys } else { l }, 24);
                    k
                })
                .collect();
            p.dial_left = p
                .dial_left
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            p.dial_right = p
                .dial_right
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            p.dial_press = p
                .dial_press
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            p
        })
        .collect();

    c.calendars = c
        .calendars
        .into_iter()
        .take(20)
        .map(|mut cal| {
            cal.name = cal.name.trim().to_string();
            cal.url = cal.url.trim().to_string();
            cal
        })
        .collect();

    c.feeds = c
        .feeds
        .into_iter()
        .take(30)
        .map(|mut f| {
            f.name = cap_chars(f.name.trim(), 60);
            f.url = f.url.trim().to_string();
            f.category = cap_chars(f.category.trim(), 40);
            f
        })
        .collect();

    c.photos.folder = cap_chars(c.photos.folder.trim(), 1024);
    c.photos.source = if c.photos.source.trim().eq_ignore_ascii_case("immich") {
        "immich".to_string()
    } else {
        "folder".to_string()
    };
    c.photos.immich_url = cap_chars(c.photos.immich_url.trim(), 2048);
    let clean_key: String = c
        .photos
        .immich_key
        .chars()
        .filter(|ch| !ch.is_control())
        .collect();
    c.photos.immich_key = cap_chars(clean_key.trim(), 256);
    c.photos.immich_album = cap_chars(c.photos.immich_album.trim(), 64);
    c.photos.immich_album_name = cap_chars(c.photos.immich_album_name.trim(), 200);

    c.cameras.ffmpeg = cap_chars(c.cameras.ffmpeg.trim(), 1024);
    let mut cam_ids = HashSet::new();
    c.cameras.sources = c
        .cameras
        .sources
        .into_iter()
        .filter(|x| !x.url.trim().is_empty())
        .take(100)
        .map(|mut cam| {
            cam.name = cap_chars(cam.name.trim(), 60);
            cam.url = cap_chars(cam.url.trim(), 2048);
            cam.transport = if cam.transport.trim().eq_ignore_ascii_case("udp") {
                "udp".to_string()
            } else {
                "tcp".to_string()
            };
            cam.fps = if (1..=10).contains(&cam.fps) {
                cam.fps
            } else {
                5
            };
            let id = cam.id.trim().to_ascii_lowercase();
            cam.id = if CAMERA_ID_RE.is_match(&id) && cam_ids.insert(id.clone()) {
                id
            } else {
                let generated = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
                cam_ids.insert(generated.clone());
                generated
            };
            cam
        })
        .collect();

    c.charge.min = c.charge.min.clamp(5, 95);
    c.charge.max = c.charge.max.clamp(c.charge.min + 5, 100);
    c.charge.method = if c.charge.method == "shortcuts" {
        "shortcuts".to_string()
    } else {
        "ha".to_string()
    };
    c.charge.entity = c
        .charge
        .entity
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let mut rule_ids = HashSet::new();
    c.rules = c
        .rules
        .into_iter()
        .filter(|r| {
            RULE_TRIGGERS.contains(&r.when.as_str()) && RULE_ACTIONS.contains(&r.then.as_str())
        })
        .take(50)
        .map(|mut r| {
            r.name = r.name.trim().to_string();
            let base = if r.id.trim().is_empty() {
                if r.name.is_empty() { &r.when } else { &r.name }
            } else {
                &r.id
            };
            let mut id = slug(base);
            if id.is_empty() {
                id = "rule".to_string();
            }
            let mut unique = id.clone();
            let mut n = 2;
            while !rule_ids.insert(unique.clone()) {
                unique = format!("{}-{}", id, n);
                n += 1;
            }
            r.id = unique;
            if let Some(v) = r.value {
                let max_v = match r.when.as_str() {
                    "idle" => 1440.0,
                    "ping-high" => 10000.0,
                    _ => 100.0,
                };
                r.value = Some(v.clamp(0.0, max_v));
            }
            r.level = Some(match r.level.as_deref() {
                Some("ok") => "ok".to_string(),
                Some("warn") => "warn".to_string(),
                Some("error") => "error".to_string(),
                _ => "info".to_string(),
            });
            r.priority = r.priority.clamp(0, 9);
            r.for_sec = r.for_sec.clamp(0, 3600);
            r.cooldown_min = r.cooldown_min.clamp(0, 1440);
            r.countdown_sec = r.countdown_sec.map(|cd| cd.clamp(0, 30));
            r.days = normalize_rule_days(r.days.as_deref());
            r.during = r
                .during
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            r.op = r
                .op
                .take()
                .filter(|s| matches!(s.as_str(), ">" | ">=" | "<" | "<=" | "=" | "!=" | "stale"));
            if r.op.as_deref() == Some("stale") {
                let sec = r
                    .arg
                    .as_deref()
                    .and_then(|a| a.parse::<f64>().ok())
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .map(|v| v.round().clamp(1.0, 86400.0) as i64)
                    .unwrap_or(60);
                r.arg = Some(sec.to_string());
            }
            r.shortcut = r
                .shortcut
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            if let Some(ref p) = r.page {
                r.page = Some(map_page_id(p));
            }
            r
        })
        .collect();

    c
}

fn layout_id(text: &str, fallback: &str) -> String {
    let s = slug(text);
    if s.is_empty() {
        fallback.to_string()
    } else {
        s
    }
}

fn unique_layout_id(id: &str, used: &mut HashSet<String>) -> String {
    let mut unique = id.to_string();
    let mut n = 2;
    while !used.insert(unique.clone()) {
        unique = format!("{}-{}", id, n);
        n += 1;
    }
    unique
}

fn reserve_layout_ids<T, FGet, FFallback>(
    items: &[T],
    get_id: FGet,
    fallback: FFallback,
    used: &mut HashSet<String>,
) -> HashMap<usize, String>
where
    FGet: Fn(&T) -> &str,
    FFallback: Fn(&T) -> &str,
{
    let mut entries: Vec<(usize, &str, String)> = items
        .iter()
        .enumerate()
        .filter(|(_, item)| !get_id(item).trim().is_empty())
        .map(|(idx, item)| {
            let orig = get_id(item);
            let id = layout_id(orig, fallback(item));
            (idx, orig, id)
        })
        .collect();
    entries.sort_by_key(|(_, orig, id)| std::cmp::Reverse(*id == *orig));

    let mut reserved = HashMap::new();
    let mut collisions = Vec::new();
    for (idx, _, id) in entries {
        if used.insert(id.clone()) {
            reserved.insert(idx, id);
        } else {
            collisions.push((idx, id));
        }
    }
    for (idx, id) in collisions {
        reserved.insert(idx, unique_layout_id(&id, used));
    }
    reserved
}

fn normalize_pages(input: Vec<PageConfig>) -> (Vec<PageConfig>, HashMap<String, String>) {
    let mut original_ids = HashMap::new();
    let src: Vec<PageConfig> = if input.is_empty() {
        DEFAULT_PAGES
            .iter()
            .map(|t| PageConfig {
                template: Some((*t).to_string()),
                ..Default::default()
            })
            .collect()
    } else {
        input
    };

    let mut page_ids = HashSet::new();
    let reserved_pages = reserve_layout_ids(&src, |p| &p.id, |_| "page", &mut page_ids);
    let mut pages = Vec::new();

    for (idx, mut p) in src.into_iter().enumerate() {
        if let Some(ref mut ap) = p.appearance {
            ap.normalize(false);
        }
        let tpl = catalog::template(p.template.as_deref().or(p.page_type.as_deref()));
        let empty_widgets = p.widgets.as_ref().is_none_or(|w| w.is_empty());
        if empty_widgets {
            if let Some(t) = tpl {
                p.widgets = Some(
                    t.widgets
                        .iter()
                        .map(|tw| WidgetConfig {
                            widget_type: tw.widget_type.clone(),
                            x: tw.x,
                            y: tw.y,
                            w: tw.w,
                            h: tw.h,
                            options: tw.options.clone(),
                            ..Default::default()
                        })
                        .collect(),
                );
                if p.page_type.is_some() {
                    migrate_legacy(&mut p);
                }
            }
        }
        if p.title.trim().is_empty() {
            p.title = tpl
                .map(|t| t.title.clone())
                .unwrap_or_else(|| "Page".to_string());
        }
        if p.icon.trim().is_empty() {
            p.icon = tpl
                .map(|t| t.icon.clone())
                .unwrap_or_else(|| "▫️".to_string());
        }
        p.icon = repair_icon(&p.icon);
        p.title = p.title.trim().to_string();
        p.idle_sec = p.idle_sec.map(|v| v.clamp(0, 86400));
        if let Some(pb) = p.photo_bg.take() {
            if pb.enabled {
                p.photo_bg = Some(PhotoBgConfig {
                    enabled: true,
                    dim: pb.dim.clamp(0, 90),
                });
            }
        }
        let original_id = p.id.clone();
        p.id = if let Some(res) = reserved_pages.get(&idx) {
            res.clone()
        } else {
            let base_name = tpl.map(|t| t.id.as_str()).unwrap_or(&p.title);
            unique_layout_id(&layout_id(base_name, "page"), &mut page_ids)
        };
        if !original_id.trim().is_empty() {
            original_ids.entry(original_id).or_insert_with(|| p.id.clone());
        }
        if p.upright != Some(true) {
            p.upright = None;
        }
        p.template = None;
        p.page_type = None;
        p.options = None;

        let mut widget_ids = HashSet::new();
        let supported_widgets: Vec<WidgetConfig> = p
            .widgets
            .take()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|mut w| {
                if w.widget_type == "mac-dock" {
                    w.widget_type = "app-dock".to_string();
                    if w.id == "mac-dock" {
                        w.id = "app-dock".to_string();
                    }
                    if let Some(ref mut opts) = w.options {
                        opts.remove("confirmQuit");
                        opts.entry("showDock".to_string()).or_insert(Value::Bool(true));
                    }
                }
                catalog::is_widget(&w.widget_type).then_some(w)
            })
            .collect();
        let reserved_widgets = reserve_layout_ids(
            &supported_widgets,
            |w| &w.id,
            |w| &w.widget_type,
            &mut widget_ids,
        );
        let mut widgets = Vec::new();
        for (widx, mut w) in supported_widgets.into_iter().enumerate() {
            if let Some(ref mut ap) = w.appearance {
                ap.normalize(true);
            }
            if w.landscape_hidden != Some(true) {
                w.landscape_hidden = None;
            }
            let (min_w, min_h) = catalog::min_size(&w.widget_type);
            w.w = w.w.clamp(min_w.min(catalog::COLS), catalog::COLS);
            w.h = w.h.clamp(min_h.min(catalog::MAX_ROWS), catalog::MAX_ROWS);
            w.x = w.x.clamp(0, catalog::COLS - w.w);
            w.y = w.y.clamp(0, catalog::MAX_ROWS - w.h);

            if p.upright != Some(true) {
                w.upright = None;
            } else if let Some(ref mut u) = w.upright {
                u.w = u
                    .w
                    .clamp(min_w.min(catalog::UPRIGHT_COLS), catalog::UPRIGHT_COLS);
                u.h = u
                    .h
                    .clamp(min_h.min(catalog::UPRIGHT_ROWS), catalog::UPRIGHT_ROWS);
                u.x = u.x.clamp(0, catalog::UPRIGHT_COLS - u.w);
                u.y = u.y.clamp(0, catalog::UPRIGHT_ROWS - u.h);
            }
            w.id = if let Some(res) = reserved_widgets.get(&widx) {
                res.clone()
            } else {
                unique_layout_id(&layout_id(&w.widget_type, &w.widget_type), &mut widget_ids)
            };
            widgets.push(w);
        }
        if p.upright == Some(true) && widgets.iter().all(|w| w.upright.is_none()) {
            p.upright = None;
        }
        p.widgets = Some(widgets);
        pages.push(p);
    }

    if !pages.is_empty() && pages.iter().all(|p| !p.enabled) {
        pages[0].enabled = true;
    }

    (pages, original_ids)
}

fn migrate_legacy(p: &mut PageConfig) {
    let on = |key: &str, fallback: bool| -> bool {
        p.options
            .as_ref()
            .and_then(|m| m.get(key))
            .map(|v| *v != Value::Bool(false))
            .unwrap_or(fallback)
    };
    let Some(ws) = p.widgets.as_mut() else {
        return;
    };
    match p.page_type.as_deref() {
        Some("home") => {
            let weather_on = on("weather", true);
            let media_on = on("media", true);
            let tiles: Vec<String> = p
                .options
                .as_ref()
                .and_then(|m| m.get("tiles"))
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_else(|| {
                    vec![
                        "cpu".to_string(),
                        "gpu".to_string(),
                        "ram".to_string(),
                        "net".to_string(),
                    ]
                });
            if let Some(clock) = ws.iter_mut().find(|w| w.widget_type == "clock") {
                clock.set_opt("weather", Value::Bool(weather_on));
            }
            ws.retain(|w| w.widget_type != "stat");
            if !media_on {
                ws.retain(|w| w.widget_type != "media");
                if let Some(clock) = ws.iter_mut().find(|w| w.widget_type == "clock") {
                    clock.w = 12;
                }
            }
            let h = if tiles.is_empty() { 6 } else { 4 };
            for w in ws.iter_mut() {
                w.h = h;
            }
            let n = tiles.len() as i32;
            for (i, metric) in tiles.into_iter().enumerate() {
                let i = i as i32;
                let x = 12 * i / n;
                let w = 12 * (i + 1) / n - x;
                let mut tw = WidgetConfig {
                    widget_type: "stat".to_string(),
                    x,
                    y: 4,
                    w,
                    h: 2,
                    ..Default::default()
                };
                tw.set_opt("metric", Value::String(metric));
                ws.push(tw);
            }
        }
        Some("ai") => {
            let mut providers = Vec::new();
            if on("claude", true) {
                providers.push(Value::String("claude".to_string()));
            }
            if on("codex", true) {
                providers.push(Value::String("codex".to_string()));
            }
            if let Some(q) = ws.iter_mut().find(|w| w.widget_type == "quotas") {
                q.set_opt("providers", Value::Array(providers));
            }
        }
        Some("work") => {
            let sess_on = on("sessions", true);
            let gh_on = on("github", true);
            if !sess_on {
                ws.retain(|w| w.widget_type != "sessions");
                if let Some(g) = ws.iter_mut().find(|w| w.widget_type == "github") {
                    g.x = 0;
                    g.w = 12;
                }
            } else if !gh_on {
                ws.retain(|w| w.widget_type != "github");
                if let Some(s) = ws.iter_mut().find(|w| w.widget_type == "sessions") {
                    s.w = 12;
                }
            }
        }
        Some("procs") => {
            let allow_kill = on("allowKill", true);
            if let Some(pr) = ws.iter_mut().find(|w| w.widget_type == "processes") {
                pr.set_opt("allowKill", Value::Bool(allow_kill));
            }
        }
        Some("deck") => {
            if let Some(cols) = p
                .options
                .as_ref()
                .and_then(|m| m.get("columns"))
                .and_then(|v| v.as_i64())
            {
                if let Some(sc) = ws.iter_mut().find(|w| w.widget_type == "shortcuts") {
                    sc.set_opt("columns", Value::Number(cols.into()));
                }
            }
        }
        _ => {}
    }
}

pub const CONFLICT_MSG: &str = "The settings were changed in another tab or window after this one loaded them. Reload the page to see them; the changes made here were not saved.";

struct ConfigState {
    config: Arc<AgentConfig>,
    stamp: i64,
    seen: i64,
}

#[derive(Clone)]
pub struct ConfigStore {
    path: PathBuf,
    state: Arc<RwLock<ConfigState>>,
}

impl ConfigStore {
    pub fn new(path: PathBuf) -> Self {
        let store = Self {
            path,
            state: Arc::new(RwLock::new(ConfigState {
                config: Arc::new(normalize_config(AgentConfig::default(), None)),
                stamp: 0,
                seen: 0,
            })),
        };
        let _ = store.get_arc();
        store
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn data_dir(&self) -> &Path {
        self.path.parent().unwrap_or_else(|| Path::new("."))
    }

    pub fn version(&self) -> i64 {
        let _ = self.get_arc();
        self.state.read().unwrap().seen
    }

    pub fn version_text(&self) -> String {
        self.version().to_string()
    }

    pub fn version_conflict(&self, header: Option<&str>) -> bool {
        let Some(h) = header else { return false };
        let Ok(expected) = h.trim().parse::<i64>() else {
            return false;
        };
        expected != self.version()
    }

    pub fn get_arc(&self) -> Arc<AgentConfig> {
        let disk_stamp = file_mtime_dotnet_ticks(&self.path);
        {
            let st = self.state.read().unwrap();
            match disk_stamp {
                Some(stamp) if stamp == st.stamp && stamp == st.seen => {
                    return Arc::clone(&st.config);
                }
                None => {
                    return Arc::clone(&st.config);
                }
                _ => {}
            }
        }
        let mut st = self.state.write().unwrap();
        if let Some(stamp) = file_mtime_dotnet_ticks(&self.path) {
            st.seen = stamp;
            if stamp != st.stamp {
                match std::fs::read_to_string(&self.path) {
                    Ok(text) => match parse_config_jsonc(&text) {
                        Ok(cfg) => {
                            st.config = Arc::new(normalize_config(cfg, None));
                            st.stamp = stamp;
                        }
                        Err(e) => {
                            tracing::error!(
                                "could not parse config ({}): {}",
                                self.path.display(),
                                e
                            );
                        }
                    },
                    Err(e) => {
                        tracing::error!(
                            "could not read config ({}): {}",
                            self.path.display(),
                            e
                        );
                    }
                }
            }
        }
        Arc::clone(&st.config)
    }

    pub fn get(&self) -> AgentConfig {
        (*self.get_arc()).clone()
    }

    pub fn persist_generated(&self) {
        let (cfg, version) = {
            let _ = self.get_arc();
            let st = self.state.read().unwrap();
            let v = if st.stamp == 0 && !self.path.exists() {
                st.seen
            } else {
                st.stamp
            };
            (Arc::clone(&st.config), v)
        };

        if let Ok(text) = std::fs::read_to_string(&self.path) {
            if let Ok(on_disk) = parse_config_jsonc(&text) {
                let damaged_icons = on_disk
                    .pages
                    .iter()
                    .any(|p| repair_icon(&p.icon) != p.icon)
                    || on_disk
                        .shortcuts
                        .iter()
                        .any(|s| repair_icon(&s.icon) != s.icon);
                let legacy_mac_dock = on_disk.pages.iter().any(|p| {
                    p.widgets
                        .as_deref()
                        .unwrap_or(&[])
                        .iter()
                        .any(|w| w.widget_type == "mac-dock")
                });
                if !damaged_icons
                    && !legacy_mac_dock
                    && on_disk.lan.token == cfg.lan.token
                    && on_disk.lan.webhook_token == cfg.lan.webhook_token
                {
                    return;
                }
            }
        }
        if let Ok(json) = serde_json::to_string_pretty(&*cfg) {
            let _ = self.save(&json, Some(version));
        }
    }

    pub fn touch(&self) {
        let mut st = self.state.write().unwrap();
        let before = file_mtime_dotnet_ticks(&self.path).unwrap_or(st.seen);
        let now_ticks =
            crate::paths::system_time_to_dotnet_ticks(std::time::SystemTime::now()).unwrap_or(before + 10);
        let target = now_ticks.max(before + 10);
        bump_file_mtime_if_not_newer(&self.path, target - 1);
        let after = file_mtime_dotnet_ticks(&self.path).unwrap_or(target);
        st.seen = after;
        st.stamp = after;
    }

    pub fn save(&self, json: &str, expected_version: Option<i64>) -> Result<i64, SaveError> {
        let parsed: AgentConfig =
            parse_config_jsonc(json).map_err(|e| SaveError::BadRequest(format!("Invalid JSON: {}", e)))?;

        let stale_ids: HashSet<String> = self
            .get()
            .shortcuts
            .into_iter()
            .map(|s| s.id)
            .collect();
        let cfg = normalize_config(parsed, Some(&stale_ids));

        for s in &cfg.shortcuts {
            if s.cmd.trim().is_empty() {
                return Err(SaveError::BadRequest(format!(
                    "Shortcut '{}' has no command",
                    s.label
                )));
            }
            if s.cmd == "builtin:wake" {
                if let Err(e) = parse_wol_args(s.args.as_deref()) {
                    return Err(SaveError::BadRequest(format!(
                        "Shortcut '{}': {}",
                        s.label, e
                    )));
                }
            }
            if s.off_cmd.as_deref() == Some("builtin:wake") {
                if let Err(e) = parse_wol_args(s.off_args.as_deref()) {
                    return Err(SaveError::BadRequest(format!(
                        "Shortcut '{}' (off action): {}",
                        s.label, e
                    )));
                }
            }
        }
        if cfg.console.profiles.len() > 30 {
            return Err(SaveError::BadRequest(
                "The app console has more than 30 apps".to_string(),
            ));
        }
        for p in &cfg.console.profiles {
            if let Some(err) = validate_console_profile(p) {
                return Err(SaveError::BadRequest(err));
            }
        }
        if cfg.cameras.sources.len() > 8 {
            return Err(SaveError::BadRequest(
                "There are more than 8 cameras".to_string(),
            ));
        }
        for cam in &cfg.cameras.sources {
            let lower = cam.url.to_ascii_lowercase();
            if !(lower.starts_with("rtsp://") || lower.starts_with("rtsps://")) {
                let name = if cam.name.is_empty() {
                    "(no name)"
                } else {
                    &cam.name
                };
                return Err(SaveError::BadRequest(format!(
                    "Camera '{}': the address must start with rtsp:// or rtsps://",
                    name
                )));
            }
        }
        if !(-90.0..=90.0).contains(&cfg.weather.lat) || !(-180.0..=180.0).contains(&cfg.weather.lon)
        {
            return Err(SaveError::BadRequest(
                "Invalid weather location".to_string(),
            ));
        }
        if !HH_MM_RE.is_match(&cfg.night.start) || !HH_MM_RE.is_match(&cfg.night.end) {
            return Err(SaveError::BadRequest(
                "Night mode times must be in HH:MM format".to_string(),
            ));
        }

        let serialized = serde_json::to_string_pretty(&cfg)
            .map_err(|e| SaveError::BadRequest(format!("Serialization error: {}", e)))?;

        let mut st = self.state.write().unwrap();
        let before = file_mtime_dotnet_ticks(&self.path).unwrap_or(0);
        if let Some(expected) = expected_version {
            if before != expected {
                return Err(SaveError::Conflict);
            }
        }
        if self.path.exists() {
            let mut bak = self.path.as_os_str().to_os_string();
            bak.push(".bak");
            let _ = copy_private(&self.path, Path::new(&bak));
        }
        write_private_atomic(&self.path, serialized.as_bytes())
            .map_err(|e| SaveError::BadRequest(format!("Could not write config: {}", e)))?;
        bump_file_mtime_if_not_newer(&self.path, before);
        let saved_version = file_mtime_dotnet_ticks(&self.path).unwrap_or(before + 10);
        st.config = Arc::new(cfg);
        st.stamp = saved_version;
        st.seen = saved_version;
        Ok(saved_version)
    }

    pub fn preserve_secrets(&self, proposed: &mut AgentConfig) {
        let stored = self.get_arc();
        if proposed.steam.api_key.is_none() && stored.steam.api_key.is_some() {
            proposed.steam.api_key = stored.steam.api_key.clone();
        }
        MqttConfig::keep_password(proposed, &stored.mqtt);
        SlackConfig::keep_token(proposed, &stored.slack);
        OpenClawConfig::keep_secrets(proposed, &stored.open_claw);
    }

    pub fn lan_port_collides_with_local(json: &str, local_port: i32) -> bool {
        let Ok(Value::Object(root)) = parse_jsonc_value(json) else {
            return false;
        };
        let mut collides = false;
        for (k, v) in root {
            if !k.eq_ignore_ascii_case("lan") {
                continue;
            }
            collides = false;
            if let Value::Object(lan) = v {
                let mut enabled = false;
                let mut port = 8766;
                for (lk, lv) in lan {
                    if lk.eq_ignore_ascii_case("enabled") {
                        if let Some(b) = lv.as_bool() {
                            enabled = b;
                        }
                    } else if lk.eq_ignore_ascii_case("port") {
                        if let Some(p) = lv.as_i64() {
                            port = (p as i32).clamp(1024, 65535);
                        }
                    }
                }
                collides = enabled && port == local_port;
            }
        }
        collides
    }

    pub fn lan_keys_shared(json: &str) -> bool {
        let Ok(Value::Object(root)) = parse_jsonc_value(json) else {
            return false;
        };
        let mut token: Option<String> = None;
        let mut webhook: Option<String> = None;
        for (k, v) in root {
            if !k.eq_ignore_ascii_case("lan") {
                continue;
            }
            token = None;
            webhook = None;
            if let Value::Object(lan) = v {
                for (lk, lv) in lan {
                    let s = lv.as_str().map(str::to_string);
                    if lk.eq_ignore_ascii_case("token") {
                        token = s;
                    } else if lk.eq_ignore_ascii_case("webhookToken") {
                        webhook = s;
                    }
                }
            }
        }
        token.as_deref().is_some_and(|t| !t.trim().is_empty()) && token == webhook
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveError {
    Conflict,
    BadRequest(String),
}

/// Parses config JSONC into `AgentConfig`, supporting case-insensitive keys when strict camelCase fails.
pub fn parse_config_jsonc(json: &str) -> Result<AgentConfig, serde_json::Error> {
    if let Ok(cfg) = parse_jsonc::<AgentConfig>(json) {
        return Ok(cfg);
    }
    let val = parse_jsonc_value(json)?;
    let normalized = lower_first_keys_recursive(val);
    serde_json::from_value(normalized)
}

fn lower_first_keys_recursive(v: Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, val) in map {
                let nk = if k.eq_ignore_ascii_case("opencode") {
                    "opencode".to_string()
                } else if k.eq_ignore_ascii_case("openclaw") {
                    "openclaw".to_string()
                } else {
                    let mut chars = k.chars();
                    match chars.next() {
                        Some(first) => first.to_lowercase().to_string() + chars.as_str(),
                        None => k,
                    }
                };
                out.insert(nk, lower_first_keys_recursive(val));
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.into_iter().map(lower_first_keys_recursive).collect()),
        other => other,
    }
}

pub struct NoteEditResult {
    pub status: u16,
    pub error: Option<String>,
    pub version: Option<String>,
}

pub fn apply_note_edit(
    cfg_store: &ConfigStore,
    page_id: &str,
    widget_id: &str,
    text: Option<&str>,
    expected_version: Option<i64>,
) -> NoteEditResult {
    let Some(text) = text else {
        return NoteEditResult {
            status: 400,
            error: Some("text expected".to_string()),
            version: None,
        };
    };
    if text.chars().count() > 500 {
        return NoteEditResult {
            status: 400,
            error: Some("text too long".to_string()),
            version: None,
        };
    }

    let version = expected_version.unwrap_or_else(|| cfg_store.version());
    let mut copy = cfg_store.get();
    let Some(page) = copy.pages.iter_mut().find(|p| p.id == page_id) else {
        return NoteEditResult {
            status: 404,
            error: Some("widget not found".to_string()),
            version: None,
        };
    };
    let Some(widget) = page
        .widgets
        .as_mut()
        .and_then(|ws| ws.iter_mut().find(|w| w.id == widget_id))
    else {
        return NoteEditResult {
            status: 404,
            error: Some("widget not found".to_string()),
            version: None,
        };
    };
    if widget.widget_type != "note" {
        return NoteEditResult {
            status: 400,
            error: Some("option not allowed".to_string()),
            version: None,
        };
    }
    widget.set_opt("text", Value::String(text.to_string()));
    let json = match serde_json::to_string_pretty(&copy) {
        Ok(j) => j,
        Err(e) => {
            return NoteEditResult {
                status: 400,
                error: Some(e.to_string()),
                version: None,
            }
        }
    };
    match cfg_store.save(&json, Some(version)) {
        Ok(saved_ver) => NoteEditResult {
            status: 200,
            error: None,
            version: Some(saved_ver.to_string()),
        },
        Err(SaveError::Conflict) => NoteEditResult {
            status: 409,
            error: Some(CONFLICT_MSG.to_string()),
            version: None,
        },
        Err(SaveError::BadRequest(msg)) => NoteEditResult {
            status: 400,
            error: Some(msg),
            version: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn onboarded_is_true_for_existing_configs_and_false_for_fresh_installs() {
        let old = parse_config_jsonc(r#"{ "pages": [] }"#).unwrap();
        assert!(old.onboarded, "a settings file from before the setup existed counts as set up");
        let fresh = parse_config_jsonc(crate::paths::DEFAULT_MACOS_CONFIG).unwrap();
        assert!(!fresh.onboarded, "a fresh install offers the first-run setup");
        let done = parse_config_jsonc(r#"{ "onboarded": true }"#).unwrap();
        assert!(done.onboarded);
    }

    #[test]
    fn voice_avatar_normalize_keeps_valid_entries_and_selection() {
        let mut va = VoiceAvatarConfig {
            style: "fancy".into(),
            character: "v0123456789ab".into(),
            background: "b-missing".into(),
            characters: vec![
                AvatarCharacter { id: "v0123456789ab".into(), label: "  ".into(), zoom: 9.0, height: f64::NAN, brightness: 0.1 },
                AvatarCharacter { id: "v0123456789ab".into(), label: "dupe".into(), ..Default::default() },
                AvatarCharacter { id: "../../etc".into(), label: "bad".into(), ..Default::default() },
            ],
            backgrounds: vec![AvatarBackground { id: "v0123456789ab".into(), label: "wrong prefix".into() }],
        };
        va.normalize();
        assert_eq!(va.style, "anime");
        assert_eq!(va.characters.len(), 1);
        let c = &va.characters[0];
        assert_eq!((c.label.as_str(), c.zoom, c.height, c.brightness), ("Imported avatar", 1.8, 0.0, 0.4));
        assert_eq!(va.character, "v0123456789ab", "imported selection survives");
        assert!(va.backgrounds.is_empty());
        assert_eq!(va.background, "sakura", "unknown background falls back");
        let mut gone = VoiceAvatarConfig { character: "v999999999999".into(), ..Default::default() };
        gone.normalize();
        assert_eq!(gone.character, "lavender");
    }

    #[test]
    fn loads_default_macos_config() {
        let cfg = parse_config_jsonc(crate::paths::DEFAULT_MACOS_CONFIG).unwrap();
        let norm = normalize_config(cfg, None);
        assert_eq!(norm.pages.len(), 9);
        assert!(norm.lan.token.as_ref().is_some_and(|t| t.len() >= 32));
        assert!(norm.lan.webhook_token.as_ref().is_some_and(|t| t.len() >= 32));

        let empty_norm = normalize_config(AgentConfig::default(), None);
        assert_eq!(empty_norm.pages.len(), 6);
    }

    #[test]
    fn config_store_roundtrip_conflict_and_secret_preservation() {
        let dir = std::env::temp_dir().join(format!("pb_cfg_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        write_private_atomic(&path, crate::paths::DEFAULT_MACOS_CONFIG.as_bytes()).unwrap();

        let store = ConfigStore::new(path.clone());
        store.persist_generated();
        let v1 = store.version();

        let mut cfg = store.get();
        cfg.steam.api_key = Some("secret-steam".to_string());
        cfg.mqtt.password = Some("secret-mqtt".to_string());
        cfg.slack.token = Some("xoxp-secret".to_string());
        let v2 = store
            .save(&serde_json::to_string_pretty(&cfg).unwrap(), Some(v1))
            .unwrap();
        assert_ne!(v1, v2);

        // Conflict when saving with stale v1
        let res = store.save(&serde_json::to_string_pretty(&cfg).unwrap(), Some(v1));
        assert_eq!(res, Err(SaveError::Conflict));

        // Redacted copy preserves stored secrets
        let mut redacted = store.get();
        redacted.steam.api_key = None;
        redacted.mqtt.password = None;
        redacted.slack.token = None;
        store.preserve_secrets(&mut redacted);
        assert_eq!(redacted.steam.api_key.as_deref(), Some("secret-steam"));
        assert_eq!(redacted.mqtt.password.as_deref(), Some("secret-mqtt"));
        assert_eq!(redacted.slack.token.as_deref(), Some("xoxp-secret"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn note_edit_respects_widget_type_and_conflict() {
        let dir = std::env::temp_dir().join(format!("pb_note_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        let mut cfg = normalize_config(AgentConfig::default(), None);
        cfg.pages.push(PageConfig {
            id: "notes".to_string(),
            title: "Notes".to_string(),
            enabled: true,
            widgets: Some(vec![WidgetConfig {
                id: "my-note".to_string(),
                widget_type: "note".to_string(),
                w: 4,
                h: 3,
                ..Default::default()
            }]),
            ..Default::default()
        });
        write_private_atomic(&path, serde_json::to_string_pretty(&cfg).unwrap().as_bytes()).unwrap();
        let store = ConfigStore::new(path);
        let ver = store.version();

        let ok = apply_note_edit(&store, "notes", "my-note", Some("Hello Rust"), Some(ver));
        assert_eq!(ok.status, 200);
        assert!(ok.version.is_some());

        let stale = apply_note_edit(&store, "notes", "my-note", Some("Stale"), Some(ver));
        assert_eq!(stale.status, 409);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalizes_legacy_mac_dock_to_app_dock() {
        let mut w = WidgetConfig {
            id: "mac-dock".to_string(),
            widget_type: "mac-dock".to_string(),
            x: 0,
            y: 0,
            w: 12,
            h: 6,
            ..Default::default()
        };
        w.set_opt("control", Value::Bool(true));
        w.set_opt("confirmQuit", Value::Bool(true));
        w.set_opt("title", Value::String("Dock".to_string()));
        let mut cfg = AgentConfig::default();
        cfg.pages.push(PageConfig {
            id: "mac".to_string(),
            title: "Mac".to_string(),
            enabled: true,
            widgets: Some(vec![w]),
            ..Default::default()
        });
        let norm = normalize_config(cfg, None);
        let mac_page = norm.pages.iter().find(|p| p.id == "mac").unwrap();
        let migrated = &mac_page.widgets.as_ref().unwrap()[0];
        assert_eq!(migrated.widget_type, "app-dock");
        assert_eq!(migrated.id, "app-dock");
        assert_eq!(migrated.opt_bool("control"), Some(true));
        assert_eq!(migrated.opt_bool("showDock"), Some(true));
        assert!(migrated.opt("confirmQuit").is_none());
        assert_eq!(migrated.opt_str("title"), Some("Dock"));
    }

    #[test]
    fn get_arc_reuses_arc_until_config_changes() {
        let dir = std::env::temp_dir().join(format!("pb_cfg_arc_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        write_private_atomic(&path, crate::paths::DEFAULT_MACOS_CONFIG.as_bytes()).unwrap();

        let store = ConfigStore::new(path);
        let a1 = store.get_arc();
        let a2 = store.get_arc();
        assert!(Arc::ptr_eq(&a1, &a2));

        let v1 = store.version();
        let mut next = (*a1).clone();
        next.weather.city = "Cupertino".to_string();
        store
            .save(&serde_json::to_string_pretty(&next).unwrap(), Some(v1))
            .unwrap();

        let a3 = store.get_arc();
        assert!(!Arc::ptr_eq(&a1, &a3));
        assert_eq!(a3.weather.city, "Cupertino");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn openclaw_config_normalizes_redacts_and_preserves_secrets() {
        let dir = std::env::temp_dir().join(format!("pb_oc_cfg_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        write_private_atomic(&path, crate::paths::DEFAULT_MACOS_CONFIG.as_bytes()).unwrap();

        let store = ConfigStore::new(path);
        let v1 = store.version();
        let mut cfg = store.get();
        cfg.open_claw.enabled = true;
        cfg.open_claw.gateway_url = Some("  wss://claw.example:18789/  ".to_string());
        cfg.open_claw.auth_mode = "PASSWORD".to_string();
        cfg.open_claw.token = Some("tok-123".to_string());
        cfg.open_claw.password = Some("pw-456".to_string());
        cfg.open_claw.tls_fingerprint = Some("AA:BB:CC:DD:".repeat(8));
        cfg.open_claw.timeout_sec = 9999;
        cfg.open_claw.voice.mode = "STT-TTS".to_string();
        cfg.open_claw.voice.silence_timeout_ms = 50;

        let _v2 = store
            .save(&serde_json::to_string_pretty(&cfg).unwrap(), Some(v1))
            .unwrap();
        let saved = store.get();
        assert_eq!(saved.open_claw.gateway_url.as_deref(), Some("wss://claw.example:18789/"));
        assert_eq!(saved.open_claw.auth_mode, "password");
        assert_eq!(saved.open_claw.timeout_sec, 3600);
        assert_eq!(saved.open_claw.voice.mode, "stt-tts");
        assert_eq!(saved.open_claw.voice.silence_timeout_ms, 200);
        assert_eq!(
            saved.open_claw.tls_fingerprint.as_deref(),
            Some("aabbccdd".repeat(8).as_str())
        );

        let mut val = serde_json::to_value(&saved).unwrap();
        OpenClawConfig::redact_json(val.as_object_mut().unwrap());
        let oc = val.get("openclaw").unwrap();
        assert!(oc.get("token").is_none());
        assert!(oc.get("password").is_none());
        assert_eq!(oc.get("tokenSet"), Some(&Value::Bool(true)));
        assert_eq!(oc.get("passwordSet"), Some(&Value::Bool(true)));

        let mut proposed = saved.clone();
        proposed.open_claw.token = None;
        proposed.open_claw.password = None;
        store.preserve_secrets(&mut proposed);
        assert_eq!(proposed.open_claw.token.as_deref(), Some("tok-123"));
        assert_eq!(proposed.open_claw.password.as_deref(), Some("pw-456"));

        let public = saved.to_public(None, |_| (None, false), None, false, Some(true));
        assert!(public["openclaw"].get("token").is_none());
        assert!(public["openclaw"].get("password").is_none());
        assert_eq!(public["openclaw"]["enabled"], Value::Bool(true));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn smart_devices_config_normalizes_and_omits_peripheral_id_in_public_view() {
        let cfg = AgentConfig {
            smart_devices: SmartDevicesConfig {
                enabled: true,
                lights: vec![
                    SmartLightConfig {
                        id: String::new(),
                        name: "  Desk Strip  ".to_string(),
                        peripheral_id: " 11111111-2222-3333-4444-555555555555 ".to_string(),
                        ble_name: "LEDDMX-03-BDE8".to_string(),
                        family: "AUTO".to_string(),
                        auto_connect: true,
                        spi_chip: 99,
                        spi_pixels: 5000,
                        spi_order: 0,
                        music_sync: SmartLightMusicSyncConfig {
                            mode: "frequencyBlend".to_string(),
                            primary_color: "FF00AA".to_string(),
                            palette: vec!["#112233".to_string(), "invalid".to_string(), "ABCDEF".to_string()],
                            floor_brightness: 95,
                            max_brightness: 5,
                            sensitivity: 250,
                            smoothing: 99,
                            delay_ms: 999,
                            ..Default::default()
                        },
                    },
                    // Duplicate peripheral_id should be dropped
                    SmartLightConfig {
                        id: "dup".to_string(),
                        name: "Dup".to_string(),
                        peripheral_id: "11111111-2222-3333-4444-555555555555".to_string(),
                        ble_name: "LEDDMX-03-BDE8".to_string(),
                        ..Default::default()
                    },
                ],
            },
            ..Default::default()
        };
        let norm = normalize_config(cfg, None);
        assert_eq!(norm.smart_devices.lights.len(), 1);
        let light = &norm.smart_devices.lights[0];
        assert_eq!(light.id, "desk-strip");
        assert_eq!(light.name, "Desk Strip");
        assert_eq!(light.family, "auto");
        assert_eq!(light.spi_chip, 20);
        assert_eq!(light.spi_pixels, 1024);
        assert_eq!(light.spi_order, 1);
        assert_eq!(light.music_sync.mode, "frequencyBlend");
        assert_eq!(light.music_sync.primary_color, "#ff00aa");
        assert_eq!(light.music_sync.palette, vec!["#112233", "#abcdef"]);
        assert_eq!(light.music_sync.floor_brightness, 90);
        assert_eq!(light.music_sync.max_brightness, 90);
        assert_eq!(light.music_sync.sensitivity, 200);
        assert_eq!(light.music_sync.smoothing, 95);
        assert_eq!(light.music_sync.delay_ms, 500);

        let public = norm.to_public(None, |_| (None, false), None, false, Some(true));
        let raw_public = public.to_string();
        assert!(!raw_public.contains("11111111-2222-3333-4444-555555555555"));
        assert_eq!(public["smartDevices"]["enabled"], Value::Bool(true));
        assert_eq!(public["smartDevices"]["lights"][0]["id"], "desk-strip");
        assert!(public["smartDevices"]["lights"][0].get("peripheralId").is_none());
        assert_eq!(
            public["smartDevices"]["lights"][0]["musicSync"]["mode"],
            "frequencyBlend"
        );
    }
}

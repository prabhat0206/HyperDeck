use chrono::{DateTime, TimeZone, Utc};
use hyperdeck_core::config::{AgentConfig, ConfigStore, DiscordConfig, WidgetConfig, CONFLICT_MSG};
use hyperdeck_core::media_stores::sniff_image_mime;
use hyperdeck_core::paths::{now_unix_ms, write_private_atomic};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::{oneshot, Mutex as AsyncMutex, Notify, Semaphore};

const REDIRECT_URI: &str = "http://127.0.0.1";
const BASE_SCOPES: [&str; 4] = ["rpc", "rpc.voice.read", "rpc.voice.write", "rpc.notifications.read"];
const SHARE_SCOPES: [&str; 2] = ["rpc.screenshare.read", "rpc.screenshare.write"];
const CHAT_SCOPE: &str = "messages.read";
const SPEAKING_EVENTS: [&str; 2] = ["SPEAKING_START", "SPEAKING_STOP"];

const IMAGE_CACHE_LIMIT: usize = 8 * 1024 * 1024;
const CHAT_MESSAGES_MAX: usize = 30;
const CHAT_FOLLOWED_MAX: usize = 25;

static ICON_URL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"/icons/\d+/([A-Za-z0-9_]{1,64})\.").unwrap());
static MENTION_RX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<@!?(\d+)>").unwrap());
static ROLE_RX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<@&\d+>").unwrap());
static CHANNEL_RX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<#(\d+)>").unwrap());
static EMOJI_RX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<a?:(\w+):\d+>").unwrap());
static TIME_RX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<t:(\d+)(?::\w)?>").unwrap());

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscordMember {
    pub id: String,
    pub name: String,
    pub muted: bool,
    pub deafened: bool,
    pub avatar: Option<String>,
    pub speaking: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscordChannel {
    pub id: String,
    pub name: String,
    pub guild: Option<String>,
    pub guild_id: Option<String>,
    pub guild_icon: Option<String>,
    pub people: Option<Vec<DiscordMember>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscordNotification {
    pub ts: i64,
    pub title: String,
    pub body: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscordSnapshot {
    pub connected: bool,
    pub error: Option<String>,
    pub user: Option<String>,
    pub muted: bool,
    pub deafened: bool,
    pub channel_id: Option<String>,
    pub channel_name: Option<String>,
    pub channel_kind: Option<String>,
    pub members: Vec<DiscordMember>,
    pub channels: Vec<DiscordChannel>,
    pub notifications: Vec<DiscordNotification>,
    pub input_mode: Option<String>,
    pub ptt_key: bool,
}

impl DiscordSnapshot {
    pub fn empty(error: Option<String>) -> Self {
        Self {
            connected: false,
            error,
            user: None,
            muted: false,
            deafened: false,
            channel_id: None,
            channel_name: None,
            channel_kind: None,
            members: Vec::new(),
            channels: Vec::new(),
            notifications: Vec::new(),
            input_mode: None,
            ptt_key: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscordShareApp {
    pub pid: i32,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscordShareError {
    pub code: String,
    pub error: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscordChatMessage {
    pub id: String,
    pub author: String,
    pub author_id: Option<String>,
    pub avatar: Option<String>,
    pub color: Option<String>,
    pub bot: bool,
    pub text: String,
    pub ts: i64,
    pub attachments: usize,
    pub embed: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscordChatChannel {
    pub id: String,
    pub name: String,
    pub unread: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscordChatServer {
    pub id: String,
    pub name: String,
    pub icon: Option<String>,
    pub unread: bool,
}

/// Persisted Discord OAuth token in PascalCase matching upstream `.NET` `JsonSerializer` output.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub struct DiscordTokens {
    #[serde(alias = "clientId")]
    pub client_id: String,
    #[serde(alias = "access")]
    pub access: String,
    #[serde(alias = "refresh")]
    pub refresh: String,
    #[serde(alias = "expires")]
    pub expires: i64,
    #[serde(default, alias = "scope", skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

pub struct DiscordFavResult {
    pub status: u16,
    pub error: Option<String>,
    pub version: Option<String>,
}

pub struct DiscordFavorites;

impl DiscordFavorites {
    pub const GUILDS_KEY: &'static str = "favGuilds";
    pub const CHANNELS_KEY: &'static str = "favChannels";
    pub const MAX_EACH: usize = 30;
    pub const MAX_ROOMS: usize = 20;

    pub fn is_id(id: Option<&str>) -> bool {
        let Some(s) = id else { return false };
        !s.is_empty() && s.len() <= 24 && s.bytes().all(|b| b.is_ascii_digit())
    }

    pub fn read(w: &WidgetConfig, key: &str) -> Vec<String> {
        let Some(Value::Array(arr)) = w.opt(key) else {
            return Vec::new();
        };
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for item in arr {
            if let Some(s) = item.as_str() {
                if Self::is_id(Some(s)) && seen.insert(s.to_string()) {
                    out.push(s.to_string());
                    if out.len() >= Self::MAX_EACH {
                        break;
                    }
                }
            }
        }
        out
    }

    pub fn wanted_rooms(cfg: &AgentConfig, known: &[DiscordChannel]) -> Vec<DiscordChannel> {
        let mut starred = Vec::new();
        let mut rest = Vec::new();
        for w in cfg.widgets(true) {
            if w.widget_type == "discord" && w.opt_bool("channels") != Some(false) {
                let guilds = Self::read(&w, Self::GUILDS_KEY);
                let channels = Self::read(&w, Self::CHANNELS_KEY);
                let mine: Vec<DiscordChannel> = known
                    .iter()
                    .filter(|c| channels.contains(&c.id))
                    .cloned()
                    .collect();
                for c in &mine {
                    starred.push(c.clone());
                }
                for c in known {
                    if let Some(ref gid) = c.guild_id {
                        if guilds.contains(gid) && !mine.iter().any(|m| m.guild_id.as_deref() == Some(gid)) {
                            rest.push(c.clone());
                        }
                    }
                }
            }
        }
        let mut seen = HashSet::new();
        let mut result = Vec::new();
        for c in starred.into_iter().chain(rest.into_iter()) {
            if seen.insert(c.id.clone()) {
                result.push(c);
                if result.len() >= Self::MAX_ROOMS {
                    break;
                }
            }
        }
        result
    }

    pub fn apply<F>(
        cfg_store: &ConfigStore,
        page_id: &str,
        widget_id: &str,
        kind: Option<&str>,
        id: Option<&str>,
        on: bool,
        known: F,
        expected_version: Option<i64>,
    ) -> DiscordFavResult
    where
        F: Fn(&str, &str) -> bool,
    {
        let key = match kind {
            Some("guild") => Self::GUILDS_KEY,
            Some("channel") => Self::CHANNELS_KEY,
            _ => {
                return DiscordFavResult {
                    status: 400,
                    error: Some("kind must be guild or channel".to_string()),
                    version: None,
                }
            }
        };
        if !Self::is_id(id) {
            return DiscordFavResult {
                status: 400,
                error: Some("not a Discord id".to_string()),
                version: None,
            };
        }
        let id = id.unwrap();
        let kind = kind.unwrap();
        if on && !known(kind, id) {
            return DiscordFavResult {
                status: 400,
                error: Some("unknown server or channel".to_string()),
                version: None,
            };
        }

        let version = expected_version.unwrap_or_else(|| cfg_store.version());
        let mut copy = cfg_store.get();
        let Some(page) = copy.pages.iter_mut().find(|p| p.id == page_id) else {
            return DiscordFavResult {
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
            return DiscordFavResult {
                status: 404,
                error: Some("widget not found".to_string()),
                version: None,
            };
        };
        if widget.widget_type != "discord" {
            return DiscordFavResult {
                status: 400,
                error: Some("option not allowed".to_string()),
                version: None,
            };
        }
        if version != cfg_store.version() {
            return DiscordFavResult {
                status: 409,
                error: Some(CONFLICT_MSG.to_string()),
                version: None,
            };
        }

        let mut list = Self::read(widget, key);
        let already = list.iter().any(|x| x == id);
        if on == already {
            return DiscordFavResult {
                status: 200,
                error: None,
                version: Some(cfg_store.version_text()),
            };
        }
        if on && list.len() >= Self::MAX_EACH {
            return DiscordFavResult {
                status: 400,
                error: Some("too many favourites".to_string()),
                version: None,
            };
        }
        if on {
            list.push(id.to_string());
        } else {
            list.retain(|x| x != id);
        }
        widget.set_opt(
            key,
            Value::Array(list.into_iter().map(Value::String).collect()),
        );
        let json = match serde_json::to_string_pretty(&copy) {
            Ok(j) => j,
            Err(e) => {
                return DiscordFavResult {
                    status: 400,
                    error: Some(e.to_string()),
                    version: None,
                }
            }
        };
        match cfg_store.save(&json, Some(version)) {
            Ok(saved) => DiscordFavResult {
                status: 200,
                error: None,
                version: Some(saved.to_string()),
            },
            Err(hyperdeck_core::config::SaveError::Conflict) => DiscordFavResult {
                status: 409,
                error: Some(CONFLICT_MSG.to_string()),
                version: None,
            },
            Err(hyperdeck_core::config::SaveError::BadRequest(msg)) => DiscordFavResult {
                status: 400,
                error: Some(msg),
                version: None,
            },
        }
    }
}

struct ShareState {
    sharing: Option<bool>,
    share_name: Option<String>,
    share_picked: Option<String>,
    share_pid: Option<i32>,
    share_apps: Vec<DiscordShareApp>,
    share_apps_at: i64,
}

impl Default for ShareState {
    fn default() -> Self {
        Self {
            sharing: None,
            share_name: None,
            share_picked: None,
            share_pid: None,
            share_apps: Vec::new(),
            share_apps_at: 0,
        }
    }
}

#[derive(Default)]
struct ChatState {
    msgs: HashMap<String, Vec<DiscordChatMessage>>,
    read_at: HashMap<String, i64>,
    latest: HashMap<String, String>,
    seen: HashMap<String, String>,
    followed: Vec<String>,
    guild_text: HashMap<String, Vec<DiscordChannel>>,
    chat_channel: Option<String>,
}

struct ImageCache {
    entries: HashMap<String, (Vec<u8>, &'static str)>,
    total_bytes: usize,
}

impl Default for ImageCache {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            total_bytes: 0,
        }
    }
}

type PendingMap = HashMap<String, oneshot::Sender<Result<Option<Value>, String>>>;

struct IpcWriter {
    writer: AsyncMutex<Box<dyn AsyncWrite + Send + Unpin>>,
    conn_id: u64,
}

pub struct DiscordMonitor {
    config: ConfigStore,
    http: reqwest::Client,
    snap: RwLock<DiscordSnapshot>,
    notes: Mutex<Vec<DiscordNotification>>,
    notes_wanted: AtomicBool,
    speaking: Mutex<(Option<String>, HashSet<String>)>,
    closed: AtomicBool,
    voice_rev: AtomicI32,
    granted: RwLock<Vec<String>>,
    me_id: RwLock<Option<String>>,
    guild_channels: Mutex<HashMap<String, Vec<DiscordChannel>>>,
    guild_icons: Mutex<HashMap<String, Option<String>>>,
    share: Mutex<ShareState>,
    share_subscribed: AtomicBool,
    share_refused: AtomicBool,
    share_act_gate: Semaphore,
    chat: Mutex<ChatState>,
    chat_sub_gate: AsyncMutex<()>,
    act_gate: AsyncMutex<()>,
    pending: Mutex<PendingMap>,
    ipc_writer: RwLock<Option<Arc<IpcWriter>>>,
    conn_seq: AtomicI64,
    images: Mutex<ImageCache>,
    shutdown: Arc<Notify>,
}

impl DiscordMonitor {
    pub fn new(config: ConfigStore) -> Arc<Self> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .build()
            .expect("discord http client");
        Arc::new(Self {
            config,
            http,
            snap: RwLock::new(DiscordSnapshot::empty(None)),
            notes: Mutex::new(Vec::new()),
            notes_wanted: AtomicBool::new(false),
            speaking: Mutex::new((None, HashSet::new())),
            closed: AtomicBool::new(false),
            voice_rev: AtomicI32::new(0),
            granted: RwLock::new(Vec::new()),
            me_id: RwLock::new(None),
            guild_channels: Mutex::new(HashMap::new()),
            guild_icons: Mutex::new(HashMap::new()),
            share: Mutex::new(ShareState::default()),
            share_subscribed: AtomicBool::new(false),
            share_refused: AtomicBool::new(false),
            share_act_gate: Semaphore::new(1),
            chat: Mutex::new(ChatState::default()),
            chat_sub_gate: AsyncMutex::new(()),
            act_gate: AsyncMutex::new(()),
            pending: Mutex::new(HashMap::new()),
            ipc_writer: RwLock::new(None),
            conn_seq: AtomicI64::new(0),
            images: Mutex::new(ImageCache::default()),
            shutdown: Arc::new(Notify::new()),
        })
    }

    pub fn stop(&self) {
        self.shutdown.notify_waiters();
    }

    pub fn token_path(&self) -> PathBuf {
        let settings = self.config.path();
        let dir = settings.parent().unwrap_or_else(|| Path::new("."));
        let path = dir.join("discord-token.json");
        if path == settings {
            let mut os = settings.as_os_str().to_os_string();
            os.push(".discord-token.json");
            PathBuf::from(os)
        } else {
            path
        }
    }

    pub fn load_tokens(&self, client_id: &str) -> Option<DiscordTokens> {
        let text = std::fs::read_to_string(self.token_path()).ok()?;
        let t: DiscordTokens = serde_json::from_str(&text).ok()?;
        (t.client_id == client_id).then_some(t)
    }

    pub fn save_tokens(&self, t: &DiscordTokens) {
        let path = self.token_path();
        if let Ok(json) = serde_json::to_string(t) {
            if let Err(e) = write_private_atomic(&path, json.as_bytes()) {
                tracing::debug!("discord: could not save the login: {}", e);
            }
        }
    }

    pub fn extra_scopes(cfg: &DiscordConfig) -> Vec<&'static str> {
        let mut s = Vec::new();
        if cfg.screen_share {
            s.extend(SHARE_SCOPES);
        }
        if cfg.chat {
            s.push(CHAT_SCOPE);
        }
        s
    }

    pub fn has_scopes(scopes: Option<&str>, wanted: &[&str]) -> bool {
        let granted: HashSet<&str> = scopes
            .unwrap_or("")
            .split_whitespace()
            .filter(|s| !s.is_empty())
            .collect();
        wanted.iter().all(|w| granted.contains(w))
    }

    pub fn notifications_wanted(cfg: &AgentConfig) -> bool {
        cfg.widgets(true)
            .into_iter()
            .any(|w| w.widget_type == "discord" && w.opt_bool("notifications") != Some(false))
    }

    pub fn widget_control(cfg: &AgentConfig) -> bool {
        cfg.widgets(true)
            .into_iter()
            .any(|w| w.widget_type == "discord" && w.opt_bool("control") == Some(true))
    }

    pub fn bar_control(cfg: &AgentConfig) -> bool {
        cfg.widgets(true)
            .into_iter()
            .any(|w| w.widget_type == "discord-bar" && w.opt_bool("control") == Some(true))
    }

    pub fn control_allowed(cfg: &AgentConfig, action: Option<&str>) -> bool {
        let is_bar = action.is_none_or(|a| matches!(a, "mute" | "deafen" | "leave"));
        cfg.discord.allow_control
            || Self::widget_control(cfg)
            || (is_bar && Self::bar_control(cfg))
    }

    pub fn share_wanted(cfg: &AgentConfig) -> bool {
        cfg.discord.enabled && cfg.discord.screen_share && Self::widget_control(cfg)
    }

    pub fn share_state_wanted(cfg: &AgentConfig) -> bool {
        cfg.discord.enabled
            && cfg.discord.screen_share
            && (Self::widget_control(cfg) || Self::bar_control(cfg))
    }

    pub fn chat_wanted(cfg: &AgentConfig) -> bool {
        cfg.discord.enabled
            && cfg.discord.chat
            && cfg.widgets(true).into_iter().any(|w| w.widget_type == "discord")
    }

    fn notes_now(&self) -> bool {
        if !self.notes_wanted.load(Ordering::Acquire) {
            return false;
        }
        let cfg = self.config.get();
        cfg.discord.enabled && Self::notifications_wanted(&cfg)
    }

    pub fn snapshot(&self) -> DiscordSnapshot {
        let wanted = self.notes_now();
        let mut s = self.snap.read().unwrap().clone();
        let sp = self.speaking.lock().unwrap();
        if !sp.1.is_empty() && s.channel_id == sp.0 {
            for m in &mut s.members {
                if sp.1.contains(&m.id) {
                    m.speaking = true;
                }
            }
        }
        drop(sp);
        if wanted {
            s.notifications = self.notes.lock().unwrap().clone();
        } else {
            s.notifications = Vec::new();
        }
        s
    }

    pub fn knows(&self, kind: &str, id: &str) -> bool {
        let s = self.snap.read().unwrap();
        match kind {
            "guild" => s.channels.iter().any(|c| c.guild_id.as_deref() == Some(id)),
            "channel" => s.channels.iter().any(|c| c.id == id),
            _ => false,
        }
    }

    fn is_known_image(&self, kind: &str, id: &str, hash: &str) -> bool {
        let s = self.snap.read().unwrap();
        match kind {
            "guild" => s
                .channels
                .iter()
                .any(|c| c.guild_id.as_deref() == Some(id) && c.guild_icon.as_deref() == Some(hash)),
            "user" => {
                s.members
                    .iter()
                    .any(|m| m.id == id && m.avatar.as_deref() == Some(hash))
                    || s.channels.iter().any(|c| {
                        c.people.as_ref().is_some_and(|ppl| {
                            ppl.iter()
                                .any(|m| m.id == id && m.avatar.as_deref() == Some(hash))
                        })
                    })
                    || self.is_chat_author(id, hash)
            }
            _ => false,
        }
    }

    fn is_chat_author(&self, id: &str, hash: &str) -> bool {
        let chat = self.chat.lock().unwrap();
        chat.msgs.values().any(|list| {
            list.iter()
                .any(|m| m.author_id.as_deref() == Some(id) && m.avatar.as_deref() == Some(hash))
        })
    }

    pub async fn image_async(&self, kind: &str, id: &str, hash: &str) -> Option<(Vec<u8>, &'static str)> {
        if !self.config.get().discord.enabled {
            return None;
        }
        if !matches!(kind, "guild" | "user")
            || id.is_empty()
            || id.len() > 24
            || !id.bytes().all(|b| b.is_ascii_digit())
            || hash.is_empty()
            || hash.len() > 64
            || !hash.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return None;
        }
        if !self.is_known_image(kind, id, hash) {
            return None;
        }
        let key = format!("{}/{}/{}", kind, id, hash);
        if let Some(hit) = self.images.lock().unwrap().entries.get(&key).cloned() {
            return Some(hit);
        }
        let folder = if kind == "guild" { "icons" } else { "avatars" };
        let url = format!("https://cdn.discordapp.com/{}/{}/{}.png?size=64", folder, id, hash);
        let res = tokio::time::timeout(Duration::from_secs(10), self.http.get(&url).send())
            .await
            .ok()?
            .ok()?;
        if !res.status().is_success() {
            return None;
        }
        let data = res.bytes().await.ok()?;
        if data.is_empty() || data.len() > 512 * 1024 {
            return None;
        }
        let mime = sniff_image_mime(&data)?;
        let vec = data.to_vec();
        let mut cache = self.images.lock().unwrap();
        if let Some(raced) = cache.entries.get(&key).cloned() {
            return Some(raced);
        }
        if cache.total_bytes + vec.len() > IMAGE_CACHE_LIMIT {
            cache.entries.clear();
            cache.total_bytes = 0;
        }
        cache.total_bytes += vec.len();
        cache.entries.insert(key, (vec.clone(), mime));
        Some((vec, mime))
    }

    fn share_granted(&self) -> bool {
        let g = self.granted.read().unwrap();
        SHARE_SCOPES.iter().all(|s| g.iter().any(|x| x == s))
    }

    fn share_on(&self) -> bool {
        if self.share_refused.load(Ordering::Acquire) || !self.share_granted() {
            return false;
        }
        let cfg = self.config.get();
        cfg.discord.enabled && cfg.discord.screen_share
    }

    fn chat_on(&self) -> bool {
        let g = self.granted.read().unwrap();
        g.iter().any(|s| s == CHAT_SCOPE) && Self::chat_wanted(&self.config.get())
    }

    fn clear_share(&self) {
        let mut sh = self.share.lock().unwrap();
        *sh = ShareState::default();
    }

    fn clear_chat(&self) {
        let mut ch = self.chat.lock().unwrap();
        *ch = ChatState::default();
    }

    pub fn chat_unread(&self) -> bool {
        if !self.chat_on() {
            return false;
        }
        let ch = self.chat.lock().unwrap();
        ch.latest
            .keys()
            .any(|k| Self::unread_locked(&ch, k))
    }

    fn unread_locked(ch: &ChatState, channel: &str) -> bool {
        let Some(latest) = ch.latest.get(channel) else {
            return false;
        };
        let seen = ch.seen.get(channel).map(String::as_str);
        Self::newer_id(Some(latest.as_str()), seen)
    }

    pub fn newer_id(a: Option<&str>, b: Option<&str>) -> bool {
        let Some(a) = a else { return false };
        let Some(b) = b else { return true };
        match (a.parse::<u64>(), b.parse::<u64>()) {
            (Ok(x), Ok(y)) => x > y,
            _ => a > b,
        }
    }

    pub fn share_state_json(&self, apps: bool) -> Value {
        let cfg = self.config.get();
        if !Self::share_state_wanted(&cfg) {
            return json!({ "enabled": false });
        }
        let apps = apps && Self::share_wanted(&cfg);
        let s = self.snap.read().unwrap().clone();
        if !s.connected || !self.share_on() {
            return json!({
                "enabled": true,
                "ready": false,
                "refused": self.share_refused.load(Ordering::Acquire),
                "error": s.error,
            });
        }
        let now_ms = now_unix_ms();
        let mut sh = self.share.lock().unwrap();
        if apps && (sh.share_apps_at == 0 || now_ms - sh.share_apps_at > 10_000) {
            // On macOS, Discord IPC direct PID screenshare listing returns empty (Windows-only upstream)
            sh.share_apps = Vec::new();
            sh.share_apps_at = now_ms;
        }
        if sh.sharing == Some(true) && sh.share_name.is_none() {
            if let Some(pid) = sh.share_pid {
                if let Some(found) = sh.share_apps.iter().find(|a| a.pid == pid) {
                    sh.share_picked = Some(found.name.clone());
                }
            }
        }
        let name = if apps {
            sh.share_name.clone().or_else(|| sh.share_picked.clone())
        } else {
            None
        };
        let apps_list = if apps {
            Some(sh.share_apps.clone())
        } else {
            None
        };
        json!({
            "enabled": true,
            "ready": true,
            "inCall": s.channel_id.is_some(),
            "active": sh.sharing,
            "name": name,
            "apps": apps_list,
        })
    }

    pub async fn share_act_async(&self, action: &str, pid: Option<i32>) -> Option<DiscordShareError> {
        let refusal = |act: &str| -> Option<DiscordShareError> {
            let cfg = self.config.get();
            if !Self::widget_control(&cfg) && !(act == "stop" && Self::bar_control(&cfg)) {
                return Some(DiscordShareError {
                    code: "control".to_string(),
                    error: "controlling Discord is turned off in the widget's settings".to_string(),
                });
            }
            if !cfg.discord.screen_share {
                return Some(DiscordShareError {
                    code: "off".to_string(),
                    error: "screen share is turned off".to_string(),
                });
            }
            if !self.share_on() {
                return Some(DiscordShareError {
                    code: "notAllowed".to_string(),
                    error: "Discord has not allowed HyperDeck to share the screen".to_string(),
                });
            }
            None
        };
        if let Some(r) = refusal(action) {
            return Some(r);
        }
        let Ok(_permit) = self.share_act_gate.try_acquire() else {
            return Some(DiscordShareError {
                code: "busy".to_string(),
                error: "another screen share action is running".to_string(),
            });
        };
        let listed = if action == "app" {
            let sh = self.share.lock().unwrap();
            pid.is_some_and(|p| sh.share_apps.iter().any(|a| a.pid == p))
        } else {
            false
        };
        if let Some(r) = refusal(action) {
            return Some(r);
        }
        let s = self.snap.read().unwrap().clone();
        if !s.connected {
            return Some(DiscordShareError {
                code: "failed".to_string(),
                error: "Discord is not connected".to_string(),
            });
        }
        if !matches!(action, "stop" | "pick" | "app") {
            return Some(DiscordShareError {
                code: "failed".to_string(),
                error: "unknown action".to_string(),
            });
        }
        let sharing_now = self.share.lock().unwrap().sharing;
        let Some(sharing) = sharing_now else {
            return Some(DiscordShareError {
                code: "unknown".to_string(),
                error: "Discord has not said yet whether you are sharing".to_string(),
            });
        };
        if action == "stop" {
            if !sharing {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(600)).await;
            if self.share.lock().unwrap().sharing != Some(true) {
                return None;
            }
        } else {
            if s.channel_id.is_none() {
                return Some(DiscordShareError {
                    code: "noCall".to_string(),
                    error: "join a voice channel first".to_string(),
                });
            }
            if sharing {
                return Some(DiscordShareError {
                    code: "sharing".to_string(),
                    error: "you are already sharing".to_string(),
                });
            }
            if action == "app" && !listed {
                return Some(DiscordShareError {
                    code: "gone".to_string(),
                    error: "this app is not in the list".to_string(),
                });
            }
        }
        let args = if action == "app" {
            json!({ "pid": pid })
        } else {
            json!({})
        };
        if let Err(err) = self
            .request_checked("TOGGLE_SCREENSHARE", Some(args), None, Duration::from_secs(5), || {
                refusal(action).is_none() && self.share.lock().unwrap().sharing == Some(sharing)
            })
            .await
        {
            if err == "stale" {
                if let Some(r) = refusal(action) {
                    return Some(r);
                }
                return match self.share.lock().unwrap().sharing {
                    Some(false) if action == "stop" => None,
                    Some(true) => Some(DiscordShareError {
                        code: "sharing".to_string(),
                        error: "you are already sharing".to_string(),
                    }),
                    _ => Some(DiscordShareError {
                        code: "unknown".to_string(),
                        error: "Discord has not said yet whether you are sharing".to_string(),
                    }),
                };
            }
            if err.contains("did not answer") {
                let mut sh = self.share.lock().unwrap();
                sh.sharing = None;
                sh.share_name = None;
                sh.share_picked = None;
                sh.share_pid = None;
                self.share_subscribed.store(false, Ordering::Release);
            }
            return Some(DiscordShareError {
                code: "failed".to_string(),
                error: err,
            });
        }
        tracing::info!("discord: share {}", action);
        if action == "stop" {
            let mut sh = self.share.lock().unwrap();
            if sh.sharing == Some(true) {
                sh.sharing = None;
            }
        }
        if action != "app" {
            return None;
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while self.share.lock().unwrap().sharing == Some(false)
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if self.share.lock().unwrap().sharing == Some(true) {
            None
        } else {
            Some(DiscordShareError {
                code: "notDirect".to_string(),
                error: "Discord can't share this app directly: use \"Choose on PC\"".to_string(),
            })
        }
    }

    pub async fn chat_async(&self, guild: Option<&str>, picker: bool) -> Value {
        if !Self::chat_wanted(&self.config.get()) {
            return json!({ "enabled": false });
        }
        let snap = self.snap.read().unwrap().clone();
        if !self.chat_on() || !snap.connected {
            return json!({ "enabled": true, "ready": false, "error": snap.error });
        }
        let chosen = self.chat.lock().unwrap().chat_channel.clone();
        let channel_id = chosen.clone().or_else(|| snap.channel_id.clone());
        let mut channel_json = Value::Null;
        let mut messages = Vec::new();
        if let Some(ref cid) = channel_id {
            let (name, guild_name) = self.channel_name(cid, &snap);
            channel_json = json!({
                "id": cid,
                "name": name,
                "guild": guild_name,
                "voice": chosen.is_none(),
            });
            if !picker {
                self.follow_chat_channel(cid).await;
                if !self.chat_on() {
                    return json!({ "enabled": false });
                }
                messages = self.fetch_chat_messages(cid).await;
            }
        }
        if !self.chat_on() {
            return json!({ "enabled": false });
        }
        let mut ch = self.chat.lock().unwrap();
        if let (Some(cid), Some(last)) = (&channel_id, messages.last()) {
            ch.seen.insert(cid.clone(), last.id.clone());
        }
        let servers: Vec<DiscordChatServer> = ch
            .guild_text
            .iter()
            .filter(|(_, list)| !list.is_empty())
            .map(|(gid, list)| DiscordChatServer {
                id: gid.clone(),
                name: list[0].guild.clone().unwrap_or_else(|| "?".to_string()),
                icon: list[0].guild_icon.clone(),
                unread: list.iter().any(|c| Self::unread_locked(&ch, &c.id)),
            })
            .collect();
        let channels: Option<Vec<DiscordChatChannel>> = if !picker || guild.is_none() {
            None
        } else {
            let gid = guild.unwrap();
            let mut list: Vec<DiscordChatChannel> = ch
                .guild_text
                .get(gid)
                .map(|v| v.as_slice())
                .unwrap_or(&[])
                .iter()
                .map(|c| DiscordChatChannel {
                    id: c.id.clone(),
                    name: c.name.clone(),
                    unread: Self::unread_locked(&ch, &c.id),
                })
                .collect();
            list.sort_by(|a, b| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()));
            Some(list)
        };
        json!({
            "enabled": true,
            "ready": true,
            "picker": picker,
            "channel": channel_json,
            "voice": chosen.is_none(),
            "callName": snap.channel_name,
            "messages": messages,
            "servers": servers,
            "channels": channels,
        })
    }

    fn channel_name(&self, id: &str, snap: &DiscordSnapshot) -> (Option<String>, Option<String>) {
        if snap.channel_id.as_deref() == Some(id) {
            let g = snap
                .channels
                .iter()
                .find(|c| c.id == id)
                .and_then(|c| c.guild.clone());
            return (snap.channel_name.clone(), g);
        }
        let ch = self.chat.lock().unwrap();
        for list in ch.guild_text.values() {
            if let Some(c) = list.iter().find(|c| c.id == id) {
                return (Some(c.name.clone()), c.guild.clone());
            }
        }
        (None, None)
    }

    pub fn chat_choose(&self, channel: Option<&str>) -> Option<String> {
        if !self.chat_on() {
            return Some("the chat is turned off".to_string());
        }
        let mut ch = self.chat.lock().unwrap();
        if channel == Some("voice") {
            ch.chat_channel = None;
            return None;
        }
        let Some(cid) = channel else {
            return Some("unknown channel".to_string());
        };
        if !ch.guild_text.values().any(|l| l.iter().any(|c| c.id == cid)) {
            return Some("unknown channel".to_string());
        }
        ch.chat_channel = Some(cid.to_string());
        None
    }

    pub async fn chat_open_async(&self) -> Option<String> {
        if !Self::widget_control(&self.config.get()) {
            return Some("controlling Discord is turned off in the widget's settings".to_string());
        }
        if !self.chat_on() {
            return Some("the chat is turned off".to_string());
        }
        let id = self
            .chat
            .lock()
            .unwrap()
            .chat_channel
            .clone()
            .or_else(|| self.snap.read().unwrap().channel_id.clone());
        let Some(id) = id else {
            return Some("no channel".to_string());
        };
        match self
            .request_checked(
                "SELECT_TEXT_CHANNEL",
                Some(json!({ "channel_id": id })),
                None,
                Duration::from_secs(5),
                || Self::widget_control(&self.config.get()) && self.chat_on(),
            )
            .await
        {
            Ok(_) => None,
            Err(e) => Some(e),
        }
    }

    async fn follow_chat_channel(&self, channel: &str) {
        let _guard = self.chat_sub_gate.lock().await;
        if !self.chat_on() {
            return;
        }
        {
            let mut ch = self.chat.lock().unwrap();
            if let Some(pos) = ch.followed.iter().position(|c| c == channel) {
                let item = ch.followed.remove(pos);
                ch.followed.push(item);
                return;
            }
        }
        loop {
            let oldest = {
                let ch = self.chat.lock().unwrap();
                if ch.followed.len() >= CHAT_FOLLOWED_MAX {
                    ch.followed.first().cloned()
                } else {
                    None
                }
            };
            let Some(old) = oldest else { break };
            if !self.unfollow_chat_channel(&old).await {
                return;
            }
        }
        let conn_before = self.ipc_writer.read().unwrap().as_ref().map(|w| w.conn_id);
        if let Err(e) = self
            .request(
                "SUBSCRIBE",
                Some(json!({ "channel_id": channel })),
                Some("MESSAGE_CREATE"),
                Duration::from_secs(5),
            )
            .await
        {
            tracing::debug!("discord: following a channel: {}", e);
            return;
        }
        let conn_after = self.ipc_writer.read().unwrap().as_ref().map(|w| w.conn_id);
        if conn_before.is_some() && conn_before == conn_after {
            let mut ch = self.chat.lock().unwrap();
            if !ch.followed.iter().any(|c| c == channel) {
                ch.followed.push(channel.to_string());
            }
        }
    }

    async fn unfollow_chat_channel(&self, channel: &str) -> bool {
        if let Err(e) = self
            .request(
                "UNSUBSCRIBE",
                Some(json!({ "channel_id": channel })),
                Some("MESSAGE_CREATE"),
                Duration::from_secs(2),
            )
            .await
        {
            tracing::debug!("discord: unfollowing a channel: {}", e);
            return false;
        }
        let mut ch = self.chat.lock().unwrap();
        ch.followed.retain(|c| c != channel);
        ch.msgs.remove(channel);
        ch.read_at.remove(channel);
        ch.latest.remove(channel);
        true
    }

    async fn stop_chat(&self) {
        {
            let mut ch = self.chat.lock().unwrap();
            ch.msgs.clear();
            ch.read_at.clear();
            ch.latest.clear();
            ch.seen.clear();
            ch.chat_channel = None;
        }
        let _guard = self.chat_sub_gate.lock().await;
        loop {
            let oldest = self.chat.lock().unwrap().followed.first().cloned();
            let Some(old) = oldest else { break };
            if !self.unfollow_chat_channel(&old).await {
                break;
            }
        }
    }

    async fn fetch_chat_messages(&self, channel: &str) -> Vec<DiscordChatMessage> {
        let now_ms = now_unix_ms();
        {
            let ch = self.chat.lock().unwrap();
            if let (Some(cached), Some(&read_at)) = (ch.msgs.get(channel), ch.read_at.get(channel)) {
                if now_ms - read_at < 10_000 {
                    return cached.clone();
                }
            }
        }
        let before: HashSet<String> = {
            let ch = self.chat.lock().unwrap();
            ch.msgs
                .get(channel)
                .map(|v| v.iter().map(|m| m.id.clone()).collect())
                .unwrap_or_default()
        };
        let data = match self
            .request_checked(
                "GET_CHANNEL",
                Some(json!({ "channel_id": channel })),
                None,
                Duration::from_secs(5),
                || self.chat_on(),
            )
            .await
        {
            Ok(d) => d,
            Err(e) => {
                tracing::debug!("discord: reading a channel: {}", e);
                let ch = self.chat.lock().unwrap();
                return if self.chat_on() {
                    ch.msgs.get(channel).cloned().unwrap_or_default()
                } else {
                    Vec::new()
                };
            }
        };
        let names: HashMap<String, String> = {
            let ch = self.chat.lock().unwrap();
            let mut m = HashMap::new();
            for list in ch.guild_text.values() {
                for c in list {
                    m.entry(c.id.clone()).or_insert_with(|| c.name.clone());
                }
            }
            m
        };
        let mut list: Vec<DiscordChatMessage> = data
            .as_ref()
            .and_then(|d| d.get("messages"))
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter_map(|m| Self::parse_message(m, Some(&names)))
            .collect();
        list.sort_by_key(|m| m.id.parse::<u64>().unwrap_or(0));
        if list.len() > CHAT_MESSAGES_MAX {
            list.drain(0..list.len() - CHAT_MESSAGES_MAX);
        }

        let me = self.me_id.read().unwrap().clone();
        let mut ch = self.chat.lock().unwrap();
        if !self.chat_on() {
            return Vec::new();
        }
        if !ch.followed.iter().any(|c| c == channel) {
            return list;
        }
        let newest = list.last().map(|m| m.id.clone());
        if let Some(live) = ch.msgs.get(channel) {
            for m in live {
                if !before.contains(&m.id) && Self::newer_id(Some(&m.id), newest.as_deref()) {
                    list.push(m.clone());
                }
            }
            if list.len() > CHAT_MESSAGES_MAX {
                list.drain(0..list.len() - CHAT_MESSAGES_MAX);
            }
        }
        ch.msgs.insert(channel.to_string(), list.clone());
        ch.read_at.insert(channel.to_string(), now_unix_ms());
        if let Some(from_others) = list
            .iter()
            .rev()
            .find(|m| m.author_id.as_deref() != me.as_deref())
            .map(|m| m.id.clone())
        {
            ch.latest.insert(channel.to_string(), from_others);
        } else {
            ch.latest.remove(channel);
        }
        list
    }

    pub fn parse_message(
        m: &Value,
        channel_names: Option<&HashMap<String, String>>,
    ) -> Option<DiscordChatMessage> {
        let id = m.get("id")?.as_str()?.to_string();
        let author = m.get("author").and_then(|a| a.as_object());
        let mut mentions: HashMap<String, String> = HashMap::new();
        if let Some(arr) = m.get("mentions").and_then(|v| v.as_array()) {
            for u in arr {
                if let Some(uid) = u.get("id").and_then(|v| v.as_str()) {
                    let name = u
                        .get("global_name")
                        .and_then(|v| v.as_str())
                        .or_else(|| u.get("username").and_then(|v| v.as_str()))
                        .unwrap_or("user");
                    mentions
                        .entry(uid.to_string())
                        .or_insert_with(|| name.to_string());
                }
            }
        }
        let mut text = m
            .get("content")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        text = MENTION_RX
            .replace_all(&text, |caps: &regex::Captures<'_>| {
                let uid = &caps[1];
                format!("@{}", mentions.get(uid).map(String::as_str).unwrap_or("user"))
            })
            .into_owned();
        text = ROLE_RX.replace_all(&text, "@role").into_owned();
        text = CHANNEL_RX
            .replace_all(&text, |caps: &regex::Captures<'_>| {
                let cid = &caps[1];
                format!(
                    "#{}",
                    channel_names
                        .and_then(|n| n.get(cid))
                        .map(String::as_str)
                        .unwrap_or("channel")
                )
            })
            .into_owned();
        text = EMOJI_RX
            .replace_all(&text, |caps: &regex::Captures<'_>| format!(":{}:", &caps[1]))
            .into_owned();
        text = TIME_RX
            .replace_all(&text, |caps: &regex::Captures<'_>| {
                if let Ok(sec) = caps[1].parse::<i64>() {
                    if (0..=253_402_300_799).contains(&sec) {
                        if let Some(dt) = Utc.timestamp_opt(sec, 0).single() {
                            return dt.format("%Y-%m-%d %H:%M UTC").to_string();
                        }
                    }
                }
                caps[0].to_string()
            })
            .into_owned();
        if text.chars().count() > 2000 {
            text = text.chars().take(2000).collect();
        }
        let ts = m
            .get("timestamp")
            .and_then(|v| v.as_str())
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.timestamp_millis())
            .unwrap_or(0);
        let embed = m
            .get("embeds")
            .and_then(|v| v.as_array())
            .and_then(|arr| {
                arr.iter().find_map(|e| {
                    e.get("title")
                        .and_then(|v| v.as_str())
                        .or_else(|| e.get("url").and_then(|v| v.as_str()))
                        .map(str::to_string)
                })
            });
        let author_name = m
            .get("nick")
            .and_then(|v| v.as_str())
            .or_else(|| author.and_then(|a| a.get("global_name").and_then(|v| v.as_str())))
            .or_else(|| author.and_then(|a| a.get("username").and_then(|v| v.as_str())))
            .unwrap_or("?")
            .to_string();
        let author_id = author
            .and_then(|a| a.get("id").and_then(|v| v.as_str()))
            .map(str::to_string);
        let avatar = author
            .and_then(|a| a.get("avatar").and_then(|v| v.as_str()))
            .map(str::to_string);
        let color = m
            .get("author_color")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let bot = author
            .and_then(|a| a.get("bot").and_then(|v| v.as_bool()))
            .unwrap_or(false);
        let attachments = m
            .get("attachments")
            .and_then(|v| v.as_array())
            .map(|a| a.len())
            .unwrap_or(0);

        Some(DiscordChatMessage {
            id,
            author: author_name,
            author_id,
            avatar,
            color,
            bot,
            text,
            ts,
            attachments,
            embed,
        })
    }

    pub fn on_chat_message(&self, data: Option<&Value>) {
        if !self.chat_on() {
            return;
        }
        let Some(d) = data.and_then(|v| v.as_object()) else {
            return;
        };
        let Some(channel) = d.get("channel_id").and_then(|v| v.as_str()) else {
            return;
        };
        let Some(msg_val) = d.get("message") else {
            return;
        };
        let Some(msg) = Self::parse_message(msg_val, None) else {
            return;
        };
        let me = self.me_id.read().unwrap().clone();
        let mut ch = self.chat.lock().unwrap();
        if !self.chat_on() || !ch.followed.iter().any(|c| c == channel) {
            return;
        }
        let list = ch.msgs.entry(channel.to_string()).or_default();
        if !list.iter().any(|x| x.id == msg.id) {
            list.push(msg.clone());
            if list.len() > CHAT_MESSAGES_MAX {
                list.drain(0..list.len() - CHAT_MESSAGES_MAX);
            }
        }
        if msg.author_id.as_deref() != me.as_deref() {
            ch.latest.insert(channel.to_string(), msg.id);
        }
    }

    pub fn apply_speaking(&self, evt: &str, data: Option<&Value>) {
        let user = data
            .and_then(|d| d.get("user_id"))
            .and_then(|v| v.as_str());
        let channel = data
            .and_then(|d| d.get("channel_id"))
            .and_then(|v| v.as_str());
        let mut sp = self.speaking.lock().unwrap();
        let Some(user) = user else { return };
        let Some(ref cur_ch) = sp.0 else { return };
        if let Some(ch) = channel {
            if ch != cur_ch {
                return;
            }
        }
        if evt == "SPEAKING_START" {
            sp.1.insert(user.to_string());
        } else {
            sp.1.remove(user);
        }
    }

    pub fn on_share_state(&self, data: Option<&Value>) {
        if !self.share_on() {
            return;
        }
        let Some(d) = data.and_then(|v| v.as_object()) else {
            return;
        };
        let Some(active) = d.get("active").and_then(|v| v.as_bool()) else {
            return;
        };
        let mut sh = self.share.lock().unwrap();
        sh.sharing = Some(active);
        sh.share_name = if active {
            d.get("application")
                .and_then(|a| a.get("name"))
                .and_then(|v| v.as_str())
                .map(str::to_string)
        } else {
            None
        };
        let pid = if active {
            d.get("pid").and_then(|v| {
                v.as_i64()
                    .map(|n| n as i32)
                    .or_else(|| v.as_str().and_then(|s| s.parse::<i32>().ok()))
            })
        } else {
            None
        };
        if pid != sh.share_pid {
            sh.share_picked = None;
        }
        sh.share_pid = pid;
        if active && sh.share_name.is_none() {
            if let Some(p) = sh.share_pid {
                if let Some(app) = sh.share_apps.iter().find(|a| a.pid == p) {
                    sh.share_picked = Some(app.name.clone());
                }
            }
        }
    }

    pub async fn act_async(&self, action: &str, channel: Option<&str>) -> Option<String> {
        if !Self::control_allowed(&self.config.get(), Some(action)) {
            return Some(
                "controlling Discord is turned off in the widget's settings and in Settings › General › Discord"
                    .to_string(),
            );
        }
        let _guard = self.act_gate.lock().await;
        if !Self::control_allowed(&self.config.get(), Some(action)) {
            return Some(
                "controlling Discord is turned off in the widget's settings and in Settings › General › Discord"
                    .to_string(),
            );
        }
        let s = self.snap.read().unwrap().clone();
        if !s.connected {
            return Some("Discord is not connected".to_string());
        }
        let res = match action {
            "mute" => {
                match self
                    .request(
                        "SET_VOICE_SETTINGS",
                        Some(json!({ "mute": !s.muted })),
                        None,
                        Duration::from_secs(5),
                    )
                    .await
                {
                    Ok(v) => {
                        self.apply_voice(v.as_ref());
                        Ok(())
                    }
                    Err(e) => Err(e),
                }
            }
            "deafen" => {
                match self
                    .request(
                        "SET_VOICE_SETTINGS",
                        Some(json!({ "deaf": !s.deafened })),
                        None,
                        Duration::from_secs(5),
                    )
                    .await
                {
                    Ok(v) => {
                        self.apply_voice(v.as_ref());
                        Ok(())
                    }
                    Err(e) => Err(e),
                }
            }
            "inputmode" => {
                let Some(ref cur) = s.input_mode else {
                    return Some("Discord has not reported its input mode yet".to_string());
                };
                let next_mode = if cur == "PUSH_TO_TALK" {
                    "VOICE_ACTIVITY"
                } else {
                    "PUSH_TO_TALK"
                };
                match self
                    .request(
                        "SET_VOICE_SETTINGS",
                        Some(json!({ "mode": { "type": next_mode } })),
                        None,
                        Duration::from_secs(5),
                    )
                    .await
                {
                    Ok(v) => {
                        self.apply_voice(v.as_ref());
                        Ok(())
                    }
                    Err(e) => Err(e),
                }
            }
            "leave" => self
                .request(
                    "SELECT_VOICE_CHANNEL",
                    Some(json!({ "channel_id": Value::Null })),
                    None,
                    Duration::from_secs(5),
                )
                .await
                .map(|_| ()),
            "join" => {
                if let Some(cid) = channel.filter(|c| !c.is_empty()) {
                    if s.channels.iter().any(|c| c.id == cid) {
                        self.request(
                            "SELECT_VOICE_CHANNEL",
                            Some(json!({ "channel_id": cid, "force": true })),
                            None,
                            Duration::from_secs(5),
                        )
                        .await
                        .map(|_| ())
                    } else {
                        Err("unknown action".to_string())
                    }
                } else {
                    Err("unknown action".to_string())
                }
            }
            _ => Err("unknown action".to_string()),
        };
        match res {
            Ok(()) => {
                tracing::info!("discord: {} {:?}", action, channel);
                None
            }
            Err(e) => Some(e),
        }
    }

    pub fn apply_voice(&self, vs: Option<&Value>) {
        let Some(vs) = vs else { return };
        let (mode, ptt_key) = Self::input_mode_of(vs);
        let mut s = self.snap.write().unwrap();
        self.voice_rev.fetch_add(1, Ordering::AcqRel);
        if let Some(m) = vs.get("mute").and_then(|v| v.as_bool()) {
            s.muted = m;
        }
        if let Some(d) = vs.get("deaf").and_then(|v| v.as_bool()) {
            s.deafened = d;
        }
        if let Some(m) = mode {
            s.input_mode = Some(m);
            s.ptt_key = ptt_key;
        }
    }

    pub fn input_mode_of(vs: &Value) -> (Option<String>, bool) {
        let Some(mode) = vs.get("mode").and_then(|v| v.as_object()) else {
            return (None, false);
        };
        let t = mode.get("type").and_then(|v| v.as_str());
        let valid = match t {
            Some("VOICE_ACTIVITY") => Some("VOICE_ACTIVITY".to_string()),
            Some("PUSH_TO_TALK") => Some("PUSH_TO_TALK".to_string()),
            _ => None,
        };
        let ptt = mode
            .get("shortcut")
            .and_then(|v| v.as_array())
            .is_some_and(|a| !a.is_empty());
        (valid, ptt)
    }

    pub fn members_of(voice_states: Option<&Value>) -> Vec<DiscordMember> {
        let Some(arr) = voice_states.and_then(|v| v.as_array()) else {
            return Vec::new();
        };
        arr.iter()
            .map(|v| {
                let user = v.get("user");
                let vs = v.get("voice_state");
                let bool_true = |obj: Option<&Value>, k: &str| {
                    obj.and_then(|o| o.get(k)).and_then(|x| x.as_bool()) == Some(true)
                };
                DiscordMember {
                    id: user
                        .and_then(|u| u.get("id"))
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string(),
                    name: v
                        .get("nick")
                        .and_then(|x| x.as_str())
                        .or_else(|| {
                            user.and_then(|u| u.get("global_name")).and_then(|x| x.as_str())
                        })
                        .or_else(|| user.and_then(|u| u.get("username")).and_then(|x| x.as_str()))
                        .unwrap_or("?")
                        .to_string(),
                    muted: bool_true(vs, "mute") || bool_true(vs, "self_mute"),
                    deafened: bool_true(vs, "deaf") || bool_true(vs, "self_deaf"),
                    avatar: user
                        .and_then(|u| u.get("avatar"))
                        .and_then(|x| x.as_str())
                        .map(str::to_string),
                    speaking: false,
                }
            })
            .collect()
    }

    pub fn authorize_args(client_id: &str, extras: &[&str]) -> Value {
        let mut scopes: Vec<String> = BASE_SCOPES.iter().map(|s| (*s).to_string()).collect();
        for e in extras {
            scopes.push((*e).to_string());
        }
        json!({
            "client_id": client_id,
            "response_type": "code",
            "scopes": scopes,
        })
    }

    pub fn refusal_message(discord_msg: &str) -> String {
        if discord_msg.contains("Missing \"redirect_uri\"") {
            format!(
                "Discord login was refused ({}). Add {} under OAuth2 › Redirects in the Discord Developer Portal and click Save Changes.",
                discord_msg, REDIRECT_URI
            )
        } else {
            format!("Discord login was refused ({}).", discord_msg)
        }
    }

    pub fn ipc_socket_candidates(
        xdg_runtime_dir: Option<&str>,
        tmpdir: Option<&str>,
    ) -> Vec<(PathBuf, bool)> {
        let mut out = Vec::new();
        if let Some(runtime) = xdg_runtime_dir.filter(|s| !s.is_empty()) {
            let sandboxes = [
                "",
                "app/com.discordapp.Discord",
                "app/com.discordapp.DiscordCanary",
                "app/com.discordapp.DiscordPTB",
                "app/dev.vencord.Vesktop",
                "snap.discord",
                "snap.discord-canary",
                "snap.discord-ptb",
            ];
            for sb in sandboxes {
                let dir = if sb.is_empty() {
                    PathBuf::from(runtime)
                } else {
                    PathBuf::from(runtime).join(sb)
                };
                for i in 0..10 {
                    out.push((dir.join(format!("discord-ipc-{}", i)), true));
                }
            }
        } else {
            let base = tmpdir.filter(|s| !s.is_empty()).unwrap_or("/tmp");
            for i in 0..10 {
                out.push((PathBuf::from(base).join(format!("discord-ipc-{}", i)), false));
            }
        }
        out
    }

    async fn open_ipc(&self) -> Result<UnixStream, String> {
        let xdg = std::env::var("XDG_RUNTIME_DIR").ok();
        let tmp = std::env::var("TMPDIR").ok();
        let candidates = Self::ipc_socket_candidates(xdg.as_deref(), tmp.as_deref());
        let my_uid = unsafe { libc::geteuid() };
        for (path, is_private) in candidates {
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if !is_private && meta.uid() != my_uid {
                continue;
            }
            if let Ok(Ok(stream)) =
                tokio::time::timeout(Duration::from_millis(500), UnixStream::connect(&path)).await
            {
                return Ok(stream);
            }
        }
        Err("Discord is not running".to_string())
    }

    pub async fn write_frame<W: AsyncWrite + Unpin>(
        w: &mut W,
        op: u32,
        body: &Value,
    ) -> std::io::Result<()> {
        let json = serde_json::to_vec(body)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let mut frame = Vec::with_capacity(8 + json.len());
        frame.extend_from_slice(&op.to_le_bytes());
        frame.extend_from_slice(&(json.len() as u32).to_le_bytes());
        frame.extend_from_slice(&json);
        w.write_all(&frame).await?;
        w.flush().await
    }

    pub async fn read_frame<R: AsyncRead + Unpin>(
        r: &mut R,
    ) -> std::io::Result<Option<(u32, Option<Value>)>> {
        let mut head = [0u8; 8];
        match r.read_exact(&mut head).await {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e),
        }
        let op = u32::from_le_bytes(head[0..4].try_into().unwrap());
        let len = u32::from_le_bytes(head[4..8].try_into().unwrap()) as usize;
        if len > (1 << 20) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Discord sent something unexpected",
            ));
        }
        let mut body = vec![0u8; len];
        if len > 0 {
            match r.read_exact(&mut body).await {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
                Err(e) => return Err(e),
            }
        }
        if op == 2 {
            return Ok(None);
        }
        let val = if body.is_empty() {
            None
        } else {
            serde_json::from_slice(&body).ok()
        };
        Ok(Some((op, val)))
    }

    async fn request(
        &self,
        cmd: &str,
        args: Option<Value>,
        evt: Option<&str>,
        timeout: Duration,
    ) -> Result<Option<Value>, String> {
        self.request_checked(cmd, args, evt, timeout, || true).await
    }

    async fn request_checked<F>(
        &self,
        cmd: &str,
        args: Option<Value>,
        evt: Option<&str>,
        timeout: Duration,
        still_valid: F,
    ) -> Result<Option<Value>, String>
    where
        F: Fn() -> bool,
    {
        let writer = self
            .ipc_writer
            .read()
            .unwrap()
            .clone()
            .ok_or_else(|| "Discord is not connected".to_string())?;
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(nonce.clone(), tx);

        let mut msg = Map::new();
        msg.insert("cmd".to_string(), Value::String(cmd.to_string()));
        msg.insert("nonce".to_string(), Value::String(nonce.clone()));
        msg.insert("args".to_string(), args.unwrap_or_else(|| json!({})));
        if let Some(ev) = evt {
            msg.insert("evt".to_string(), Value::String(ev.to_string()));
        }
        let msg_val = Value::Object(msg);

        let send_fut = async {
            let mut w = writer.writer.lock().await;
            if !still_valid() {
                return Err("stale".to_string());
            }
            Self::write_frame(&mut *w, 1, &msg_val)
                .await
                .map_err(|e| e.to_string())?;
            drop(w);
            rx.await
                .map_err(|_| "Discord closed the connection".to_string())?
        };

        let res = tokio::time::timeout(timeout, send_fut).await;
        self.pending.lock().unwrap().remove(&nonce);
        match res {
            Ok(inner) => inner,
            Err(_) => Err("Discord did not answer".to_string()),
        }
    }

    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            self.run_loop().await;
        })
    }

    async fn run_loop(&self) {
        let mut last_error: Option<String> = None;
        let mut refused_for: Option<(Option<String>, Option<String>)> = None;
        let mut failures: i32 = 0;
        let mut declined: HashSet<String> = HashSet::new();
        let mut declined_for: (Option<String>, Option<String>) = (None, None);

        loop {
            let cfg = self.config.get().discord;
            if !cfg.enabled {
                *self.snap.write().unwrap() = DiscordSnapshot::empty(None);
                refused_for = None;
                declined.clear();
                failures = 0;
                tokio::select! {
                    _ = self.shutdown.notified() => break,
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                }
                continue;
            }
            let cred_key = (cfg.client_id.clone(), cfg.client_secret.clone());
            if refused_for.as_ref() == Some(&cred_key) {
                tokio::select! {
                    _ = self.shutdown.notified() => break,
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                }
                continue;
            }
            refused_for = None;

            if declined_for != cred_key {
                declined_for = cred_key.clone();
                declined.clear();
            }
            let extras = Self::extra_scopes(&cfg);
            declined.retain(|s| extras.contains(&s.as_str()));

            let mut logged_in = false;
            match self.run_one_connection(&cfg, &mut declined, &mut logged_in).await {
                Ok(()) => {}
                Err(ConnError::LoginRefused(msg)) => {
                    refused_for = Some(cred_key);
                    *self.snap.write().unwrap() = DiscordSnapshot::empty(Some(msg.clone()));
                    tracing::info!("discord: {}", msg);
                    continue;
                }
                Err(ConnError::Transient(msg)) => {
                    *self.snap.write().unwrap() = DiscordSnapshot::empty(Some(msg.clone()));
                    if last_error.as_deref() != Some(&msg) {
                        tracing::info!("discord: {}", msg);
                        last_error = Some(msg);
                    }
                }
                Err(ConnError::Shutdown) => break,
            }

            failures = if logged_in { 0 } else { failures + 1 };
            if !self.config.get().discord.enabled {
                *self.snap.write().unwrap() = DiscordSnapshot::empty(None);
                refused_for = None;
                failures = 0;
                continue;
            }
            let backoff_sec = (5.0 * 2.0_f64.powi((failures - 1).max(0))).min(30.0);
            tokio::select! {
                _ = self.shutdown.notified() => break,
                _ = tokio::time::sleep(Duration::from_secs_f64(backoff_sec)) => {}
            }
        }
    }

    async fn run_one_connection(
        &self,
        cfg: &DiscordConfig,
        declined: &mut HashSet<String>,
        logged_in: &mut bool,
    ) -> Result<(), ConnError> {
        let client_id = cfg
            .client_id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                ConnError::Transient(
                    "Enter the application's client ID and secret (Settings › General › Discord)"
                        .to_string(),
                )
            })?;
        let _secret = cfg
            .client_secret
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                ConnError::Transient(
                    "Enter the application's client ID and secret (Settings › General › Discord)"
                        .to_string(),
                )
            })?;

        let stream = self.open_ipc().await.map_err(ConnError::Transient)?;
        self.drive_stream(stream, cfg, client_id, declined, logged_in)
            .await
    }

    pub async fn drive_stream<S>(
        &self,
        stream: S,
        cfg: &DiscordConfig,
        client_id: &str,
        declined: &mut HashSet<String>,
        logged_in: &mut bool,
    ) -> Result<(), ConnError>
    where
        S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        let (mut reader_half, mut writer_half) = tokio::io::split(stream);
        Self::write_frame(
            &mut writer_half,
            0,
            &json!({ "v": 1, "client_id": client_id }),
        )
        .await
        .map_err(|_| ConnError::Transient("Discord is not running".to_string()))?;

        let ready = Self::read_frame(&mut reader_half)
            .await
            .map_err(|_| ConnError::Transient("Discord is not running".to_string()))?
            .and_then(|(_, b)| b)
            .ok_or_else(|| ConnError::Transient("Discord closed the connection".to_string()))?;
        if ready.get("evt").and_then(|v| v.as_str()) != Some("READY") {
            let msg = ready
                .get("data")
                .and_then(|d| d.get("message"))
                .and_then(|m| m.as_str())
                .unwrap_or("Discord refused the client ID");
            return Err(ConnError::Transient(msg.to_string()));
        }

        let conn_id = self.conn_seq.fetch_add(1, Ordering::AcqRel) as u64 + 1;
        let writer = Arc::new(IpcWriter {
            writer: AsyncMutex::new(Box::new(writer_half)),
            conn_id,
        });
        *self.ipc_writer.write().unwrap() = Some(writer.clone());
        self.closed.store(false, Ordering::Release);
        *self.granted.write().unwrap() = Vec::new();
        self.share_subscribed.store(false, Ordering::Release);
        self.share_refused.store(false, Ordering::Release);
        self.guild_channels.lock().unwrap().clear();

        let reader_done = Arc::new(Notify::new());
        let reader_handle = {
            let writer_for_pong = writer.clone();
            let done_notify = reader_done.clone();
            let pending = &self.pending as *const Mutex<PendingMap>;
            let _ = pending; // we spawn using Arc-safe helper via weak/shared pattern
            let _ = writer_for_pong;
            let _ = done_notify;
            0
        };
        let _ = reader_handle;

        // Run read loop concurrently with session polling inside select / join
        let poll_fut = self.session_loop(cfg, client_id, declined, logged_in);
        let read_fut = self.read_loop(reader_half, writer);

        tokio::pin!(poll_fut);
        tokio::pin!(read_fut);

        let result = tokio::select! {
            _ = self.shutdown.notified() => Err(ConnError::Shutdown),
            r = &mut poll_fut => r,
            _ = &mut read_fut => Ok(()),
        };

        // Cleanup connection state
        *self.ipc_writer.write().unwrap() = None;
        self.notes_wanted.store(false, Ordering::Release);
        self.closed.store(true, Ordering::Release);
        {
            let mut sp = self.speaking.lock().unwrap();
            *sp = (None, HashSet::new());
        }
        *self.granted.write().unwrap() = Vec::new();
        self.clear_share();
        self.clear_chat();
        self.notes.lock().unwrap().clear();
        {
            let mut s = self.snap.write().unwrap();
            if s.connected {
                let enabled = self.config.get().discord.enabled;
                *s = DiscordSnapshot::empty(enabled.then(|| "Discord is not running".to_string()));
            }
        }
        let mut pend = self.pending.lock().unwrap();
        for (_, tx) in pend.drain() {
            let _ = tx.send(Ok(None));
        }

        result
    }

    async fn read_loop<R: AsyncRead + Unpin>(&self, mut r: R, writer: Arc<IpcWriter>) {
        while let Ok(Some((op, msg))) = Self::read_frame(&mut r).await {
            if op == 3 {
                let mut w = writer.writer.lock().await;
                let payload = msg.unwrap_or_else(|| json!({}));
                let _ = Self::write_frame(&mut *w, 4, &payload).await;
                continue;
            }
            if op == 4 {
                continue;
            }
            let Some(obj) = msg.and_then(|v| v.as_object().cloned()) else {
                continue;
            };
            let evt = obj.get("evt").and_then(|v| v.as_str());
            let cmd = obj.get("cmd").and_then(|v| v.as_str());
            if cmd == Some("DISPATCH") && matches!(evt, Some("SPEAKING_START" | "SPEAKING_STOP")) {
                self.apply_speaking(evt.unwrap(), obj.get("data"));
                continue;
            }
            if cmd == Some("DISPATCH") && evt == Some("SCREENSHARE_STATE_UPDATE") {
                self.on_share_state(obj.get("data"));
                continue;
            }
            if cmd == Some("DISPATCH") && evt == Some("MESSAGE_CREATE") {
                self.on_chat_message(obj.get("data"));
                continue;
            }
            if evt == Some("NOTIFICATION_CREATE") {
                if self.notes_now() {
                    if let Some(d) = obj.get("data").and_then(|v| v.as_object()) {
                        let title = d
                            .get("title")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let body = d
                            .get("body")
                            .and_then(|v| v.as_str())
                            .or_else(|| {
                                d.get("message")
                                    .and_then(|m| m.get("content"))
                                    .and_then(|v| v.as_str())
                            })
                            .unwrap_or("")
                            .to_string();
                        let mut notes = self.notes.lock().unwrap();
                        notes.insert(
                            0,
                            DiscordNotification {
                                ts: now_unix_ms(),
                                title,
                                body,
                            },
                        );
                        if notes.len() > 20 {
                            notes.truncate(20);
                        }
                    }
                }
                continue;
            }
            if let Some(nonce) = obj.get("nonce").and_then(|v| v.as_str()) {
                if let Some(tx) = self.pending.lock().unwrap().remove(nonce) {
                    if evt == Some("ERROR") {
                        let msg = obj
                            .get("data")
                            .and_then(|d| d.get("message"))
                            .and_then(|m| m.as_str())
                            .unwrap_or("Discord refused the request")
                            .to_string();
                        let _ = tx.send(Err(msg));
                    } else {
                        let _ = tx.send(Ok(obj.get("data").cloned()));
                    }
                }
            }
        }
    }

    async fn session_loop(
        &self,
        cfg: &DiscordConfig,
        client_id: &str,
        declined: &mut HashSet<String>,
        logged_in: &mut bool,
    ) -> Result<(), ConnError> {
        *self.snap.write().unwrap() =
            DiscordSnapshot::empty(Some("Waiting for you to approve HyperDeck in Discord…".to_string()));
        let user = self.authenticate(cfg, client_id, declined).await?;
        *logged_in = true;
        tracing::info!("discord: connected");

        let mut subscribed = false;
        let mut channels_at = tokio::time::Instant::now() - Duration::from_secs(120);
        let mut channels_every = Duration::from_secs(60);
        let mut rooms: HashMap<String, Vec<DiscordMember>> = HashMap::new();
        let mut rooms_at: i64 = 0;
        let mut speaking_for: Option<String> = None;
        let mut speaking_retry_at: i64 = 0;

        loop {
            let now_cfg = self.config.get();
            if !now_cfg.discord.enabled {
                break;
            }
            let needed = Self::extra_scopes(&now_cfg.discord);
            let granted_now = self.granted.read().unwrap().clone();
            if needed
                .iter()
                .any(|s| !declined.contains(*s) && !granted_now.iter().any(|g| g == s))
            {
                break;
            }

            let want_notes = Self::notifications_wanted(&now_cfg);
            if want_notes != subscribed {
                let cmd = if want_notes { "SUBSCRIBE" } else { "UNSUBSCRIBE" };
                self.request(cmd, Some(json!({})), Some("NOTIFICATION_CREATE"), Duration::from_secs(5))
                    .await
                    .map_err(ConnError::Transient)?;
                subscribed = want_notes;
                if !want_notes {
                    self.notes.lock().unwrap().clear();
                }
                self.notes_wanted.store(want_notes, Ordering::Release);
            }

            self.follow_share().await;
            if !self.chat_on() {
                self.stop_chat().await;
            }

            if channels_at.elapsed() > channels_every {
                let ok = self.refresh_voice_channels().await;
                channels_every = if ok {
                    Duration::from_secs(60)
                } else {
                    Duration::from_secs(10)
                };
                channels_at = tokio::time::Instant::now();
            }

            let known: Vec<DiscordChannel> = self
                .guild_channels
                .lock()
                .unwrap()
                .values()
                .flatten()
                .cloned()
                .collect();
            let wanted_rooms = DiscordFavorites::wanted_rooms(&now_cfg, &known);
            let now_ms = now_unix_ms();
            if !wanted_rooms.is_empty() && (rooms_at == 0 || now_ms - rooms_at > 10_000) {
                rooms_at = now_ms;
                rooms = self.read_rooms(&wanted_rooms).await;
            }

            let show: HashSet<String> = wanted_rooms.iter().map(|c| c.id.clone()).collect();
            let channels: Vec<DiscordChannel> = known
                .into_iter()
                .map(|mut c| {
                    if show.contains(&c.id) {
                        if let Some(p) = rooms.get(&c.id) {
                            c.people = Some(p.clone());
                        }
                    }
                    c
                })
                .collect();

            let rev = self.voice_rev.load(Ordering::Acquire);
            let vs = self
                .request("GET_VOICE_SETTINGS", None, None, Duration::from_secs(5))
                .await
                .map_err(ConnError::Transient)?;
            let sel = self
                .request("GET_SELECTED_VOICE_CHANNEL", None, None, Duration::from_secs(5))
                .await
                .map_err(ConnError::Transient)?;
            let sel_id = sel
                .as_ref()
                .and_then(|s| s.get("id"))
                .and_then(|v| v.as_str())
                .map(str::to_string);

            if sel_id != speaking_for || (speaking_retry_at != 0 && now_ms >= speaking_retry_at) {
                let ok = self
                    .follow_speaking(speaking_for.as_deref(), sel_id.as_deref())
                    .await;
                speaking_retry_at = if ok { 0 } else { now_ms + 30_000 };
                speaking_for = sel_id.clone();
            }

            let members = Self::members_of(sel.as_ref().and_then(|s| s.get("voice_states")));
            let kind = match sel
                .as_ref()
                .and_then(|s| s.get("type"))
                .and_then(|v| v.as_i64())
            {
                Some(1) => Some("call".to_string()),
                Some(3) => Some("group call".to_string()),
                Some(2) => Some("voice".to_string()),
                Some(13) => Some("stage".to_string()),
                _ => sel.as_ref().map(|_| "voice".to_string()),
            };
            let chan_name = sel.as_ref().map(|s| {
                s.get("name")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        if kind.as_deref() == Some("call") {
                            "Direct call".to_string()
                        } else {
                            "Call".to_string()
                        }
                    })
            });
            let (input_mode, ptt_key) = vs
                .as_ref()
                .map(Self::input_mode_of)
                .unwrap_or((None, false));
            let muted = vs
                .as_ref()
                .and_then(|v| v.get("mute"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let deafened = vs
                .as_ref()
                .and_then(|v| v.get("deaf"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            self.publish_poll(
                rev,
                muted,
                deafened,
                DiscordSnapshot {
                    connected: true,
                    error: None,
                    user: Some(user.clone()),
                    muted: false,
                    deafened: false,
                    channel_id: sel_id,
                    channel_name: chan_name,
                    channel_kind: kind,
                    members,
                    channels,
                    notifications: Vec::new(),
                    input_mode,
                    ptt_key,
                },
            );

            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        Ok(())
    }

    pub fn publish_poll(&self, rev: i32, muted: bool, deafened: bool, mut snapshot: DiscordSnapshot) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        let mut s = self.snap.write().unwrap();
        let stale = rev != self.voice_rev.load(Ordering::Acquire);
        if stale {
            snapshot.muted = s.muted;
            snapshot.deafened = s.deafened;
            snapshot.input_mode = s.input_mode.clone();
            snapshot.ptt_key = s.ptt_key;
        } else {
            snapshot.muted = muted;
            snapshot.deafened = deafened;
        }
        *s = snapshot;
    }

    async fn follow_speaking(&self, from: Option<&str>, to: Option<&str>) -> bool {
        {
            let mut sp = self.speaking.lock().unwrap();
            *sp = (None, HashSet::new());
        }
        if let Some(f) = from {
            for e in SPEAKING_EVENTS {
                if self
                    .request(
                        "UNSUBSCRIBE",
                        Some(json!({ "channel_id": f })),
                        Some(e),
                        Duration::from_secs(5),
                    )
                    .await
                    .is_err()
                {
                    return false;
                }
            }
        }
        if let Some(t) = to {
            for e in SPEAKING_EVENTS {
                if self
                    .request(
                        "SUBSCRIBE",
                        Some(json!({ "channel_id": t })),
                        Some(e),
                        Duration::from_secs(5),
                    )
                    .await
                    .is_err()
                {
                    return false;
                }
            }
        }
        let mut sp = self.speaking.lock().unwrap();
        sp.0 = to.map(str::to_string);
        sp.1.clear();
        true
    }

    async fn follow_share(&self) {
        let on = self.share_on();
        if on == self.share_subscribed.load(Ordering::Acquire) {
            return;
        }
        self.share_subscribed.store(on, Ordering::Release);
        if !on {
            self.clear_share();
        }
        let cmd = if on { "SUBSCRIBE" } else { "UNSUBSCRIBE" };
        match self
            .request(
                cmd,
                Some(json!({})),
                Some("SCREENSHARE_STATE_UPDATE"),
                Duration::from_secs(5),
            )
            .await
        {
            Ok(_) => {}
            Err(e) if e.contains("did not answer") && on => {
                self.share_subscribed.store(false, Ordering::Release);
            }
            Err(e) => {
                if on {
                    tracing::info!(
                        "discord: the screen share state can't be followed ({}); screen share stays off until Discord reconnects",
                        e
                    );
                    self.share_refused.store(true, Ordering::Release);
                    self.share_subscribed.store(false, Ordering::Release);
                    self.clear_share();
                }
            }
        }
    }

    async fn refresh_voice_channels(&self) -> bool {
        let mut complete = true;
        let Ok(guilds_res) = self
            .request("GET_GUILDS", None, None, Duration::from_secs(5))
            .await
        else {
            return false;
        };
        let guilds = guilds_res
            .as_ref()
            .and_then(|v| v.get("guilds"))
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let mut seen = HashSet::new();
        for g in guilds.into_iter().take(60) {
            let Some(gid) = g.get("id").and_then(|v| v.as_str()).map(str::to_string) else {
                continue;
            };
            let gname = g.get("name").and_then(|v| v.as_str()).map(str::to_string);
            seen.insert(gid.clone());

            let icon = {
                let existing = self.guild_icons.lock().unwrap().get(&gid).cloned();
                match existing {
                    Some(cached) => cached,
                    None => {
                        let url_res = self
                            .request(
                                "GET_GUILD",
                                Some(json!({ "guild_id": gid })),
                                None,
                                Duration::from_secs(5),
                            )
                            .await;
                        match url_res {
                            Ok(val) => {
                                let icon_hash = val
                                    .as_ref()
                                    .and_then(|v| v.get("icon_url"))
                                    .and_then(|v| v.as_str())
                                    .and_then(|u| ICON_URL_RE.captures(u))
                                    .map(|c| c[1].to_string());
                                self.guild_icons
                                    .lock()
                                    .unwrap()
                                    .insert(gid.clone(), icon_hash.clone());
                                icon_hash
                            }
                            Err(_) => {
                                complete = false;
                                continue;
                            }
                        }
                    }
                }
            };

            let Ok(chans_res) = self
                .request(
                    "GET_CHANNELS",
                    Some(json!({ "guild_id": gid })),
                    None,
                    Duration::from_secs(5),
                )
                .await
            else {
                complete = false;
                continue;
            };
            let chans = chans_res
                .as_ref()
                .and_then(|v| v.get("channels"))
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let mut voice = Vec::new();
            let mut text = Vec::new();
            for c in chans {
                let ctype = c.get("type").and_then(|v| v.as_i64());
                let Some(cid) = c.get("id").and_then(|v| v.as_str()).map(str::to_string) else {
                    continue;
                };
                let cname = c
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| cid.clone());
                let item = DiscordChannel {
                    id: cid,
                    name: cname,
                    guild: gname.clone(),
                    guild_id: Some(gid.clone()),
                    guild_icon: icon.clone(),
                    people: None,
                };
                if matches!(ctype, Some(2) | Some(13)) {
                    voice.push(item);
                } else if matches!(ctype, Some(0) | Some(5)) {
                    text.push(item);
                }
            }
            self.guild_channels.lock().unwrap().insert(gid.clone(), voice);
            self.chat.lock().unwrap().guild_text.insert(gid, text);
        }
        if seen.is_empty() {
            complete = false;
        }
        complete
    }

    async fn read_rooms(&self, wanted: &[DiscordChannel]) -> HashMap<String, Vec<DiscordMember>> {
        let mut rooms = HashMap::new();
        for c in wanted {
            match self
                .request(
                    "GET_CHANNEL",
                    Some(json!({ "channel_id": c.id })),
                    None,
                    Duration::from_secs(2),
                )
                .await
            {
                Ok(data) => {
                    let people =
                        Self::members_of(data.as_ref().and_then(|d| d.get("voice_states")));
                    if !people.is_empty() {
                        rooms.insert(c.id.clone(), people);
                    }
                }
                Err(e) if e.contains("did not answer") => break,
                Err(_) => {}
            }
        }
        rooms
    }

    async fn authenticate(
        &self,
        cfg: &DiscordConfig,
        client_id: &str,
        declined: &mut HashSet<String>,
    ) -> Result<String, ConnError> {
        let extras = Self::extra_scopes(cfg);
        let wanted: Vec<&'static str> = extras
            .into_iter()
            .filter(|s| !declined.contains(*s))
            .collect();
        let mut tokens = self.load_tokens(client_id);
        let mut user: Option<String> = None;

        if !Self::has_scopes(
            tokens.as_ref().and_then(|t| t.scope.as_deref()),
            &wanted,
        ) {
            match self.login(cfg, client_id, &wanted).await {
                Ok(u) => user = Some(u),
                Err(ConnError::LoginRefused(msg)) if tokens.is_some() => {
                    for w in &wanted {
                        if !Self::has_scopes(
                            tokens.as_ref().and_then(|t| t.scope.as_deref()),
                            &[*w],
                        ) {
                            declined.insert((*w).to_string());
                        }
                    }
                    tracing::info!("discord: {} Going on without declined scopes.", msg);
                }
                Err(e) => return Err(e),
            }
        }

        if user.is_none() {
            if let Some(ref tok) = tokens {
                let now_sec = chrono::Utc::now().timestamp();
                let mut cur_tok = tok.clone();
                if cur_tok.expires < now_sec + 300 {
                    if let Some(refreshed) = self
                        .exchange_token(
                            cfg,
                            &[
                                ("grant_type", "refresh_token"),
                                ("refresh_token", &cur_tok.refresh),
                            ],
                            cur_tok.scope.as_deref(),
                        )
                        .await?
                    {
                        self.save_tokens(&refreshed);
                        cur_tok = refreshed;
                    } else {
                        tokens = None;
                    }
                }
                if tokens.is_some() {
                    if let Ok(u) = self.auth_with_tokens(&cur_tok, false).await {
                        user = Some(u);
                    }
                }
            }
        }

        let user = match user {
            Some(u) => u,
            None => {
                let retry_wanted: Vec<&'static str> = Self::extra_scopes(cfg)
                    .into_iter()
                    .filter(|s| !declined.contains(*s))
                    .collect();
                self.login(cfg, client_id, &retry_wanted).await?
            }
        };

        let granted_now = self.granted.read().unwrap().clone();
        for w in wanted {
            if !granted_now.iter().any(|g| g == w) {
                declined.insert(w.to_string());
            }
        }
        Ok(user)
    }

    async fn login(
        &self,
        cfg: &DiscordConfig,
        client_id: &str,
        extras: &[&str],
    ) -> Result<String, ConnError> {
        const RETRY_NOTE: &str = " HyperDeck will not ask again until you change the Discord settings (or turn Discord off and save, wait a few seconds, then turn it on and save again).";
        let granted = self
            .request(
                "AUTHORIZE",
                Some(Self::authorize_args(client_id, extras)),
                None,
                Duration::from_secs(120),
            )
            .await
            .map_err(|e| {
                if e.contains("did not answer") {
                    ConnError::LoginRefused(format!(
                        "HyperDeck was not approved in Discord in time.{}",
                        RETRY_NOTE
                    ))
                } else {
                    ConnError::LoginRefused(format!("{}{}", Self::refusal_message(&e), RETRY_NOTE))
                }
            })?;
        let code = granted
            .as_ref()
            .and_then(|v| v.get("code"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| ConnError::Transient("Discord closed the connection".to_string()))?;

        let tok = self
            .exchange_token(
                cfg,
                &[
                    ("grant_type", "authorization_code"),
                    ("code", code),
                    ("redirect_uri", REDIRECT_URI),
                ],
                None,
            )
            .await
            .map_err(|e| match e {
                ConnError::Transient(m) => ConnError::LoginRefused(format!(
                    "HyperDeck could not finish the Discord login ({}).{}",
                    m, RETRY_NOTE
                )),
                other => other,
            })?
            .ok_or_else(|| {
                ConnError::LoginRefused(format!(
                    "Discord refused the client secret or the redirect (add {} under OAuth2 › Redirects).{}",
                    REDIRECT_URI, RETRY_NOTE
                ))
            })?;

        self.auth_with_tokens(&tok, true)
            .await
            .map_err(|e| ConnError::LoginRefused(format!("Discord refused the new login ({}).{}", e, RETRY_NOTE)))
    }

    async fn exchange_token(
        &self,
        cfg: &DiscordConfig,
        fields: &[(&str, &str)],
        fallback_scope: Option<&str>,
    ) -> Result<Option<DiscordTokens>, ConnError> {
        let client_id = cfg.client_id.as_deref().unwrap_or("");
        let client_secret = cfg.client_secret.as_deref().unwrap_or("");
        let body = {
            let mut ser = url::form_urlencoded::Serializer::new(String::new());
            for (k, v) in fields {
                ser.append_pair(k, v);
            }
            ser.append_pair("client_id", client_id);
            ser.append_pair("client_secret", client_secret);
            ser.finish()
        };

        let res = self
            .http
            .post("https://discord.com/api/oauth2/token")
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .map_err(|e| ConnError::Transient(e.to_string()))?;

        let status = res.status().as_u16();
        if status == 400 || status == 401 {
            return Ok(None);
        }
        if !res.status().is_success() {
            return Err(ConnError::Transient(format!(
                "Discord's token service answered HTTP {}",
                status
            )));
        }
        let j: Value = res
            .json()
            .await
            .map_err(|e| ConnError::Transient(e.to_string()))?;
        let access = j
            .get("access_token")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if access.is_empty() {
            return Ok(None);
        }
        let refresh = j
            .get("refresh_token")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let expires_in = j.get("expires_in").and_then(|v| v.as_i64()).unwrap_or(3600);
        let scope = j
            .get("scope")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .or_else(|| fallback_scope.map(str::to_string));
        Ok(Some(DiscordTokens {
            client_id: client_id.to_string(),
            access,
            refresh,
            expires: chrono::Utc::now().timestamp() + expires_in,
            scope,
        }))
    }

    async fn auth_with_tokens(&self, tokens: &DiscordTokens, is_new: bool) -> Result<String, String> {
        let r = self
            .request(
                "AUTHENTICATE",
                Some(json!({ "access_token": tokens.access })),
                None,
                Duration::from_secs(5),
            )
            .await?;
        let me_id = r
            .as_ref()
            .and_then(|v| v.get("user"))
            .and_then(|u| u.get("id"))
            .and_then(|x| x.as_str())
            .map(str::to_string);
        *self.me_id.write().unwrap() = me_id;

        let granted_scopes: Vec<String> = r
            .as_ref()
            .and_then(|v| v.get("scopes"))
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_else(|| {
                tokens
                    .scope
                    .as_deref()
                    .unwrap_or("")
                    .split_whitespace()
                    .map(str::to_string)
                    .collect()
            });
        *self.granted.write().unwrap() = granted_scopes.clone();

        let has_scopes_array = r
            .as_ref()
            .and_then(|v| v.get("scopes"))
            .is_some_and(|v| v.is_array());
        let withdrawn = has_scopes_array
            && tokens
                .scope
                .as_deref()
                .unwrap_or("")
                .split_whitespace()
                .any(|s| !granted_scopes.iter().any(|g| g == s));
        if withdrawn {
            let mut copy = tokens.clone();
            copy.scope = Some(granted_scopes.join(" "));
            self.save_tokens(&copy);
        } else if is_new && r.is_some() {
            self.save_tokens(tokens);
        }

        let name = r
            .as_ref()
            .and_then(|v| v.get("user"))
            .and_then(|u| {
                u.get("global_name")
                    .and_then(|x| x.as_str())
                    .or_else(|| u.get("username").and_then(|x| x.as_str()))
            })
            .unwrap_or("Discord")
            .to_string();
        Ok(name)
    }
}

pub enum ConnError {
    LoginRefused(String),
    Transient(String),
    Shutdown,
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyperdeck_core::config::{PageConfig, WidgetConfig};
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn discord_token_pascal_case_compat() {
        let dir = std::env::temp_dir().join(format!("pb_dc_tok_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.json");
        std::fs::write(&cfg_path, "{}").unwrap();
        let tok_path = dir.join("discord-token.json");
        let raw = r#"{"ClientId":"1577304610048188557","Access":"acc123","Refresh":"ref456","Expires":1800000000,"Scope":"rpc rpc.voice.read"}"#;
        std::fs::write(&tok_path, raw).unwrap();

        let store = ConfigStore::new(cfg_path);
        let mon = DiscordMonitor::new(store);
        let loaded = mon.load_tokens("1577304610048188557").unwrap();
        assert_eq!(loaded.access, "acc123");
        assert_eq!(loaded.refresh, "ref456");
        assert_eq!(loaded.expires, 1800000000);
        assert_eq!(loaded.scope.as_deref(), Some("rpc rpc.voice.read"));

        let saved = DiscordTokens {
            client_id: "1577304610048188557".to_string(),
            access: "new_acc".to_string(),
            refresh: "new_ref".to_string(),
            expires: 1900000000,
            scope: Some("rpc".to_string()),
        };
        mon.save_tokens(&saved);
        let serialized = std::fs::read_to_string(&tok_path).unwrap();
        assert!(serialized.contains("\"ClientId\":"));
        assert!(serialized.contains("\"Access\":"));
        assert!(serialized.contains("\"Refresh\":"));
        assert!(serialized.contains("\"Expires\":"));
        assert!(serialized.contains("\"Scope\":"));
        let mode = std::fs::metadata(&tok_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discord_chat_message_formatting_resolves_tags() {
        let mut names = HashMap::new();
        names.insert("12345".to_string(), "general".to_string());
        let msg = json!({
            "id": "999",
            "content": "hi <@!42> in <#12345> <@&77> <:wave:88> <t:1700000000:R>",
            "timestamp": "2026-01-01T12:00:00Z",
            "author": { "id": "1", "username": "alice", "global_name": "Alice", "avatar": "av1", "bot": false },
            "mentions": [{ "id": "42", "username": "bob", "global_name": "Bob" }],
            "embeds": [{ "title": "My Link" }],
            "attachments": [{}]
        });
        let parsed = DiscordMonitor::parse_message(&msg, Some(&names)).unwrap();
        assert_eq!(parsed.author, "Alice");
        assert_eq!(parsed.attachments, 1);
        assert_eq!(parsed.embed.as_deref(), Some("My Link"));
        assert_eq!(
            parsed.text,
            "hi @Bob in #general @role :wave: 2023-11-14 22:13 UTC"
        );
    }

    #[tokio::test]
    async fn discord_ipc_mock_handshake_and_voice_commands() {
        let dir = std::env::temp_dir().join(format!("pb_dc_ipc_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.json");
        std::fs::write(
            &cfg_path,
            r#"{"discord":{"enabled":true,"clientId":"111","clientSecret":"sec","allowControl":true}}"#,
        )
        .unwrap();
        let tok_path = dir.join("discord-token.json");
        let future_exp = chrono::Utc::now().timestamp() + 3600;
        std::fs::write(
            &tok_path,
            format!(
                r#"{{"ClientId":"111","Access":"acc","Refresh":"ref","Expires":{},"Scope":"rpc rpc.voice.read rpc.voice.write rpc.notifications.read"}}"#,
                future_exp
            ),
        )
        .unwrap();

        let store = ConfigStore::new(cfg_path);
        let mon = DiscordMonitor::new(store.clone());

        let (client_stream, mut server_stream) = tokio::io::duplex(64 * 1024);

        let server_task = tokio::spawn(async move {
            // 1. Handshake
            let (op, body) = DiscordMonitor::read_frame(&mut server_stream)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(op, 0);
            assert_eq!(body.unwrap()["client_id"], "111");
            DiscordMonitor::write_frame(&mut server_stream, 1, &json!({ "evt": "READY" }))
                .await
                .unwrap();

            // Respond to IPC commands until client disconnects
            while let Ok(Some((op, Some(msg)))) = DiscordMonitor::read_frame(&mut server_stream).await {
                if op == 3 {
                    DiscordMonitor::write_frame(&mut server_stream, 4, &msg).await.unwrap();
                    continue;
                }
                let cmd = msg["cmd"].as_str().unwrap_or("");
                let nonce = msg["nonce"].as_str().unwrap_or("");
                let data = match cmd {
                    "AUTHENTICATE" => json!({
                        "user": { "id": "99", "global_name": "Tester" },
                        "scopes": ["rpc", "rpc.voice.read", "rpc.voice.write", "rpc.notifications.read"]
                    }),
                    "GET_GUILDS" => json!({ "guilds": [{ "id": "10", "name": "Guild" }] }),
                    "GET_GUILD" => json!({ "icon_url": "https://cdn.discordapp.com/icons/10/abc123.png" }),
                    "GET_CHANNELS" => json!({ "channels": [{ "id": "20", "name": "Lounge", "type": 2 }] }),
                    "GET_VOICE_SETTINGS" => json!({ "mute": false, "deaf": false, "mode": { "type": "VOICE_ACTIVITY", "shortcut": [] } }),
                    "GET_SELECTED_VOICE_CHANNEL" => json!({ "id": "20", "name": "Lounge", "type": 2, "voice_states": [{ "user": { "id": "99", "username": "Tester", "avatar": "av" }, "voice_state": { "mute": false, "deaf": false } }] }),
                    "SET_VOICE_SETTINGS" => json!({ "mute": true, "deaf": false, "mode": { "type": "VOICE_ACTIVITY", "shortcut": [] } }),
                    _ => json!({}),
                };
                DiscordMonitor::write_frame(
                    &mut server_stream,
                    1,
                    &json!({ "cmd": cmd, "nonce": nonce, "data": data }),
                )
                .await
                .unwrap();
            }
        });

        let mon_conn = mon.clone();
        let cfg = store.get().discord;
        let conn_task = tokio::spawn(async move {
            let mut declined = HashSet::new();
            let mut logged_in = false;
            let _ = mon_conn
                .drive_stream(client_stream, &cfg, "111", &mut declined, &mut logged_in)
                .await;
        });

        // Wait up to 2s for connected snapshot
        for _ in 0..40 {
            if mon.snapshot().connected {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let snap = mon.snapshot();
        assert!(snap.connected);
        assert_eq!(snap.user.as_deref(), Some("Tester"));
        assert_eq!(snap.channel_name.as_deref(), Some("Lounge"));
        assert_eq!(snap.channels.len(), 1);
        assert_eq!(snap.channels[0].guild_icon.as_deref(), Some("abc123"));
        assert!(mon.knows("channel", "20"));
        assert!(!mon.knows("channel", "999"));

        assert!(mon.act_async("mute", None).await.is_none());
        assert!(mon.snapshot().muted);

        mon.stop();
        let _ = tokio::time::timeout(Duration::from_secs(2), conn_task).await;
        server_task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discord_favorites_apply_respects_known_ids_and_conflict() {
        let dir = std::env::temp_dir().join(format!("pb_dc_fav_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.json");
        let mut cfg = AgentConfig::default();
        cfg.pages = vec![PageConfig {
            id: "p1".to_string(),
            title: "Main".to_string(),
            enabled: true,
            widgets: Some(vec![WidgetConfig {
                id: "w1".to_string(),
                widget_type: "discord".to_string(),
                w: 4,
                h: 4,
                ..Default::default()
            }]),
            ..Default::default()
        }];
        std::fs::write(&cfg_path, serde_json::to_string(&cfg).unwrap()).unwrap();
        let store = ConfigStore::new(cfg_path);
        let ver = store.version();

        let bad = DiscordFavorites::apply(
            &store,
            "p1",
            "w1",
            Some("channel"),
            Some("12345"),
            true,
            |_, _| false,
            Some(ver),
        );
        assert_eq!(bad.status, 400);

        let ok = DiscordFavorites::apply(
            &store,
            "p1",
            "w1",
            Some("channel"),
            Some("12345"),
            true,
            |k, id| k == "channel" && id == "12345",
            Some(ver),
        );
        assert_eq!(ok.status, 200);
        let updated = store.get();
        let w = &updated.pages[0].widgets.as_ref().unwrap()[0];
        assert_eq!(DiscordFavorites::read(w, DiscordFavorites::CHANNELS_KEY), vec!["12345"]);

        let conflict = DiscordFavorites::apply(
            &store,
            "p1",
            "w1",
            Some("channel"),
            Some("12345"),
            false,
            |_, _| true,
            Some(ver),
        );
        assert_eq!(conflict.status, 409);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

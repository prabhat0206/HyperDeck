use hyperdeck_core::config::{AgentConfig, ConfigStore};
use hyperdeck_core::helpers::find_panel_widget;
use hyperdeck_core::paths::now_unix_ms;
use hyperdeck_integrations::tool_process::{home_dir, run_tool};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::Notify;
use url::Url;

const POLL_EVERY_MS: i64 = 60_000;
const FRIENDS_EVERY_MS: i64 = 15 * 60_000;
const MAX_ONLINE_FRIENDS: usize = 100;
const MAX_OFFLINE_FRIENDS: usize = 50;
const AVATAR_MAX_BYTES: usize = 512 * 1024;
const AVATAR_CACHE_LIMIT: usize = 8 * 1024 * 1024;
const MAX_RATE_LIMIT_DELAY_MS: i64 = 15 * 60_000;

const TOOLS: &[&str] = &[
    "228980", "1007", "1070560", "1391110", "1628350", "1493710", "2180100", "2348590",
    "250820", "1826330",
];
const COVER_NAMES: &[&str] = &[
    "library_600x900.jpg",
    "library_600x900_2x.jpg",
    "library_capsule.jpg",
    "header.jpg",
];
const MIN_SCAN_MS: i64 = 2000;
const MAX_MANIFEST_BYTES: u64 = 1 << 20;
const MAX_LOCAL_CONFIG_BYTES: u64 = 32 << 20;
const MAX_REGISTRY_BYTES: u64 = 4 << 20;
const MAX_COVER_BYTES: u64 = 4 << 20;

// --- VDF Parser ---

#[derive(Debug, Clone, Default)]
pub struct VdfNode {
    pub value: Option<String>,
    pub children: Vec<(String, VdfNode)>,
}

impl VdfNode {
    pub fn get(&self, key: &str) -> Option<&VdfNode> {
        self.children
            .iter()
            .rfind(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v)
    }

    pub fn str(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(|n| n.value.as_deref())
    }

    pub fn long(&self, key: &str) -> i64 {
        self.str(key)
            .and_then(|s| s.trim().parse::<i64>().ok())
            .unwrap_or(0)
    }

    fn set(&mut self, key: String, node: VdfNode) {
        if let Some(pos) = self
            .children
            .iter()
            .position(|(k, _)| k.eq_ignore_ascii_case(&key))
        {
            self.children[pos] = (key, node);
        } else {
            self.children.push((key, node));
        }
    }

    pub fn parse(text: &str) -> (VdfNode, bool) {
        Self::parse_chars(text)
    }

    fn parse_chars(text: &str) -> (VdfNode, bool) {
        let mut complete = true;
        let mut stack: Vec<(Option<String>, VdfNode)> = vec![(None, VdfNode::default())];
        let mut cur_key: Option<String> = None;
        let chars: Vec<char> = text.chars().collect();
        let mut i = 0usize;

        while i < chars.len() {
            let c = chars[i];
            if c.is_whitespace() {
                i += 1;
                continue;
            }
            if c == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            if c == '{' {
                i += 1;
                let k = cur_key.take();
                if k.is_none() {
                    complete = false;
                }
                stack.push((k, VdfNode::default()));
                continue;
            }
            if c == '}' {
                i += 1;
                if cur_key.is_some() {
                    complete = false;
                    cur_key = None;
                }
                if stack.len() > 1 {
                    let (k_opt, node) = stack.pop().unwrap();
                    if let Some(k) = k_opt {
                        stack.last_mut().unwrap().1.set(k, node);
                    }
                } else {
                    complete = false;
                }
                continue;
            }
            let token = if c == '"' {
                let mut sb = String::new();
                i += 1;
                while i < chars.len() && chars[i] != '"' {
                    if chars[i] == '\\' && i + 1 < chars.len() {
                        match chars[i + 1] {
                            'n' => sb.push('\n'),
                            't' => sb.push('\t'),
                            o => sb.push(o),
                        }
                        i += 2;
                        continue;
                    }
                    sb.push(chars[i]);
                    i += 1;
                }
                if i >= chars.len() {
                    complete = false;
                    break;
                }
                i += 1;
                sb
            } else {
                let start = i;
                while i < chars.len()
                    && !chars[i].is_whitespace()
                    && !matches!(chars[i], '{' | '}' | '"')
                {
                    i += 1;
                }
                let t: String = chars[start..i].iter().collect();
                if t.starts_with('[') && t.ends_with(']') {
                    continue;
                }
                t
            };

            if let Some(k) = cur_key.take() {
                stack.last_mut().unwrap().1.set(
                    k,
                    VdfNode {
                        value: Some(token),
                        children: Vec::new(),
                    },
                );
            } else {
                cur_key = Some(token);
            }
        }
        if stack.len() > 1 || cur_key.is_some() {
            complete = false;
        }
        while stack.len() > 1 {
            let (k_opt, node) = stack.pop().unwrap();
            if let Some(k) = k_opt {
                stack.last_mut().unwrap().1.set(k, node);
            }
        }
        (stack.pop().unwrap().1, complete)
    }
}

// --- SteamFriend / SteamMonitor ---

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SteamFriend {
    pub id: String,
    pub name: String,
    pub state: Option<i32>,
    pub game: Option<String>,
    #[serde(skip_serializing)]
    pub game_id: Option<String>,
    #[serde(skip_serializing)]
    pub avatar: Option<String>,
    pub last_logoff: Option<i64>,
    pub has_avatar: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SteamActivityEvent {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing)]
    pub avatar: Option<String>,
    pub kind: String,
    pub game: Option<String>,
    pub at: i64,
    pub has_avatar: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SteamSnapshot {
    pub connected: bool,
    pub error: Option<String>,
    pub total_friends: usize,
    pub online_count: usize,
    pub updated: Option<i64>,
    pub friends: Vec<SteamFriend>,
    pub activity: Vec<SteamActivityEvent>,
}

impl SteamSnapshot {
    pub fn empty(error: Option<String>) -> Self {
        Self {
            connected: false,
            error,
            total_friends: 0,
            online_count: 0,
            updated: None,
            friends: Vec::new(),
            activity: Vec::new(),
        }
    }
}

#[derive(Default)]
struct SteamPollerState {
    steam_id: Option<String>,
    api_key: Option<String>,
    friend_ids: Vec<String>,
    friends_at_ms: i64,
    next_poll_ms: i64,
    last_presence: HashMap<String, (i32, Option<String>, Option<String>)>,
    activity: Vec<SteamActivityEvent>,
    has_baseline: bool,
    rate_limit_failures: i32,
}

pub struct SteamMonitor {
    config: ConfigStore,
    http: reqwest::Client,
    published: RwLock<(SteamSnapshot, Option<String>, Option<String>)>,
    state: Mutex<SteamPollerState>,
    avatars: Mutex<(HashMap<String, (Vec<u8>, String)>, usize, u64)>,
    shutdown: Arc<Notify>,
}

impl SteamMonitor {
    pub fn new(config: ConfigStore) -> Arc<Self> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(20))
            .build()
            .expect("steam http client");
        Arc::new(Self {
            config,
            http,
            published: RwLock::new((SteamSnapshot::empty(None), None, None)),
            state: Mutex::new(SteamPollerState::default()),
            avatars: Mutex::new((HashMap::new(), 0, 0)),
            shutdown: Arc::new(Notify::new()),
        })
    }

    pub fn stop(&self) {
        self.shutdown.notify_waiters();
    }

    pub fn widget_wanted(cfg: &AgentConfig) -> bool {
        cfg.widgets(true)
            .into_iter()
            .any(|w| w.widget_type == "steam" || w.widget_type == "steam-activity")
    }

    pub fn snapshot(
        &self,
        include_friends: bool,
        include_offline: bool,
        include_activity: bool,
    ) -> SteamSnapshot {
        let cfg = self.config.get();
        let (snap, pub_id, pub_key) = self.published.read().unwrap().clone();
        let cur_id = cfg.steam.steam_id.as_deref().unwrap_or("").trim().to_string();
        let cur_key = cfg.steam.api_key.as_deref().unwrap_or("").trim().to_string();
        if !cfg.steam.enabled
            || !Self::widget_wanted(&cfg)
            || pub_id.as_deref() != Some(&cur_id)
            || pub_key.as_deref() != Some(&cur_key)
        {
            return SteamSnapshot::empty(None);
        }

        let friends = if !include_friends {
            Vec::new()
        } else {
            let mut out: Vec<SteamFriend> = snap
                .friends
                .iter()
                .filter(|f| f.state.is_some_and(|s| s > 0))
                .take(MAX_ONLINE_FRIENDS)
                .cloned()
                .collect();
            if include_offline {
                out.extend(
                    snap.friends
                        .iter()
                        .filter(|f| !f.state.is_some_and(|s| s > 0))
                        .take(MAX_OFFLINE_FRIENDS)
                        .cloned(),
                );
            }
            out
        };

        SteamSnapshot {
            connected: snap.connected,
            error: snap.error,
            total_friends: if include_friends { snap.total_friends } else { 0 },
            online_count: if include_friends { snap.online_count } else { 0 },
            updated: None,
            friends,
            activity: if include_activity {
                snap.activity
            } else {
                Vec::new()
            },
        }
    }

    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                self.tick().await;
                tokio::select! {
                    _ = self.shutdown.notified() => break,
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                }
            }
        })
    }

    async fn tick(&self) {
        let cfg = self.config.get();
        if !cfg.steam.enabled || !Self::widget_wanted(&cfg) {
            let had = self.state.lock().unwrap().steam_id.is_some();
            if had {
                let mut av = self.avatars.lock().unwrap();
                av.0.clear();
                av.1 = 0;
                av.2 += 1;
            }
            *self.state.lock().unwrap() = SteamPollerState::default();
            *self.published.write().unwrap() = (SteamSnapshot::empty(None), None, None);
            return;
        }
        let id = cfg.steam.steam_id.as_deref().unwrap_or("").trim().to_string();
        let key = cfg.steam.api_key.as_deref().unwrap_or("").trim().to_string();
        {
            let mut st = self.state.lock().unwrap();
            if st.steam_id.as_deref() != Some(&id) || st.api_key.as_deref() != Some(&key) {
                *st = SteamPollerState {
                    steam_id: Some(id.clone()),
                    api_key: Some(key.clone()),
                    ..Default::default()
                };
                let mut av = self.avatars.lock().unwrap();
                av.0.clear();
                av.1 = 0;
                av.2 += 1;
                *self.published.write().unwrap() = (SteamSnapshot::empty(None), None, None);
            }
        }
        if id.is_empty() || key.is_empty() {
            *self.published.write().unwrap() = (
                SteamSnapshot::empty(Some(
                    "Add your SteamID64 and Web API key in Settings › General › Steam".to_string(),
                )),
                Some(id),
                Some(key),
            );
            return;
        }
        let now = now_unix_ms();
        if now < self.state.lock().unwrap().next_poll_ms {
            return;
        }

        if !is_steam_id64(&id) {
            *self.published.write().unwrap() = (
                SteamSnapshot::empty(Some(
                    "Save the Steam profile URL in Settings to resolve it to a SteamID64".to_string(),
                )),
                Some(id),
                Some(key),
            );
            self.state.lock().unwrap().next_poll_ms = now + 120_000;
            return;
        }

        match self.refresh(&id, &key).await {
            Ok(()) => {
                let mut st = self.state.lock().unwrap();
                st.rate_limit_failures = 0;
                st.next_poll_ms = now_unix_ms() + POLL_EVERY_MS;
            }
            Err((msg, retry_ms)) => {
                let clean = msg.replace(&key, "[redacted]");
                let prev = self.published.read().unwrap().clone();
                let mut kept = if prev.1.as_deref() == Some(&id) && prev.2.as_deref() == Some(&key) {
                    prev.0
                } else {
                    SteamSnapshot::empty(None)
                };
                kept.connected = false;
                kept.error = Some(clean);
                *self.published.write().unwrap() = (kept, Some(id.clone()), Some(key.clone()));
                let mut st = self.state.lock().unwrap();
                if let Some(r) = retry_ms {
                    st.rate_limit_failures += 1;
                    st.next_poll_ms = now_unix_ms() + r;
                } else {
                    st.rate_limit_failures = 0;
                    st.next_poll_ms = now_unix_ms() + 120_000;
                }
            }
        }
    }

    async fn refresh(&self, steam_id: &str, api_key: &str) -> Result<(), (String, Option<i64>)> {
        let now = now_unix_ms();
        let need_friends = {
            let st = self.state.lock().unwrap();
            st.friends_at_ms == 0 || now - st.friends_at_ms >= FRIENDS_EVERY_MS
        };
        if need_friends {
            let doc = steam_api_get(
                &self.http,
                "ISteamUser/GetFriendList/v1/",
                &[("steamid", steam_id), ("relationship", "friend")],
                api_key,
            )
            .await?;
            let mut ids = Vec::new();
            let mut seen = HashSet::new();
            if let Some(arr) = doc
                .get("friendslist")
                .and_then(|f| f.get("friends"))
                .and_then(|v| v.as_array())
            {
                for f in arr {
                    if let Some(sid) = f.get("steamid").and_then(|v| v.as_str()) {
                        if is_steam_id64(sid) && seen.insert(sid.to_string()) {
                            ids.push(sid.to_string());
                        }
                    }
                }
            }
            let mut st = self.state.lock().unwrap();
            st.friend_ids = ids;
            st.friends_at_ms = now;
            let keep: HashSet<String> = st.friend_ids.iter().cloned().collect();
            st.last_presence.retain(|k, _| keep.contains(k));
        }

        let friend_ids = self.state.lock().unwrap().friend_ids.clone();
        let mut friends = Vec::new();
        for chunk in friend_ids.chunks(100) {
            let joined = chunk.join(",");
            let summaries = steam_api_get(
                &self.http,
                "ISteamUser/GetPlayerSummaries/v2/",
                &[("steamids", &joined)],
                api_key,
            )
            .await?;
            if let Some(players) = summaries
                .get("response")
                .and_then(|r| r.get("players"))
                .and_then(|v| v.as_array())
            {
                for p in players {
                    let Some(id) = p.get("steamid").and_then(|v| v.as_str()) else {
                        continue;
                    };
                    let state = p
                        .get("personastate")
                        .and_then(|v| v.as_i64())
                        .map(|n| n as i32);
                    let last_logoff = p
                        .get("lastlogoff")
                        .and_then(|v| v.as_i64())
                        .filter(|&n| n > 0);
                    let avatar = ["avatarfull", "avatarmedium", "avatar"]
                        .iter()
                        .find_map(|k| p.get(*k).and_then(|v| v.as_str()))
                        .filter(|u| is_safe_avatar_url(u))
                        .map(str::to_string);
                    let has_avatar = avatar.is_some();
                    friends.push(SteamFriend {
                        id: id.to_string(),
                        name: p
                            .get("personaname")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        state,
                        game: p
                            .get("gameextrainfo")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                        game_id: p
                            .get("gameid")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                        avatar,
                        last_logoff,
                        has_avatar,
                    });
                }
            }
        }

        friends.sort_by(|a, b| {
            (b.state.is_some_and(|s| s > 0))
                .cmp(&(a.state.is_some_and(|s| s > 0)))
                .then_with(|| {
                    (!b.game.as_deref().unwrap_or("").trim().is_empty())
                        .cmp(&(!a.game.as_deref().unwrap_or("").trim().is_empty()))
                })
                .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
        });

        let activity = {
            let mut st = self.state.lock().unwrap();
            let baseline = st.has_baseline;
            for f in &friends {
                let Some(state_val) = f.state else { continue };
                let cur = (state_val, f.game.clone(), f.game_id.clone());
                if baseline {
                    if let Some(prev) = st.last_presence.get(&f.id) {
                        let changed_game = f.game.as_deref().is_some_and(|g| !g.trim().is_empty())
                            && (f.game != prev.1 || f.game_id != prev.2);
                        let kind = if changed_game {
                            Some("playing")
                        } else if prev.0 == 0 && state_val > 0 {
                            Some("online")
                        } else if prev.0 > 0 && state_val == 0 {
                            Some("offline")
                        } else {
                            None
                        };
                        if let Some(k) = kind {
                            st.activity.insert(
                                0,
                                SteamActivityEvent {
                                    id: f.id.clone(),
                                    name: f.name.clone(),
                                    avatar: f.avatar.clone(),
                                    kind: k.to_string(),
                                    game: f.game.clone(),
                                    at: now,
                                    has_avatar: f.has_avatar,
                                },
                            );
                            st.activity.truncate(20);
                        }
                    }
                }
                st.last_presence.insert(f.id.clone(), cur);
            }
            st.has_baseline = true;
            st.activity.clone()
        };

        let online_count = friends.iter().filter(|f| f.state.is_some_and(|s| s > 0)).count();
        let snap = SteamSnapshot {
            connected: true,
            error: None,
            total_friends: friend_ids.len(),
            online_count,
            updated: Some(now),
            friends,
            activity,
        };
        *self.published.write().unwrap() = (
            snap,
            Some(steam_id.to_string()),
            Some(api_key.to_string()),
        );
        Ok(())
    }

    pub async fn avatar(&self, id: &str) -> Option<(Vec<u8>, String)> {
        if !is_steam_id64(id) {
            return None;
        }
        let url = {
            let (snap, _, _) = self.published.read().unwrap().clone();
            snap.friends
                .iter()
                .find(|f| f.id == id)
                .and_then(|f| f.avatar.clone())
                .or_else(|| {
                    snap.activity
                        .iter()
                        .find(|e| e.id == id)
                        .and_then(|e| e.avatar.clone())
                })?
        };
        if !is_safe_avatar_url(&url) {
            return None;
        }
        let generation = {
            let av = self.avatars.lock().unwrap();
            if let Some(hit) = av.0.get(&url) {
                return Some(hit.clone());
            }
            av.2
        };
        let mut res = self.http.get(&url).send().await.ok()?;
        if !res.status().is_success()
            || res.content_length().is_some_and(|n| n > AVATAR_MAX_BYTES as u64)
        {
            return None;
        }
        let mime = res
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.split(';').next().unwrap_or("").trim().to_string())?;
        if !matches!(
            mime.as_str(),
            "image/jpeg" | "image/png" | "image/webp" | "image/gif"
        ) {
            return None;
        }
        let mut buf = Vec::new();
        while let Ok(Some(chunk)) = res.chunk().await {
            if buf.len() + chunk.len() > AVATAR_MAX_BYTES {
                return None;
            }
            buf.extend_from_slice(&chunk);
        }
        if buf.is_empty() {
            return None;
        }
        let mut av = self.avatars.lock().unwrap();
        if av.2 != generation {
            return None;
        }
        if av.1 + buf.len() > AVATAR_CACHE_LIMIT {
            av.0.clear();
            av.1 = 0;
        }
        av.1 += buf.len();
        av.0.insert(url, (buf.clone(), mime.clone()));
        Some((buf, mime))
    }

    pub async fn resolve_account_id(&self, input: &str, api_key: &str) -> Result<String, String> {
        let v = input.trim();
        if is_steam_id64(v) {
            return Ok(v.to_string());
        }
        let vanity = if let Ok(u) = Url::parse(v) {
            let host = u.host_str().unwrap_or("").to_ascii_lowercase();
            if host != "steamcommunity.com" && host != "www.steamcommunity.com" {
                return Err("Enter a SteamID64 or a steamcommunity.com profile link".to_string());
            }
            let parts: Vec<&str> = u.path().split('/').filter(|s| !s.is_empty()).collect();
            if parts.len() >= 2 && parts[0].eq_ignore_ascii_case("profiles") {
                if is_steam_id64(parts[1]) {
                    return Ok(parts[1].to_string());
                }
                return Err(
                    "That Steam profile link does not contain a public profile ID".to_string(),
                );
            }
            if parts.len() >= 2 && parts[0].eq_ignore_ascii_case("id") {
                parts[1].to_string()
            } else {
                return Err(
                    "That Steam profile link does not contain a public profile ID".to_string(),
                );
            }
        } else {
            v.to_string()
        };
        if vanity.is_empty() || vanity.contains('/') || vanity.chars().any(char::is_whitespace) {
            return Err("Enter a SteamID64 or a Steam custom profile link".to_string());
        }
        let doc = steam_api_get(
            &self.http,
            "ISteamUser/ResolveVanityURL/v1/",
            &[("vanityurl", &vanity)],
            api_key,
        )
        .await
        .map_err(|(m, _)| m)?;
        let resp = doc.get("response");
        let resolved = resp
            .and_then(|r| r.get("steamid"))
            .and_then(|v| v.as_str())
            .filter(|s| is_steam_id64(s));
        if resp.and_then(|r| r.get("success")).and_then(|v| v.as_i64()) != Some(1) {
            return Err("Steam could not find that custom profile URL".to_string());
        }
        resolved
            .map(str::to_string)
            .ok_or_else(|| "Steam could not find that custom profile URL".to_string())
    }
}

async fn steam_api_get(
    http: &reqwest::Client,
    method: &str,
    query: &[(&str, &str)],
    api_key: &str,
) -> Result<Value, (String, Option<i64>)> {
    let res = http
        .get(format!("https://api.steampowered.com/{}", method))
        .query(query)
        .header("x-webapi-key", api_key)
        .send()
        .await
        .map_err(|e| {
            let msg = if e.is_timeout() {
                "Steam did not respond in time. Try again later."
            } else {
                "Could not reach Steam. Check the internet connection and try again."
            };
            (msg.to_string(), None)
        })?;
    let st = res.status();
    if !st.is_success() {
        let msg = match st {
            reqwest::StatusCode::FORBIDDEN => {
                "Steam rejected the Web API key. Check it in Settings › General › Steam."
            }
            reqwest::StatusCode::UNAUTHORIZED if method.contains("GetFriendList") => {
                "Steam could not read the friend list. Check the API key and profile, and set your Steam friend list to Public."
            }
            reqwest::StatusCode::UNAUTHORIZED => {
                "Steam rejected the Web API key. Check it in Settings › General › Steam."
            }
            reqwest::StatusCode::TOO_MANY_REQUESTS => {
                "Steam is rate limiting requests. The agent will retry automatically."
            }
            _ => return Err((format!("Steam Web API is temporarily unavailable (HTTP {}).", st.as_u16()), None)),
        };
        let ra = (st == reqwest::StatusCode::TOO_MANY_REQUESTS).then(|| {
            res.headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<i64>().ok())
                .map(|s| (s * 1000).clamp(1000, MAX_RATE_LIMIT_DELAY_MS))
                .unwrap_or(60_000)
        });
        return Err((msg.to_string(), ra));
    }
    res.json::<Value>().await.map_err(|_| {
        (
            "Steam returned an unreadable response.".to_string(),
            None,
        )
    })
}

fn is_steam_id64(s: &str) -> bool {
    s.len() == 17 && s.bytes().all(|b| b.is_ascii_digit())
}

pub fn is_safe_avatar_url(raw: &str) -> bool {
    Url::parse(raw.trim()).ok().is_some_and(|u| {
        u.scheme() == "https"
            && u.port().is_none()
            && u.username().is_empty()
            && u.password().is_none()
            && u.host_str().is_some_and(|h| {
                let hl = h.to_ascii_lowercase();
                hl.ends_with(".steamstatic.com") || hl == "steamcdn-a.akamaihd.net"
            })
    })
}

// --- SteamLibrary (local manifests, covers, running app, launch) ---

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SteamGame {
    pub id: String,
    pub name: String,
    pub last_played: i64,
    pub size_gb: f64,
    pub state: String,
    pub progress: Option<f64>,
    pub cover: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SteamPick {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SteamLibraryView {
    pub enabled: bool,
    pub found: bool,
    pub error: Option<String>,
    pub running: Option<String>,
    pub games: Vec<SteamGame>,
}

#[derive(Default)]
struct LibCache {
    root: Option<PathBuf>,
    root_at: i64,
    games: Vec<SteamGame>,
    scanned_at: i64,
    error: Option<String>,
    manifests: HashMap<PathBuf, (Option<SystemTime>, u64, Option<SteamGame>)>,
    covers: HashMap<String, bool>,
    covers_at: i64,
}

pub struct SteamLibrary {
    config: ConfigStore,
    cache: Mutex<LibCache>,
}

impl SteamLibrary {
    pub fn new(config: ConfigStore) -> Arc<Self> {
        Arc::new(Self {
            config,
            cache: Mutex::new(LibCache::default()),
        })
    }

    pub fn wanted(&self) -> bool {
        self.config
            .get()
            .widgets(true)
            .into_iter()
            .any(|w| w.widget_type == "steam-library")
    }

    pub fn launch_allowed(&self, device_id: Option<&str>, widget: Option<&str>) -> bool {
        find_panel_widget(
            &self.config.get(),
            device_id,
            widget,
            "steam-library",
        )
        .is_some_and(|w| w.opt_bool("allowLaunch") == Some(true))
    }

    pub fn view(&self) -> SteamLibraryView {
        if !self.wanted() {
            return SteamLibraryView {
                enabled: false,
                found: false,
                error: None,
                running: None,
                games: Vec::new(),
            };
        }
        let Some(root) = self.root() else {
            return SteamLibraryView {
                enabled: true,
                found: false,
                error: Some("Steam was not found on this computer".to_string()),
                running: None,
                games: Vec::new(),
            };
        };
        let mut games = self.games(&root, false);
        games.sort_by(|a, b| {
            b.last_played
                .cmp(&a.last_played)
                .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
        });
        let running = Self::running_app_id(&root)
            .filter(|&id| id > 0)
            .map(|id| id.to_string());
        let error = self.cache.lock().unwrap().error.clone();
        SteamLibraryView {
            enabled: true,
            found: true,
            error,
            running,
            games,
        }
    }

    pub fn installed(&self) -> Vec<SteamPick> {
        let Some(root) = self.root() else {
            return Vec::new();
        };
        let mut games = self.games(&root, false);
        games.sort_by(|a, b| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()));
        games
            .into_iter()
            .map(|g| SteamPick {
                id: g.id,
                name: g.name,
            })
            .collect()
    }

    pub fn cover_path(&self, id: &str) -> Option<PathBuf> {
        if !is_app_id(id) || !self.wanted() {
            return None;
        }
        let root = self.root()?;
        if !self.games(&root, false).iter().any(|g| g.id == id) {
            return None;
        }
        Self::find_cover(&root, id)
    }

    pub async fn launch(
        &self,
        device_id: Option<&str>,
        widget: Option<&str>,
        id: &str,
    ) -> Option<(&'static str, &'static str)> {
        if !self.launch_allowed(device_id, widget) {
            return Some((
                "off",
                r#"Turn on "Let the phone start games" in this Steam library widget's settings"#,
            ));
        }
        if !is_app_id(id) {
            return Some(("notinstalled", "That game is not installed"));
        }
        let Some(root) = self.root() else {
            return Some(("nosteam", "Steam was not found on this computer"));
        };
        let games = self.games(&root, true);
        if !self.launch_allowed(device_id, widget) {
            return Some((
                "off",
                r#"Turn on "Let the phone start games" in this Steam library widget's settings"#,
            ));
        }
        let Some(game) = games.into_iter().find(|g| g.id == id) else {
            return Some(("notinstalled", "That game is not installed"));
        };
        let url = format!("steam://rungameid/{}", game.id);
        let bin = if cfg!(target_os = "macos") {
            "/usr/bin/open"
        } else {
            "xdg-open"
        };
        match run_tool(bin, &[&url], Duration::from_secs(10), None, &[]).await {
            Ok(out) if out.exit_code == 0 => None,
            _ => Some(("failed", "Steam could not be started")),
        }
    }

    fn root(&self) -> Option<PathBuf> {
        let now = mono_ms();
        {
            let c = self.cache.lock().unwrap();
            if c.root_at != 0 && now - c.root_at < 60_000 {
                return c.root.clone();
            }
        }
        let found = default_steam_root(&home_dir());
        let mut c = self.cache.lock().unwrap();
        c.root = found.clone();
        c.root_at = now;
        found
    }

    fn games(&self, root: &Path, force: bool) -> Vec<SteamGame> {
        let now = mono_ms();
        {
            let c = self.cache.lock().unwrap();
            if !force && c.scanned_at != 0 && now - c.scanned_at < MIN_SCAN_MS {
                return c.games.clone();
            }
        }
        let played = Self::last_played_from_local_config(root);
        let folders = Self::library_folders(root);
        let mut by_id: HashMap<String, SteamGame> = HashMap::new();
        let mut seen = HashSet::new();

        for folder in folders {
            let apps = folder.join("steamapps");
            if !apps.is_dir() {
                continue;
            }
            let Ok(rd) = std::fs::read_dir(&apps) else {
                continue;
            };
            for entry in rd.filter_map(|e| e.ok()) {
                let fname = entry.file_name();
                let fs = fname.to_string_lossy();
                if !fs.starts_with("appmanifest_") || !fs.ends_with(".acf") {
                    continue;
                }
                let path = entry.path();
                seen.insert(path.clone());
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                if meta.len() > MAX_MANIFEST_BYTES {
                    continue;
                }
                let stamp = meta.modified().ok();
                let mut game_opt = {
                    let c = self.cache.lock().unwrap();
                    c.manifests
                        .get(&path)
                        .filter(|(s, len, _)| *s == stamp && *len == meta.len())
                        .and_then(|(_, _, g)| g.clone())
                };
                if game_opt.is_none() {
                    let parsed = std::fs::read_to_string(&path)
                        .ok()
                        .and_then(|t| Self::read_manifest(&t));
                    self.cache
                        .lock()
                        .unwrap()
                        .manifests
                        .insert(path, (stamp, meta.len(), parsed.clone()));
                    game_opt = parsed;
                }
                let Some(mut game) = game_opt else {
                    continue;
                };
                if let Some(&lp) = played.get(&game.id) {
                    if lp > game.last_played {
                        game.last_played = lp;
                    }
                }
                game.cover = self.has_cover(root, &game.id);
                if by_id
                    .get(&game.id)
                    .is_none_or(|o| o.state != "ready" && game.state == "ready")
                {
                    by_id.insert(game.id.clone(), game);
                }
            }
        }

        let games: Vec<SteamGame> = by_id.into_values().collect();
        let mut c = self.cache.lock().unwrap();
        c.manifests.retain(|k, _| seen.contains(k));
        c.games = games.clone();
        c.scanned_at = mono_ms();
        c.error = None;
        games
    }

    fn has_cover(&self, root: &Path, id: &str) -> bool {
        let now = mono_ms();
        {
            let mut c = self.cache.lock().unwrap();
            if c.covers_at != 0 && now - c.covers_at < 300_000 {
                if let Some(&has) = c.covers.get(id) {
                    return has;
                }
            } else {
                c.covers.clear();
                c.covers_at = now;
            }
        }
        let has = Self::find_cover(root, id).is_some();
        self.cache.lock().unwrap().covers.insert(id.to_string(), has);
        has
    }

    fn find_cover(root: &Path, app_id: &str) -> Option<PathBuf> {
        let cache = root.join("appcache").join("librarycache").canonicalize().ok()?;
        let dir = cache.join(app_id);
        if dir.is_dir() && !is_symlink(&dir) {
            for name in COVER_NAMES {
                let direct = dir.join(name);
                if safe_cover(&cache, &direct) {
                    return Some(direct);
                }
                if let Ok(rd) = std::fs::read_dir(&dir) {
                    for sub in rd.filter_map(|e| e.ok()) {
                        let p = sub.path().join(name);
                        if safe_cover(&cache, &p) {
                            return Some(p);
                        }
                    }
                }
            }
        }
        for name in COVER_NAMES {
            let flat = cache.join(format!("{}_{}", app_id, name));
            if safe_cover(&cache, &flat) {
                return Some(flat);
            }
        }
        None
    }

    fn library_folders(root: &Path) -> Vec<PathBuf> {
        let mut folders = vec![root.to_path_buf()];
        let vdf = [
            root.join("steamapps").join("libraryfolders.vdf"),
            root.join("config").join("libraryfolders.vdf"),
        ]
        .into_iter()
        .find(|p| p.is_file());
        if let Some(p) = vdf {
            if p.metadata().is_ok_and(|m| m.len() <= MAX_MANIFEST_BYTES) {
                if let Ok(txt) = std::fs::read_to_string(&p) {
                    let (doc, _) = VdfNode::parse_chars(&txt);
                    if let Some(lf) = doc.get("libraryfolders") {
                        for (k, node) in &lf.children {
                            if !k.bytes().all(|b| b.is_ascii_digit()) {
                                continue;
                            }
                            let path_str = node
                                .value
                                .as_deref()
                                .or_else(|| node.str("path"))
                                .unwrap_or("")
                                .trim();
                            if !path_str.is_empty() {
                                let pb = PathBuf::from(path_str);
                                if !folders.contains(&pb) {
                                    folders.push(pb);
                                }
                            }
                        }
                    }
                }
            }
        }
        folders
    }

    fn last_played_from_local_config(root: &Path) -> HashMap<String, i64> {
        let users = root.join("userdata");
        let Ok(rd) = std::fs::read_dir(&users) else {
            return HashMap::new();
        };
        let newest = rd
            .filter_map(|e| e.ok())
            .map(|e| e.path().join("config").join("localconfig.vdf"))
            .filter(|p| p.is_file())
            .max_by_key(|p| p.metadata().and_then(|m| m.modified()).ok());
        let Some(file) = newest else {
            return HashMap::new();
        };
        if !file
            .metadata()
            .is_ok_and(|m| m.len() <= MAX_LOCAL_CONFIG_BYTES)
        {
            return HashMap::new();
        }
        let Ok(txt) = std::fs::read_to_string(&file) else {
            return HashMap::new();
        };
        let (doc, _) = VdfNode::parse_chars(&txt);
        let Some(apps) = doc
            .get("UserLocalConfigStore")
            .and_then(|n| n.get("Software"))
            .and_then(|n| n.get("Valve"))
            .and_then(|n| n.get("Steam"))
            .and_then(|n| n.get("apps"))
        else {
            return HashMap::new();
        };
        let mut out = HashMap::new();
        for (id, node) in &apps.children {
            if is_app_id(id) {
                let lp = node.long("LastPlayed");
                if lp > 0 {
                    out.insert(id.clone(), lp);
                }
            }
        }
        out
    }

    pub fn read_manifest(text: &str) -> Option<SteamGame> {
        let (doc, complete) = VdfNode::parse_chars(text);
        if !complete {
            return None;
        }
        let app = doc.get("AppState")?;
        let id = app.str("appid")?;
        if !is_app_id(id) || TOOLS.contains(&id) {
            return None;
        }
        let name = app
            .str("name")
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("App {}", id));
        let lower = name.to_ascii_lowercase();
        if lower.starts_with("proton ")
            || lower.starts_with("steam linux runtime")
            || lower.starts_with("steamworks ")
        {
            return None;
        }
        let (state, progress) = state_of(
            app.long("StateFlags"),
            app.long("BytesToDownload"),
            app.long("BytesDownloaded"),
        );
        let size_gb = (app.long("SizeOnDisk") as f64 / 1e8).round() / 10.0;
        Some(SteamGame {
            id: id.to_string(),
            name,
            last_played: app.long("LastPlayed"),
            size_gb,
            state: state.to_string(),
            progress,
            cover: false,
        })
    }

    fn running_app_id(root: &Path) -> Option<i64> {
        let home = home_dir();
        for p in [home.join(".steam/registry.vdf"), root.join("registry.vdf")] {
            if !p.is_file() {
                continue;
            }
            if !p.metadata().is_ok_and(|m| m.len() <= MAX_REGISTRY_BYTES) {
                continue;
            }
            if let Ok(txt) = std::fs::read_to_string(&p) {
                let (doc, _) = VdfNode::parse_chars(&txt);
                let id = doc
                    .get("Registry")
                    .and_then(|n| n.get("HKCU"))
                    .and_then(|n| n.get("Software"))
                    .and_then(|n| n.get("Valve"))
                    .and_then(|n| n.get("Steam"))
                    .map(|n| n.long("RunningAppID"))
                    .unwrap_or(0);
                return Some(id);
            }
        }
        None
    }
}

fn default_steam_root(home: &Path) -> Option<PathBuf> {
    let cand = if cfg!(target_os = "macos") {
        vec![home.join("Library/Application Support/Steam")]
    } else {
        vec![
            home.join(".steam/steam"),
            home.join(".local/share/Steam"),
        ]
    };
    cand.into_iter().find(|p| p.join("steamapps").is_dir())
}

fn state_of(flags: i64, to_dl: i64, dl: i64) -> (&'static str, Option<f64>) {
    let progress = if to_dl > 0 {
        Some(((dl as f64 / to_dl as f64).clamp(0.0, 1.0) * 1000.0).round() / 1000.0)
    } else {
        None
    };
    const UPDATE_REQUIRED: i64 = 1 << 1;
    const FULLY_INSTALLED: i64 = 1 << 2;
    const PAUSED_MASK: i64 = (1 << 9) | (1 << 23);
    const UPDATING_MASK: i64 = (1 << 8)
        | (1 << 10)
        | (1 << 16)
        | (1 << 17)
        | (1 << 18)
        | (1 << 19)
        | (1 << 20)
        | (1 << 21)
        | (1 << 22);
    if (flags & PAUSED_MASK) != 0 {
        ("paused", progress)
    } else if (flags & UPDATING_MASK) != 0 {
        ("updating", progress)
    } else if (flags & UPDATE_REQUIRED) != 0 || (flags & FULLY_INSTALLED) == 0 {
        ("update", progress)
    } else {
        ("ready", None)
    }
}

fn is_app_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 10 && id.bytes().all(|b| b.is_ascii_digit())
}

fn is_symlink(p: &Path) -> bool {
    std::fs::symlink_metadata(p)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(true)
}

fn safe_cover(cache: &Path, file: &Path) -> bool {
    let Ok(full) = file.canonicalize() else {
        return false;
    };
    if !full.starts_with(cache) {
        return false;
    }
    let Ok(meta) = std::fs::symlink_metadata(&full) else {
        return false;
    };
    meta.is_file() && meta.len() > 0 && meta.len() <= MAX_COVER_BYTES && !meta.file_type().is_symlink()
}

// --- OtherGames (empty on macOS matching upstream OtherGames.cs) ---

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OtherGame {
    pub id: String,
    pub name: String,
    pub source: String,
    pub cover: bool,
    pub shortcuts: Vec<String>,
    pub art: bool,
}

pub struct OtherGames;

impl OtherGames {
    pub fn list() -> Vec<OtherGame> {
        Vec::new()
    }

    pub fn launch_refused(cfg: &AgentConfig, device_id: Option<&str>, widget: Option<&str>) -> (&'static str, &'static str) {
        let Some(w) = find_panel_widget(cfg, device_id, widget, "steam-library") else {
            return ("off", r#"Turn on "Let the phone start games" in this Game library widget's settings"#);
        };
        if w.opt_bool("allowLaunch") != Some(true) {
            return ("off", r#"Turn on "Let the phone start games" in this Game library widget's settings"#);
        }
        ("othersoff", r#"Turn on "Let the phone start the games found outside Steam" in this Game library widget's settings"#)
    }
}

fn mono_ms() -> i64 {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    START.elapsed().as_millis() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_vdf_and_steam_manifest() {
        let acf = r#"
        "AppState"
        {
            "appid" "440"
            "name" "Team Fortress 2"
            "StateFlags" "4"
            "SizeOnDisk" "25000000000"
            "LastPlayed" "1700000000"
        }"#;
        let g = SteamLibrary::read_manifest(acf).unwrap();
        assert_eq!(g.id, "440");
        assert_eq!(g.name, "Team Fortress 2");
        assert_eq!(g.state, "ready");
        assert_eq!(g.size_gb, 25.0);
        assert!(is_safe_avatar_url("https://avatars.steamstatic.com/abc.jpg"));
        assert!(!is_safe_avatar_url("http://avatars.steamstatic.com/abc.jpg"));
    }
}

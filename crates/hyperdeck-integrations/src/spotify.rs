use base64::Engine;
use hyperdeck_core::config::ConfigStore;
use hyperdeck_core::paths::{now_unix_ms, write_private_atomic};
use hyperdeck_core::traits::DeckResult;
use rand::RngCore;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::Duration;
use subtle::ConstantTimeEq;
use tokio::sync::Mutex as AsyncMutex;

static COVER_URL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\Ahttps://i\.scdn\.co/image/[A-Za-z0-9]+\z").unwrap());
static PLAYBACK_URI_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\Aspotify:(?:track|episode|playlist|album):[A-Za-z0-9]{22}\z").unwrap()
});

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
struct SpotifyToken {
    client_id: String,
    access: String,
    refresh: String,
    expires: i64,
}

#[derive(Clone)]
struct PendingAuth {
    state: String,
    verifier: String,
    client_id: String,
    expires: i64,
}

#[derive(Clone)]
struct SnapshotEntry {
    value: Value,
    auth: (String, String),
    generation: i64,
    read_at: i64,
    context: Option<String>,
}

struct SpotifyInner {
    pending: Option<PendingAuth>,
    token: Option<SpotifyToken>,
    token_is_manual: bool,
}

pub struct SpotifyControl {
    config: ConfigStore,
    port: u16,
    http: reqwest::Client,
    api_base: String,
    token_url: String,
    token_gate: AsyncMutex<()>,
    read_gate: AsyncMutex<()>,
    inner: Mutex<SpotifyInner>,
    snapshot: RwLock<Option<SnapshotEntry>>,
    generation: AtomicI64,
    retry_at: AtomicI64,
    play_check_delay: Duration,
}

impl SpotifyControl {
    pub fn new(config: ConfigStore, port: u16) -> Arc<Self> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(8))
            .user_agent(format!("HyperDeck/{}", hyperdeck_core::paths::VERSION))
            .build()
            .expect("spotify http client");
        Arc::new(Self {
            config,
            port,
            http,
            api_base: "https://api.spotify.com/v1".to_string(),
            token_url: "https://accounts.spotify.com/api/token".to_string(),
            token_gate: AsyncMutex::new(()),
            read_gate: AsyncMutex::new(()),
            inner: Mutex::new(SpotifyInner {
                pending: None,
                token: None,
                token_is_manual: false,
            }),
            snapshot: RwLock::new(None),
            generation: AtomicI64::new(0),
            retry_at: AtomicI64::new(0),
            play_check_delay: Duration::from_millis(300),
        })
    }

    pub fn redirect_uri(&self) -> String {
        format!("http://127.0.0.1:{}/api/controls/spotify/callback", self.port)
    }

    fn credential_path(&self) -> PathBuf {
        PathBuf::from(format!("{}.spotify.json", self.config.path().display()))
    }

    fn current_auth(&self) -> (String, String) {
        let c = self.config.get().controls;
        (
            c.spotify_client_id.unwrap_or_default(),
            c.spotify_token.unwrap_or_default(),
        )
    }

    fn b64url(bytes: &[u8]) -> String {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    }

    pub fn begin(&self) -> Result<String, String> {
        let client = self
            .config
            .get()
            .controls
            .spotify_client_id
            .filter(|s| !s.trim().is_empty() && s.len() <= 128)
            .ok_or_else(|| "Save a Spotify Client ID in desktop settings first".to_string())?;

        let mut st_bytes = [0u8; 32];
        let mut vf_bytes = [0u8; 64];
        rand::thread_rng().fill_bytes(&mut st_bytes);
        rand::thread_rng().fill_bytes(&mut vf_bytes);
        let state = Self::b64url(&st_bytes);
        let verifier = Self::b64url(&vf_bytes);
        let challenge = Self::b64url(&Sha256::digest(verifier.as_bytes()));

        let pending = PendingAuth {
            state: state.clone(),
            verifier,
            client_id: client.clone(),
            expires: now_unix_ms() + 600_000,
        };
        self.inner.lock().unwrap().pending = Some(pending);

        let url = format!(
            "https://accounts.spotify.com/authorize?client_id={}&response_type=code&redirect_uri={}&state={}&code_challenge_method=S256&code_challenge={}&scope={}",
            enc(&client),
            enc(&self.redirect_uri()),
            enc(&state),
            enc(&challenge),
            enc("user-read-playback-state user-read-currently-playing user-modify-playback-state user-library-modify")
        );
        Ok(url)
    }

    pub fn has_pending_state(&self, state: Option<&str>) -> bool {
        let Some(s) = state.filter(|x| !x.is_empty()) else {
            return false;
        };
        let inner = self.inner.lock().unwrap();
        let Some(ref pending) = inner.pending else {
            return false;
        };
        if pending.expires <= now_unix_ms() {
            return false;
        }
        let a = s.as_bytes();
        let b = pending.state.as_bytes();
        a.len() == b.len() && bool::from(a.ct_eq(b))
    }

    pub async fn complete(&self, state: &str, code: &str) -> Result<bool, String> {
        let pending = {
            let mut inner = self.inner.lock().unwrap();
            let valid = {
                if state.is_empty() || code.is_empty() || code.len() > 4096 {
                    false
                } else if let Some(ref p) = inner.pending {
                    p.expires > now_unix_ms()
                        && state.len() == p.state.len()
                        && bool::from(state.as_bytes().ct_eq(p.state.as_bytes()))
                } else {
                    false
                }
            };
            if !valid {
                return Ok(false);
            }
            inner.pending.take().unwrap()
        };
        if self.config.get().controls.spotify_client_id.as_deref() != Some(&pending.client_id) {
            return Ok(false);
        }
        let _gate = self.token_gate.lock().await;
        let redir = self.redirect_uri();
        let token = self
            .token_request(
                &[
                    ("client_id", pending.client_id.as_str()),
                    ("grant_type", "authorization_code"),
                    ("code", code),
                    ("redirect_uri", redir.as_str()),
                    ("code_verifier", pending.verifier.as_str()),
                ],
                &pending.client_id,
                "",
            )
            .await?;
        self.save_token(token)?;
        self.new_generation();
        Ok(true)
    }

    fn new_generation(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        *self.snapshot.write().unwrap() = None;
        self.retry_at.store(0, Ordering::Release);
    }

    async fn token_request(
        &self,
        fields: &[(&str, &str)],
        client: &str,
        old_refresh: &str,
    ) -> Result<SpotifyToken, String> {
        let res = self
            .http
            .post(&self.token_url)
            .form(fields)
            .send()
            .await
            .map_err(|_| "Spotify authorization failed; reconnect from desktop settings".to_string())?;
        if !res.status().is_success() {
            return Err("Spotify authorization failed; reconnect from desktop settings".to_string());
        }
        let doc: Value = res
            .json()
            .await
            .map_err(|_| "Spotify returned unreadable token response".to_string())?;
        let access = doc
            .get("access_token")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| "Spotify returned no access token".to_string())?;
        let refresh = doc
            .get("refresh_token")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(old_refresh);
        let secs = doc
            .get("expires_in")
            .and_then(|v| v.as_i64())
            .map(|x| x.clamp(30, 86400))
            .unwrap_or(3600);
        Ok(SpotifyToken {
            client_id: client.to_string(),
            access: access.to_string(),
            refresh: refresh.to_string(),
            expires: now_unix_ms() + secs * 1000,
        })
    }

    fn save_token(&self, tok: SpotifyToken) -> Result<(), String> {
        let bytes = serde_json::to_vec(&tok).map_err(|e| e.to_string())?;
        write_private_atomic(&self.credential_path(), &bytes).map_err(|e| e.to_string())?;
        let mut inner = self.inner.lock().unwrap();
        inner.token = Some(tok);
        inner.token_is_manual = false;
        Ok(())
    }

    pub async fn disconnect(&self) -> Result<(), String> {
        let _gate = self.token_gate.lock().await;
        self.inner.lock().unwrap().pending = None;
        let client_id = self
            .config
            .get()
            .controls
            .spotify_client_id
            .unwrap_or_default();
        self.save_token(SpotifyToken {
            client_id,
            access: String::new(),
            refresh: String::new(),
            expires: 0,
        })?;
        self.new_generation();
        Ok(())
    }

    async fn access(&self, force: bool) -> Result<Option<String>, String> {
        let _gate = self.token_gate.lock().await;
        let controls = self.config.get().controls;
        let client = controls.spotify_client_id.unwrap_or_default();
        let manual = controls.spotify_token.unwrap_or_default();
        let cred_path = self.credential_path();

        let (needs_refresh, cur_refresh, cur_access) = {
            let mut inner = self.inner.lock().unwrap();
            if inner.token.is_none() && cred_path.is_file() {
                if let Ok(text) = std::fs::read_to_string(&cred_path) {
                    if let Ok(parsed) = serde_json::from_str::<SpotifyToken>(&text) {
                        inner.token = Some(parsed);
                        inner.token_is_manual = false;
                    }
                }
            }
            if inner
                .token
                .as_ref()
                .is_some_and(|t| t.client_id != client)
            {
                inner.token = None;
                inner.token_is_manual = false;
            }
            if inner.token_is_manual
                && inner.token.as_ref().is_some_and(|t| t.access != manual)
            {
                inner.token = None;
                inner.token_is_manual = false;
            }
            if inner.token.is_none() && !manual.is_empty() {
                inner.token = Some(SpotifyToken {
                    client_id: client.clone(),
                    access: manual.clone(),
                    refresh: controls.spotify_refresh_token.unwrap_or_default(),
                    expires: 0,
                });
                inner.token_is_manual = true;
            }
            let Some(ref tok) = inner.token else {
                return Ok(None);
            };
            if tok.access.is_empty() && tok.refresh.is_empty() {
                return Ok(None);
            }
            let fresh = !force && (tok.expires == 0 || tok.expires - now_unix_ms() > 60_000);
            if fresh {
                (false, String::new(), Some(tok.access.clone()))
            } else if tok.refresh.is_empty() || client.is_empty() {
                return Ok(None);
            } else {
                (true, tok.refresh.clone(), None)
            }
        };

        if !needs_refresh {
            return Ok(cur_access);
        }
        let refreshed = self
            .token_request(
                &[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", cur_refresh.as_str()),
                    ("client_id", client.as_str()),
                ],
                &client,
                &cur_refresh,
            )
            .await?;
        let acc = refreshed.access.clone();
        self.save_token(refreshed)?;
        Ok(Some(acc))
    }

    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Option<Value>, String> {
        if self.retry_at.load(Ordering::Acquire) > now_unix_ms() {
            return Err("Spotify is rate limited; try again later".to_string());
        }
        for attempt in 0..2 {
            let Some(access) = self.access(attempt > 0).await? else {
                return Err("Connect Spotify in desktop settings".to_string());
            };
            let gen_at = self.generation.load(Ordering::Acquire);
            let url = format!("{}/{}", self.api_base, path);
            let mut req = self.http.request(method.clone(), &url).bearer_auth(access);
            if let Some(ref b) = body {
                req = req.json(b);
            }
            let res = req
                .send()
                .await
                .map_err(|_| "Spotify is unavailable".to_string())?;
            if res.status() == reqwest::StatusCode::UNAUTHORIZED && attempt == 0 {
                continue;
            }
            if res.status().as_u16() == 429 {
                let secs = res
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    .map(|s| s * 1000)
                    .unwrap_or(30_000)
                    .clamp(1000, 300_000);
                let until = now_unix_ms() + secs as i64;
                if self.generation.load(Ordering::Acquire) == gen_at {
                    self.retry_at.store(until, Ordering::Release);
                }
                return Err("Spotify is rate limited; try again later".to_string());
            }
            if !res.status().is_success() {
                return Err(format!(
                    "Spotify returned HTTP {}; check account permissions and the active player",
                    res.status().as_u16()
                ));
            }
            if res.status() == reqwest::StatusCode::NO_CONTENT {
                return Ok(None);
            }
            let text = res.text().await.unwrap_or_default();
            if text.trim().is_empty() {
                return Ok(None);
            }
            let parsed: Value =
                serde_json::from_str(&text).map_err(|_| "Spotify is unavailable".to_string())?;
            return Ok(Some(parsed));
        }
        Err("Reconnect Spotify in desktop settings".to_string())
    }

    fn cached(&self, auth: &(String, String)) -> Option<Value> {
        let guard = self.snapshot.read().unwrap();
        let entry = guard.as_ref()?;
        if &entry.auth == auth
            && entry.generation == self.generation.load(Ordering::Acquire)
            && now_unix_ms() - entry.read_at < 5000
        {
            Some(entry.value.clone())
        } else {
            None
        }
    }

    pub async fn snapshot(&self) -> Value {
        let auth_fast = self.current_auth();
        if let Some(fast) = self.cached(&auth_fast) {
            return fast;
        }
        let _gate = self.read_gate.lock().await;
        for attempt in 0..2 {
            let auth = self.current_auth();
            if let Some(cached) = self.cached(&auth) {
                return cached;
            }
            let gen_at = self.generation.load(Ordering::Acquire);
            let (value, context) = match self.read_player_and_queue().await {
                Ok((val, ctx)) => (val, ctx),
                Err(msg) => (json!({ "connected": false, "error": msg }), None),
            };
            if self.current_auth() == auth && self.generation.load(Ordering::Acquire) == gen_at {
                *self.snapshot.write().unwrap() = Some(SnapshotEntry {
                    value: value.clone(),
                    auth,
                    generation: gen_at,
                    read_at: now_unix_ms(),
                    context,
                });
                return value;
            }
            if attempt > 0 {
                return json!({
                    "connected": false,
                    "error": "The Spotify account changed; try again"
                });
            }
        }
        json!({ "connected": false, "error": "Spotify is unavailable" })
    }

    async fn read_player_and_queue(&self) -> Result<(Value, Option<String>), String> {
        let playing = self
            .request(
                reqwest::Method::GET,
                "me/player/currently-playing?additional_types=track,episode",
                None,
            )
            .await?;
        let queue = self
            .request(
                reqwest::Method::GET,
                "me/player/queue?additional_types=track,episode",
                None,
            )
            .await?;
        let current = playing
            .as_ref()
            .and_then(|p| p.get("item"))
            .and_then(Self::track_of);
        let is_playing = playing
            .as_ref()
            .and_then(|p| p.get("is_playing"))
            .cloned()
            .unwrap_or(Value::Null);
        let q_items: Vec<Value> = queue
            .as_ref()
            .and_then(|q| q.get("queue"))
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .take(30)
                    .filter_map(Self::track_of)
                    .collect()
            })
            .unwrap_or_default();
        let context = Self::context_uri(
            playing
                .as_ref()
                .and_then(|p| p.get("context"))
                .and_then(|c| c.get("uri")),
        );
        let val = json!({
            "connected": true,
            "current": current,
            "playing": is_playing,
            "queue": q_items,
        });
        Ok((val, context))
    }

    pub fn track_of(item: &Value) -> Option<Value> {
        if item.is_null() {
            return None;
        }
        let artist = if let Some(artists) = item.get("artists").and_then(|v| v.as_array()) {
            artists
                .iter()
                .filter_map(|a| a.get("name").and_then(|v| v.as_str()))
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(", ")
        } else {
            item.get("show")
                .and_then(|s| s.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        };

        let images = item
            .get("album")
            .and_then(|a| a.get("images"))
            .or_else(|| item.get("images"))
            .and_then(|v| v.as_array());
        let cover = images.and_then(|arr| {
            let mut picks: Vec<(&str, i64)> = arr
                .iter()
                .filter_map(|i| {
                    let url = i.get("url").and_then(|v| v.as_str())?;
                    if !Self::cover_url(url) {
                        return None;
                    }
                    let w = i.get("width").and_then(|v| v.as_i64()).unwrap_or(0);
                    Some((url, w))
                })
                .collect();
            picks.sort_by_key(|(_, w)| if *w >= 64 { *w } else { i64::MAX });
            picks.first().map(|(u, _)| (*u).to_string())
        });

        Some(json!({
            "id": item.get("uri").cloned().unwrap_or(Value::Null),
            "name": item.get("name").cloned().unwrap_or(Value::Null),
            "artist": artist,
            "image": cover,
        }))
    }

    pub fn cover_url(url: &str) -> bool {
        url.len() <= 200 && COVER_URL_RE.is_match(url)
    }

    pub fn context_uri(uri: Option<&Value>) -> Option<String> {
        let s = uri?.as_str()?;
        (Self::playback_uri(s)
            && (s.starts_with("spotify:playlist:") || s.starts_with("spotify:album:")))
        .then(|| s.to_string())
    }

    pub fn playback_uri(value: &str) -> bool {
        PLAYBACK_URI_RE.is_match(value)
    }

    fn device_query(&self) -> String {
        match self.config.get().controls.spotify_device {
            Some(ref id) if !id.is_empty() => format!("?device_id={}", enc(id)),
            _ => String::new(),
        }
    }

    pub async fn act(&self, action: &str, id: Option<&str>) -> DeckResult {
        let res = self.act_inner(action, id).await;
        *self.snapshot.write().unwrap() = None;
        res
    }

    async fn act_inner(&self, action: &str, id: Option<&str>) -> DeckResult {
        match action {
            "favorite" => {
                let state = self.snapshot().await;
                let uri = state
                    .get("current")
                    .and_then(|c| c.get("id"))
                    .and_then(|v| v.as_str());
                let Some(u) = uri.filter(|u| Self::playback_uri(u)) else {
                    return DeckResult::err("No Spotify item is playing");
                };
                if let Err(e) = self
                    .request(
                        reqwest::Method::PUT,
                        &format!("me/library?uris={}", enc(u)),
                        None,
                    )
                    .await
                {
                    return DeckResult::err(e);
                }
                DeckResult::ok()
            }
            "play-queued" => {
                let state = self.snapshot().await;
                let Some(item_id) = id.filter(|s| Self::playback_uri(s)) else {
                    return DeckResult::err("That queue item is no longer available");
                };
                let in_queue = state
                    .get("queue")
                    .and_then(|v| v.as_array())
                    .is_some_and(|arr| {
                        arr.iter()
                            .any(|t| t.get("id").and_then(|v| v.as_str()) == Some(item_id))
                    });
                if !in_queue {
                    return DeckResult::err("That queue item is no longer available");
                }
                let context_match = {
                    let guard = self.snapshot.read().unwrap();
                    guard.as_ref().and_then(|e| {
                        (e.value == state)
                            .then(|| e.context.clone())
                            .flatten()
                    })
                };
                let dq = self.device_query();
                let mut played = false;
                if let Some(ctx) = context_match {
                    if item_id.starts_with("spotify:track:") {
                        if self
                            .request(
                                reqwest::Method::PUT,
                                &format!("me/player/play{}", dq),
                                Some(json!({ "context_uri": ctx, "offset": { "uri": item_id } })),
                            )
                            .await
                            .is_ok()
                        {
                            played = self.playing(item_id).await.unwrap_or(false);
                        }
                    }
                }
                if !played {
                    if let Err(e) = self
                        .request(
                            reqwest::Method::PUT,
                            &format!("me/player/play{}", dq),
                            Some(json!({ "uris": [item_id] })),
                        )
                        .await
                    {
                        return DeckResult::err(e);
                    }
                }
                DeckResult::ok()
            }
            "playlist" => {
                let Some(target_id) = id else {
                    return DeckResult::err("Configure a Spotify playlist URI on the computer");
                };
                let actions = self.config.get().controls.actions;
                let Some(cfg_act) = actions
                    .into_iter()
                    .find(|a| a.id == target_id && a.kind == "playlist")
                else {
                    return DeckResult::err("Configure a Spotify playlist URI on the computer");
                };
                if !cfg_act.enabled {
                    return DeckResult::err("Control is disabled");
                }
                if !Self::playback_uri(&cfg_act.target) {
                    return DeckResult::err("Configure a Spotify playlist URI on the computer");
                }
                let body = if cfg_act.target.starts_with("spotify:track:")
                    || cfg_act.target.starts_with("spotify:episode:")
                {
                    json!({ "uris": [cfg_act.target] })
                } else {
                    json!({ "context_uri": cfg_act.target })
                };
                if let Err(e) = self
                    .request(
                        reqwest::Method::PUT,
                        &format!("me/player/play{}", self.device_query()),
                        Some(body),
                    )
                    .await
                {
                    return DeckResult::err(e);
                }
                DeckResult::ok()
            }
            _ => DeckResult::err("Unknown Spotify control"),
        }
    }

    async fn playing(&self, id: &str) -> Result<bool, String> {
        for _ in 0..4 {
            tokio::time::sleep(self.play_check_delay).await;
            let now = self
                .request(
                    reqwest::Method::GET,
                    "me/player/currently-playing?additional_types=track,episode",
                    None,
                )
                .await?;
            if let Some(item) = now.as_ref().and_then(|n| n.get("item")) {
                let u = item.get("uri").and_then(|v| v.as_str());
                let linked = item
                    .get("linked_from")
                    .and_then(|l| l.get("uri"))
                    .and_then(|v| v.as_str());
                if u == Some(id) || linked == Some(id) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_and_uri_validation_and_track_projection() {
        let dir = std::env::temp_dir().join(format!("pb_spotify_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.json");
        std::fs::write(&cfg_path, r#"{"controls":{"spotifyClientId":"myclient"}}"#).unwrap();
        let sp = SpotifyControl::new(ConfigStore::new(cfg_path), 8765);

        let url = sp.begin().unwrap();
        assert!(url.contains("client_id=myclient"));
        let state = url
            .split("state=")
            .nth(1)
            .unwrap()
            .split('&')
            .next()
            .unwrap();
        assert!(sp.has_pending_state(Some(state)));
        assert!(!sp.has_pending_state(Some("wrong")));

        assert!(SpotifyControl::cover_url(
            "https://i.scdn.co/image/ab67616d0000b273"
        ));
        assert!(!SpotifyControl::cover_url("https://evil.com/img.jpg"));
        assert!(SpotifyControl::playback_uri(
            "spotify:track:4iV5W9uYEdYUVa79Axb7Rh"
        ));
        assert!(!SpotifyControl::playback_uri("spotify:user:someone"));

        let track = SpotifyControl::track_of(&json!({
            "uri": "spotify:track:4iV5W9uYEdYUVa79Axb7Rh",
            "name": "Song",
            "artists": [{"name": "A"}, {"name": "B"}],
            "album": {
                "images": [
                    {"url": "https://i.scdn.co/image/big", "width": 640},
                    {"url": "https://i.scdn.co/image/small", "width": 64},
                    {"url": "https://i.scdn.co/image/tiny", "width": 32}
                ]
            }
        }))
        .unwrap();
        assert_eq!(track["artist"], "A, B");
        assert_eq!(track["image"], "https://i.scdn.co/image/small");

        let _ = std::fs::remove_dir_all(&dir);
    }
}

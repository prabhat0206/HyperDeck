use hyperdeck_core::config::{AgentConfig, ConfigStore};
use hyperdeck_core::paths::now_unix_ms;
use hyperdeck_core::traits::DeckResult;
use rand::RngCore;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;
use url::Url;

pub const DEFAULT_PLAYER_URL: &str = "http://127.0.0.1:32500";
const NOT_CONFIGURED: &str = "Connect Plex in desktop settings";
const PLAYER_DOWN: &str = "Start Caldera Amp (or another Plex player) on this computer";
const SERVER_DOWN: &str = "The Plex server is unavailable";
const UNREADABLE: &str = "Plex sent an answer that could not be read";
const NO_WIDGET: &str = "Add a Plex widget to an enabled page";
const NO_PLAYLIST_WIDGET: &str = "Add a Plex playlists widget to an enabled page";
const SETTINGS_CHANGED: &str = "The Plex settings changed; try again";
const MAX_BODY: usize = 1_000_000;

static METADATA_KEY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A/library/metadata/\d{1,12}\z").unwrap());
static TIMELINE_TAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<Timeline\b([^>]*)>").unwrap());
static XML_ATTR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"([A-Za-z_:][A-Za-z0-9._:-]*)\s*=\s*(?:"([^"]*)"|'([^']*)')"#).unwrap());

static CLIENT_ID: LazyLock<String> = LazyLock::new(|| {
    let mut b = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut b);
    let mut out = String::with_capacity(32);
    for x in b {
        out.push_str(&format!("{:02x}", x));
    }
    out
});

#[derive(Debug, Clone, PartialEq, Eq)]
struct PlexSettings {
    url: String,
    token: String,
    player: String,
}

#[derive(Clone)]
struct PlexEntry {
    value: Value,
    settings: PlexSettings,
    keys: HashMap<String, String>,
    read_at: i64,
    transient: bool,
}

struct PlexItem {
    id: String,
    key: String,
    name: String,
    artist: String,
}

#[derive(Debug)]
pub struct PlexErr {
    message: String,
    transient: bool,
}

impl PlexErr {
    fn permanent(m: impl Into<String>) -> Self {
        Self {
            message: m.into(),
            transient: false,
        }
    }
    fn transient(m: impl Into<String>) -> Self {
        Self {
            message: m.into(),
            transient: true,
        }
    }
}

pub struct PlexControl {
    config: ConfigStore,
    http: reqwest::Client,
    read_gate: AsyncMutex<()>,
    snapshot: RwLock<Option<PlexEntry>>,
    good: RwLock<Option<PlexEntry>>,
    identity: Mutex<Option<(String, String)>>,
    command: AtomicI64,
    stall: Duration,
}

impl PlexControl {
    pub fn new(config: ConfigStore) -> Arc<Self> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(format!("HyperDeck/{}", hyperdeck_core::paths::VERSION))
            .build()
            .expect("plex http client");
        Arc::new(Self {
            config,
            http,
            read_gate: AsyncMutex::new(()),
            snapshot: RwLock::new(None),
            good: RwLock::new(None),
            identity: Mutex::new(None),
            command: AtomicI64::new(0),
            stall: Duration::from_secs(8),
        })
    }

    pub fn shown(cfg: &AgentConfig) -> bool {
        cfg.widgets(true)
            .into_iter()
            .any(|w| matches!(w.widget_type.as_str(), "plex-queue" | "plex-playlists"))
    }

    pub fn playlist_shown(cfg: &AgentConfig, id: Option<&str>) -> bool {
        cfg.widgets(true)
            .into_iter()
            .filter(|w| w.widget_type == "plex-playlists")
            .any(|w| {
                let Some(Value::Array(ids)) = w.opt("ids") else {
                    return true;
                };
                if ids.is_empty() {
                    return true;
                }
                ids.iter().any(|e| e.as_str() == id)
            })
    }

    pub fn normalize_url(value: Option<&str>) -> Option<String> {
        let text = value.unwrap_or("").trim().trim_end_matches('/');
        if text.is_empty()
            || text.len() > 2048
            || text.chars().any(|c| c <= ' ' || c == '?' || c == '#')
        {
            return None;
        }
        let u = Url::parse(text).ok()?;
        if (u.scheme() == "http" || u.scheme() == "https")
            && u.username().is_empty()
            && u.password().is_none()
            && u.host_str().is_some_and(|h| !h.is_empty())
        {
            Some(text.to_string())
        } else {
            None
        }
    }

    fn current(&self) -> PlexSettings {
        let c = self.config.get().controls;
        let tok: String = c
            .plex_token
            .unwrap_or_default()
            .chars()
            .filter(|ch| !ch.is_control())
            .collect::<String>()
            .trim()
            .to_string();
        PlexSettings {
            url: Self::normalize_url(c.plex_url.as_deref()).unwrap_or_default(),
            token: tok,
            player: Self::normalize_url(c.plex_player_url.as_deref())
                .unwrap_or_else(|| DEFAULT_PLAYER_URL.to_string()),
        }
    }

    fn digits(v: Option<&str>) -> bool {
        v.is_some_and(|s| !s.is_empty() && s.len() <= 12 && s.bytes().all(|b| b.is_ascii_digit()))
    }

    fn next_command(&self) -> i64 {
        self.command.fetch_add(1, Ordering::AcqRel) + 1
    }

    async fn send(
        &self,
        method: reqwest::Method,
        url: &str,
        server: bool,
        token: Option<&str>,
    ) -> Result<(bool, String), PlexErr> {
        let mut req = self
            .http
            .request(method, url)
            .header("X-Plex-Client-Identifier", CLIENT_ID.as_str())
            .header("X-Plex-Product", "HyperDeck");
        if server {
            req = req.header("Accept", "application/json");
            if let Some(t) = token {
                req = req.header("X-Plex-Token", t);
            }
        }
        let fut = async {
            let res = req.send().await.map_err(|e| {
                let msg = e.to_string().to_ascii_lowercase();
                if server && (msg.contains("certificate") || msg.contains("tls") || msg.contains("ssl")) {
                    PlexErr::permanent("The Plex server certificate is not trusted")
                } else {
                    PlexErr::transient(if server { SERVER_DOWN } else { PLAYER_DOWN })
                }
            })?;
            let status = res.status().as_u16();
            if server && (status == 401 || status == 403) {
                return Err(PlexErr::permanent("Check the Plex token in desktop settings"));
            }
            if !res.status().is_success() {
                if server {
                    let transient = (300..400).contains(&status) || status >= 500;
                    return Err(PlexErr {
                        message: SERVER_DOWN.to_string(),
                        transient,
                    });
                }
                return Ok((false, String::new()));
            }
            if res.content_length().is_some_and(|n| n > MAX_BODY as u64) {
                return Err(PlexErr::permanent(UNREADABLE));
            }
            let mut res = res;
            let mut buf = Vec::new();
            while let Some(chunk) = res
                .chunk()
                .await
                .map_err(|_| PlexErr::transient(if server { SERVER_DOWN } else { PLAYER_DOWN }))?
            {
                if buf.len() + chunk.len() > MAX_BODY {
                    return Err(PlexErr::permanent(UNREADABLE));
                }
                buf.extend_from_slice(&chunk);
            }
            Ok((true, String::from_utf8_lossy(&buf).into_owned()))
        };
        tokio::time::timeout(self.stall, fut)
            .await
            .map_err(|_| PlexErr::transient(if server { SERVER_DOWN } else { PLAYER_DOWN }))?
    }

    fn container(body: &str) -> Result<Map<String, Value>, PlexErr> {
        let val: Value = serde_json::from_str(body).map_err(|_| PlexErr::permanent(UNREADABLE))?;
        val.get("MediaContainer")
            .and_then(|v| v.as_object())
            .cloned()
            .ok_or_else(|| PlexErr::permanent(UNREADABLE))
    }

    fn items(container: &Map<String, Value>) -> Result<Vec<Map<String, Value>>, PlexErr> {
        let Some(meta) = container.get("Metadata") else {
            return Ok(Vec::new());
        };
        let arr = meta
            .as_array()
            .ok_or_else(|| PlexErr::permanent(UNREADABLE))?;
        let mut out = Vec::with_capacity(arr.len());
        for node in arr {
            let obj = node
                .as_object()
                .ok_or_else(|| PlexErr::permanent(UNREADABLE))?;
            out.push(obj.clone());
        }
        Ok(out)
    }

    async fn identity(&self, s: &PlexSettings, fresh: bool) -> Result<String, PlexErr> {
        if !fresh {
            if let Some((ref u, ref mid)) = *self.identity.lock().unwrap() {
                if u == &s.url {
                    return Ok(mid.clone());
                }
            }
        }
        let (_, body) = self
            .send(
                reqwest::Method::GET,
                &format!("{}/identity", s.url),
                true,
                Some(&s.token),
            )
            .await?;
        let cont = Self::container(&body)?;
        let id = scalar_str(cont.get("machineIdentifier"))
            .filter(|x| !x.is_empty() && x.len() <= 128)
            .ok_or_else(|| PlexErr::permanent(UNREADABLE))?;
        *self.identity.lock().unwrap() = Some((s.url.clone(), id.clone()));
        Ok(id)
    }

    async fn timeline(&self, s: &PlexSettings) -> Result<Option<HashMap<String, String>>, PlexErr> {
        let url = format!(
            "{}/player/timeline/poll?wait=0&commandID={}",
            s.player,
            self.next_command()
        );
        let (ok, body) = self.send(reqwest::Method::GET, &url, false, None).await?;
        if !ok {
            return Err(PlexErr::transient(PLAYER_DOWN));
        }
        Self::parse_music_timeline(&body)
    }

    pub fn parse_music_timeline(xml: &str) -> Result<Option<HashMap<String, String>>, PlexErr> {
        let low = xml.to_ascii_lowercase();
        if low.contains("<!doctype") || low.contains("<!entity") {
            return Err(PlexErr::permanent(UNREADABLE));
        }
        if !low.contains("<mediacontainer") && !low.contains("<timeline") {
            return Err(PlexErr::permanent(UNREADABLE));
        }
        for caps in TIMELINE_TAG_RE.captures_iter(xml) {
            let attrs_raw = &caps[1];
            let mut attrs = HashMap::new();
            for acap in XML_ATTR_RE.captures_iter(attrs_raw) {
                let k = acap[1].to_string();
                let v = acap
                    .get(2)
                    .or_else(|| acap.get(3))
                    .map(|m| decode_xml_entities(m.as_str()))
                    .unwrap_or_default();
                attrs.insert(k, v);
            }
            if attrs.get("type").map(String::as_str) == Some("music") {
                return Ok(Some(attrs));
            }
        }
        Ok(None)
    }

    fn track_val(item: &PlexItem) -> Value {
        json!({ "id": item.id, "name": item.name, "artist": item.artist })
    }

    fn idle_val(playing: bool, error: Option<&str>) -> Value {
        let mut obj = json!({
            "connected": true,
            "playing": playing,
            "current": Value::Null,
            "queue": [],
        });
        if let Some(e) = error {
            obj.as_object_mut()
                .unwrap()
                .insert("error".to_string(), Value::String(e.to_string()));
        }
        obj
    }

    async fn read(&self, s: &PlexSettings) -> PlexEntry {
        let mut keys = HashMap::new();
        match self.read_inner(s, &mut keys).await {
            Ok(val) => PlexEntry {
                value: val,
                settings: s.clone(),
                keys,
                read_at: now_unix_ms(),
                transient: false,
            },
            Err(err) => PlexEntry {
                value: json!({ "connected": false, "error": err.message }),
                settings: s.clone(),
                keys: HashMap::new(),
                read_at: now_unix_ms(),
                transient: err.transient,
            },
        }
    }

    async fn read_inner(
        &self,
        s: &PlexSettings,
        keys: &mut HashMap<String, String>,
    ) -> Result<Value, PlexErr> {
        if s.url.is_empty() || s.token.is_empty() {
            return Err(PlexErr::permanent(NOT_CONFIGURED));
        }
        let tl = self.timeline(s).await?;
        let state = tl.as_ref().and_then(|t| t.get("state")).map(String::as_str);
        let active = tl.is_some() && matches!(state, Some("playing" | "paused" | "buffering"));
        let machine = self.identity(s, !active).await?;
        let playing = state == Some("playing");

        let Some(tl_map) = tl.as_ref().filter(|_| active) else {
            return Ok(Self::idle_val(false, None));
        };
        if tl_map.get("machineIdentifier").map(String::as_str) != Some(&machine) {
            return Ok(Self::idle_val(
                playing,
                Some("The player is playing from another Plex server"),
            ));
        }
        let queue_id = tl_map.get("playQueueID").map(String::as_str);
        let Some(qid) = queue_id.filter(|d| Self::digits(Some(d))) else {
            return Ok(Self::idle_val(playing, None));
        };

        let (_, body) = self
            .send(
                reqwest::Method::GET,
                &format!("{}/playQueues/{}", s.url, qid),
                true,
                Some(&s.token),
            )
            .await?;
        let cont = Self::container(&body)?;
        let mut items = Vec::new();
        for node in Self::items(&cont)? {
            let id = scalar_str(node.get("playQueueItemID"));
            let key = scalar_str(node.get("key"));
            let (Some(id), Some(key)) = (id, key) else {
                continue;
            };
            if !Self::digits(Some(&id)) || !METADATA_KEY_RE.is_match(&key) {
                continue;
            }
            let name = cap(&scalar_str(node.get("title")).unwrap_or_default(), 200);
            let artist = cap(
                &scalar_str(node.get("grandparentTitle"))
                    .or_else(|| scalar_str(node.get("originalTitle")))
                    .unwrap_or_default(),
                200,
            );
            items.push(PlexItem {
                id,
                key,
                name,
                artist,
            });
        }
        let cur_pq_id = tl_map.get("playQueueItemID").map(String::as_str);
        let at = items
            .iter()
            .position(|i| Some(i.id.as_str()) == cur_pq_id);
        let queue: Vec<&PlexItem> = match at {
            Some(idx) => items.iter().skip(idx + 1).take(30).collect(),
            None => Vec::new(),
        };
        for item in &queue {
            keys.insert(item.id.clone(), item.key.clone());
        }
        let current = at.map(|idx| Self::track_val(&items[idx])).unwrap_or(Value::Null);
        let q_json: Vec<Value> = queue.into_iter().map(Self::track_val).collect();
        Ok(json!({
            "connected": true,
            "playing": playing,
            "current": current,
            "queue": q_json,
        }))
    }

    fn cached(&self, s: &PlexSettings) -> Option<PlexEntry> {
        let guard = self.snapshot.read().unwrap();
        let e = guard.as_ref()?;
        (e.settings == *s && now_unix_ms() - e.read_at < 5000).then(|| e.clone())
    }

    fn keep(&self, entry: PlexEntry) -> PlexEntry {
        if entry.value.get("connected") == Some(&Value::Bool(true)) {
            *self.good.write().unwrap() = Some(entry.clone());
            return entry;
        }
        if !entry.transient {
            *self.good.write().unwrap() = None;
            return entry;
        }
        let good = self.good.read().unwrap().clone();
        if let Some(g) = good {
            if g.settings == entry.settings && entry.read_at - g.read_at < 60_000 {
                return PlexEntry {
                    value: g.value,
                    settings: g.settings,
                    keys: g.keys,
                    read_at: entry.read_at,
                    transient: false,
                };
            }
        }
        entry
    }

    async fn latest(&self) -> PlexEntry {
        if let Some(fast) = self.cached(&self.current()) {
            return fast;
        }
        let _gate = self.read_gate.lock().await;
        for attempt in 0..2 {
            let s = self.current();
            if let Some(c) = self.cached(&s) {
                return c;
            }
            let entry = self.read(&s).await;
            if self.current() == s {
                let kept = self.keep(entry);
                *self.snapshot.write().unwrap() = Some(kept.clone());
                return kept;
            }
            if attempt > 0 {
                return PlexEntry {
                    value: json!({ "connected": false, "error": SETTINGS_CHANGED }),
                    settings: s,
                    keys: HashMap::new(),
                    read_at: now_unix_ms(),
                    transient: false,
                };
            }
        }
        unreachable!()
    }

    pub async fn snapshot(&self) -> Value {
        if !Self::shown(&self.config.get()) {
            return json!({ "connected": false, "error": NO_WIDGET });
        }
        self.latest().await.value
    }

    pub async fn check(&self) -> Value {
        self.latest().await.value
    }

    pub async fn playlists(&self) -> Value {
        let s = self.current();
        if s.url.is_empty() || s.token.is_empty() {
            return Value::Array(Vec::new());
        }
        match self.playlists_inner(&s).await {
            Ok(arr) => Value::Array(arr),
            Err(e) => json!({ "error": e.message }),
        }
    }

    async fn playlists_inner(&self, s: &PlexSettings) -> Result<Vec<Value>, PlexErr> {
        let (_, body) = self
            .send(
                reqwest::Method::GET,
                &format!("{}/playlists?playlistType=audio", s.url),
                true,
                Some(&s.token),
            )
            .await?;
        let cont = Self::container(&body)?;
        let mut out = Vec::new();
        for node in Self::items(&cont)? {
            let id = scalar_str(node.get("ratingKey"));
            if let Some(rid) = id.filter(|x| Self::digits(Some(x))) {
                let name = cap(&scalar_str(node.get("title")).unwrap_or_default(), 200);
                out.push(json!({ "id": rid, "name": name }));
                if out.len() >= 500 {
                    break;
                }
            }
        }
        Ok(out)
    }

    pub async fn act(&self, action: &str, id: Option<&str>) -> DeckResult {
        let res = self.act_inner(action, id).await;
        *self.snapshot.write().unwrap() = None;
        res
    }

    async fn act_inner(&self, action: &str, id: Option<&str>) -> DeckResult {
        let s = self.current();
        let cfg = self.config.get();
        if action == "play-queued" && !Self::shown(&cfg) {
            return DeckResult::err(NO_WIDGET);
        }
        if action == "playlist" && !Self::playlist_shown(&cfg, id) {
            return DeckResult::err(NO_PLAYLIST_WIDGET);
        }

        match action {
            "play-queued" => {
                let Some(item_id) = id.filter(|x| Self::digits(Some(x))) else {
                    return DeckResult::err("That queue item is no longer available");
                };
                let entry = self.latest().await;
                if entry.value.get("connected") != Some(&Value::Bool(true)) {
                    let msg = entry
                        .value
                        .get("error")
                        .and_then(|v| v.as_str())
                        .unwrap_or(SERVER_DOWN);
                    return DeckResult::err(msg);
                }
                if entry.settings != s {
                    return DeckResult::err(SETTINGS_CHANGED);
                }
                let Some(key) = entry.keys.get(item_id) else {
                    return DeckResult::err("That queue item is no longer available");
                };
                self.command(
                    &s,
                    &format!(
                        "skipTo?type=music&key={}&playQueueItemID={}",
                        enc(key),
                        item_id
                    ),
                )
                .await
            }
            "playlist" => {
                let Some(pid) = id else {
                    return DeckResult::err("Choose a Plex playlist in desktop settings");
                };
                let Some(configured) = cfg
                    .controls
                    .actions
                    .into_iter()
                    .find(|a| a.id == pid && a.kind == "plex-playlist")
                else {
                    return DeckResult::err("Choose a Plex playlist in desktop settings");
                };
                if !configured.enabled {
                    return DeckResult::err("Control is disabled");
                }
                if !Self::digits(Some(&configured.target)) {
                    return DeckResult::err("Choose a Plex playlist in desktop settings");
                }
                if s.url.is_empty() || s.token.is_empty() {
                    return DeckResult::err(NOT_CONFIGURED);
                }
                let machine = match self.identity(&s, false).await {
                    Ok(m) => m,
                    Err(e) => return DeckResult::err(e.message),
                };
                if self.current() != s {
                    return DeckResult::err(SETTINGS_CHANGED);
                }
                let (_, body) = match self
                    .send(
                        reqwest::Method::POST,
                        &format!(
                            "{}/playQueues?type=audio&playlistID={}&shuffle=0&continuous=0&repeat=0",
                            s.url, configured.target
                        ),
                        true,
                        Some(&s.token),
                    )
                    .await
                {
                    Ok(r) => r,
                    Err(e) => return DeckResult::err(e.message),
                };
                let cont = match Self::container(&body) {
                    Ok(c) => c,
                    Err(e) => return DeckResult::err(e.message),
                };
                let queue_id = scalar_str(cont.get("playQueueID"));
                let selected = scalar_str(cont.get("playQueueSelectedMetadataItemID"));
                let first_key = Self::items(&cont)
                    .ok()
                    .and_then(|list| list.into_iter().next())
                    .and_then(|obj| scalar_str(obj.get("key")));
                let key = match selected.filter(|x| Self::digits(Some(x))) {
                    Some(sel) => Some(format!("/library/metadata/{}", sel)),
                    None => first_key,
                };
                let (Some(qid), Some(k)) = (
                    queue_id.filter(|x| Self::digits(Some(x))),
                    key.filter(|x| METADATA_KEY_RE.is_match(x)),
                ) else {
                    return DeckResult::err(UNREADABLE);
                };
                if self.current() != s {
                    return DeckResult::err(SETTINGS_CHANGED);
                }
                let Ok(srv_url) = Url::parse(&s.url) else {
                    return DeckResult::err(UNREADABLE);
                };
                let host = srv_url.host_str().unwrap_or("");
                let port = srv_url.port_or_known_default().unwrap_or(32400);
                let pq = format!(
                    "playMedia?type=music&machineIdentifier={}&protocol={}&address={}&port={}&key={}&containerKey={}&offset=0",
                    enc(&machine),
                    srv_url.scheme(),
                    enc(host),
                    port,
                    enc(&k),
                    enc(&format!("/playQueues/{}?own=1", qid))
                );
                self.command(&s, &pq).await
            }
            _ => DeckResult::err("Unknown Plex control"),
        }
    }

    async fn command(&self, s: &PlexSettings, path_and_query: &str) -> DeckResult {
        let url = format!(
            "{}/player/playback/{}&commandID={}",
            s.player,
            path_and_query,
            self.next_command()
        );
        match self.send(reqwest::Method::GET, &url, false, None).await {
            Ok((true, _)) => DeckResult::ok(),
            Ok((false, _)) => DeckResult::err("The Plex player refused the command"),
            Err(e) => DeckResult::err(e.message),
        }
    }
}

fn scalar_str(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn cap(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((idx, _)) => s[..idx].to_string(),
        None => s.to_string(),
    }
}

fn decode_xml_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_url_and_timeline_xml_parsing() {
        assert_eq!(
            PlexControl::normalize_url(Some("http://127.0.0.1:32400/")),
            Some("http://127.0.0.1:32400".to_string())
        );
        assert_eq!(
            PlexControl::normalize_url(Some("http://user:pass@127.0.0.1:32400")),
            None
        );
        assert_eq!(
            PlexControl::normalize_url(Some("http://127.0.0.1:32400?foo=bar")),
            None
        );

        let xml = r#"<MediaContainer commandID="1"><Timeline type="video" state="stopped"/><Timeline type="music" state="playing" playQueueID="42" playQueueItemID="99" machineIdentifier="abc-123"/></MediaContainer>"#;
        let tl = PlexControl::parse_music_timeline(xml).unwrap().unwrap();
        assert_eq!(tl.get("state").map(String::as_str), Some("playing"));
        assert_eq!(tl.get("playQueueID").map(String::as_str), Some("42"));

        let dtd = r#"<!DOCTYPE foo><MediaContainer/>"#;
        assert!(PlexControl::parse_music_timeline(dtd).is_err());
    }
}

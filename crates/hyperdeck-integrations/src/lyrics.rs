use chrono::DateTime;
use hyperdeck_core::config::ConfigStore;
use hyperdeck_core::helpers::find_panel_widget;
use hyperdeck_core::traits::MediaSnapshot;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

pub const LRCLIB_HOST: &str = "https://lrclib.net";
pub const CACHE_SIZE: usize = 100;
pub const FIRST_BACKOFF_MS: i64 = 60_000;
pub const MAX_BACKOFF_MS: i64 = 30 * 60_000;
const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;

static EXTRAS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\s*[\(\[](?:official|lyric|lyrics|audio|video|hd|hq|4k|visualizer|visualiser|music video|clip officiel|videoclip|mv)[^\)\]]*[\)\]]",
    )
    .unwrap()
});
static TRAILING_GROUP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\s*(?:\([^()]*\)|\[[^\[\]]*\]|（[^（）]*）|【[^【】]*】)\s*$").unwrap()
});
static SPACES_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LyricsResult {
    pub status: String,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub synced: Option<String>,
    pub plain: Option<String>,
    pub instrumental: bool,
}

impl LyricsResult {
    pub fn status(s: &str) -> Self {
        Self {
            status: s.to_string(),
            title: None,
            artist: None,
            synced: None,
            plain: None,
            instrumental: false,
        }
    }
}

struct LyricsState {
    cache: HashMap<String, (LyricsResult, i64)>,
    pending: HashMap<String, broadcast::Sender<LyricsResult>>,
    failures: u32,
    quiet_until: i64,
}

impl Default for LyricsState {
    fn default() -> Self {
        Self {
            cache: HashMap::new(),
            pending: HashMap::new(),
            failures: 0,
            quiet_until: 0,
        }
    }
}

pub struct LyricsService {
    config: ConfigStore,
    http: reqwest::Client,
    host: String,
    clock_override_ms: Option<Arc<AtomicI64>>,
    state: Arc<Mutex<LyricsState>>,
}

impl LyricsService {
    pub fn new(config: ConfigStore) -> Arc<Self> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .user_agent(format!(
                "HyperDeck/{} (+https://github.com/prabhat0206/HyperDeck)",
                hyperdeck_core::paths::VERSION
            ))
            .build()
            .expect("lyrics http client");
        Arc::new(Self {
            config,
            http,
            host: LRCLIB_HOST.to_string(),
            clock_override_ms: None,
            state: Arc::new(Mutex::new(LyricsState::default())),
        })
    }

    pub fn with_host_and_clock(
        config: ConfigStore,
        host: String,
        clock_ms: Option<Arc<AtomicI64>>,
    ) -> Arc<Self> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .user_agent(format!(
                "HyperDeck/{} (+https://github.com/prabhat0206/HyperDeck)",
                hyperdeck_core::paths::VERSION
            ))
            .build()
            .expect("lyrics http client");
        Arc::new(Self {
            config,
            http,
            host,
            clock_override_ms: clock_ms,
            state: Arc::new(Mutex::new(LyricsState::default())),
        })
    }

    fn now_ms(&self) -> i64 {
        match &self.clock_override_ms {
            Some(c) => c.load(Ordering::Acquire),
            None => mono_ms(),
        }
    }

    pub fn wanted(&self, device_id: Option<&str>, widget: Option<&str>) -> bool {
        let cfg = self.config.get();
        find_panel_widget(&cfg, device_id, widget, "lyrics")
            .is_some_and(|w| w.opt_bool("lookup") == Some(true))
    }

    pub fn cached_songs(&self) -> usize {
        self.state.lock().unwrap().cache.len()
    }

    pub async fn for_track(
        self: &Arc<Self>,
        media: Option<&MediaSnapshot>,
        device_id: Option<&str>,
        widget: Option<&str>,
    ) -> LyricsResult {
        if !self.wanted(device_id, widget) {
            return LyricsResult::status("off");
        }
        let Some(media) = media.filter(|m| !m.title.trim().is_empty()) else {
            return LyricsResult::status("idle");
        };

        let album = media.album.trim().to_string();
        let mut raw_artist = media.artist.as_str();
        let mut combined: Option<String> = None;
        let split_storage: Option<(String, String)>;
        let mut used_album = album.clone();
        if used_album.is_empty() {
            if let Some(split) = Self::split_artist_album(raw_artist.trim()) {
                combined = Some(raw_artist.trim().to_string());
                split_storage = Some(split);
                let (a, al) = split_storage.as_ref().unwrap();
                raw_artist = a.as_str();
                used_album = al.clone();
            }
        }

        let (title, artist) = Self::clean_query(&media.title, Some(raw_artist));
        if title.is_empty() {
            return LyricsResult::status("idle");
        }
        let seconds = if media.dur_ms > 0 {
            (media.dur_ms as f64 / 1000.0).round() as i32
        } else {
            0
        };
        let key = Self::key_of(&title, &artist, &used_album, seconds, combined.as_deref());

        let rx = {
            let mut st = self.state.lock().unwrap();
            let now = self.now_ms();
            Self::prune_locked(&mut st, now);
            if let Some((hit, until)) = st.cache.get(&key) {
                if *until > now {
                    let mut r = hit.clone();
                    r.title = Some(title);
                    r.artist = Some(artist);
                    return r;
                }
            }
            if let Some(tx) = st.pending.get(&key) {
                tx.subscribe()
            } else {
                let (tx, rx) = broadcast::channel(1);
                st.pending.insert(key.clone(), tx.clone());
                let svc = self.clone();
                let t2 = title.clone();
                let a2 = artist.clone();
                let al2 = used_album.clone();
                let c2 = combined.clone();
                let k2 = key.clone();
                tokio::spawn(async move {
                    let res = svc.look_up(&t2, &a2, &al2, seconds, c2.as_deref()).await;
                    let _ = tx.send(res);
                    let mut st = svc.state.lock().unwrap();
                    if st
                        .pending
                        .get(&k2)
                        .is_some_and(|cur| cur.same_channel(&tx))
                    {
                        st.pending.remove(&k2);
                    }
                });
                rx
            }
        };

        let mut rx = rx;
        let mut res = match rx.recv().await {
            Ok(r) => r,
            Err(_) => LyricsResult::status("error"),
        };
        res.title = Some(title);
        res.artist = Some(artist);
        res
    }

    async fn look_up(
        &self,
        title: &str,
        artist: &str,
        album: &str,
        seconds: i32,
        combined: Option<&str>,
    ) -> LyricsResult {
        if let Some(quiet) = self.paused_for() {
            return self.remember(
                title,
                artist,
                album,
                seconds,
                LyricsResult::status("error"),
                quiet,
                combined,
            );
        }

        let (result, keep) = match self.fetch(title, artist, album, seconds, combined).await {
            Ok(res) => {
                let k = match res.status.as_str() {
                    "ok" => 6 * 3600 * 1000,
                    "off" => 0,
                    _ => 30 * 60 * 1000,
                };
                self.state.lock().unwrap().failures = 0;
                (res, k)
            }
            Err(FetchErr::Paused(left)) => (LyricsResult::status("error"), left),
            Err(FetchErr::Failed { msg, retry_after }) => {
                tracing::warn!("lyrics: LRCLIB lookup failed: {}", msg);
                let mut st = self.state.lock().unwrap();
                st.failures = (st.failures + 1).min(16);
                let mut k = (FIRST_BACKOFF_MS << (st.failures - 1)).min(MAX_BACKOFF_MS);
                if let Some(wait) = retry_after {
                    k = k.max(wait.as_millis() as i64);
                }
                let now = self.now_ms();
                st.quiet_until = st.quiet_until.max(now + k);
                (LyricsResult::status("error"), k)
            }
        };
        self.remember(title, artist, album, seconds, result, keep, combined)
    }

    fn paused_for(&self) -> Option<i64> {
        let st = self.state.lock().unwrap();
        let left = st.quiet_until - self.now_ms();
        (left > 0).then_some(left)
    }

    fn prune_locked(st: &mut LyricsState, now: i64) {
        st.cache.retain(|_, (_, until)| *until > now);
    }

    fn key_of(
        title: &str,
        artist: &str,
        album: &str,
        seconds: i32,
        combined: Option<&str>,
    ) -> String {
        format!(
            "{}\n{}\n{}\n{}\n{}",
            artist,
            title,
            album,
            seconds,
            combined.unwrap_or("")
        )
        .to_ascii_lowercase()
    }

    #[allow(clippy::too_many_arguments)]
    fn remember(
        &self,
        title: &str,
        artist: &str,
        album: &str,
        seconds: i32,
        result: LyricsResult,
        keep: i64,
        combined: Option<&str>,
    ) -> LyricsResult {
        let key = Self::key_of(title, artist, album, seconds, combined);
        let mut st = self.state.lock().unwrap();
        let now = self.now_ms();
        Self::prune_locked(&mut st, now);
        if st.cache.len() >= CACHE_SIZE && !st.cache.contains_key(&key) {
            let need_drop = st.cache.len() - CACHE_SIZE + 1;
            let mut entries: Vec<(String, i64)> =
                st.cache.iter().map(|(k, (_, u))| (k.clone(), *u)).collect();
            entries.sort_by_key(|(_, u)| *u);
            for (old, _) in entries.into_iter().take(need_drop) {
                st.cache.remove(&old);
            }
        }
        st.cache.insert(key, (result.clone(), now + keep));
        result
    }

    async fn fetch(
        &self,
        title: &str,
        artist: &str,
        album: &str,
        seconds: i32,
        combined: Option<&str>,
    ) -> Result<LyricsResult, FetchErr> {
        if !album.is_empty() && (1..=3600).contains(&seconds) && !artist.is_empty() {
            let url = format!(
                "{}/api/get?track_name={}&artist_name={}&album_name={}&duration={}",
                self.host,
                enc(title),
                enc(artist),
                enc(album),
                seconds
            );
            match self.http.get(&url).send().await {
                Ok(res) => {
                    let st = res.status().as_u16();
                    let ra = parse_retry_after(res.headers().get(reqwest::header::RETRY_AFTER));
                    let has_ra = res.headers().contains_key(reqwest::header::RETRY_AFTER);
                    if !res.status().is_success() && (has_ra || (st < 500 && st != 404)) {
                        return Err(FetchErr::Failed {
                            msg: format!("LRCLIB answered {}", st),
                            retry_after: ra,
                        });
                    }
                    if res.status().is_success() {
                        if let Some(body) = read_bounded_text(res).await {
                            if let Ok(val) = serde_json::from_str::<Value>(&body) {
                                if let Some(exact) = Self::from_entry(&val) {
                                    return Ok(exact);
                                }
                            }
                        }
                    } else if st != 404 {
                        tracing::info!(
                            "lyrics: exact lookup failed (LRCLIB answered {}), trying the search",
                            st
                        );
                    }
                }
                Err(e) => {
                    tracing::info!("lyrics: exact lookup failed ({}), trying the search", e);
                }
            }
        }

        let queries = match combined {
            None => Self::queries(title, artist),
            Some(c) => {
                let mut list = Self::queries(title, c);
                let mut seen: HashSet<(String, String)> = list.iter().cloned().collect();
                for q in Self::queries(title, artist) {
                    if seen.insert(q.clone()) {
                        list.push(q);
                    }
                }
                list
            }
        };

        for (qt, qa) in queries {
            if let Some(left) = self.paused_for() {
                return Err(FetchErr::Paused(left));
            }
            let still_wanted = self
                .config
                .get()
                .widgets(true)
                .into_iter()
                .any(|w| w.widget_type == "lyrics" && w.opt_bool("lookup") == Some(true));
            if !still_wanted {
                return Ok(LyricsResult::status("off"));
            }
            let search = if qa.is_empty() {
                format!("{}/api/search?track_name={}", self.host, enc(&qt))
            } else {
                format!(
                    "{}/api/search?track_name={}&artist_name={}",
                    self.host,
                    enc(&qt),
                    enc(&qa)
                )
            };
            let res = self.http.get(&search).send().await.map_err(|e| FetchErr::Failed {
                msg: e.to_string(),
                retry_after: None,
            })?;
            if !res.status().is_success() {
                let st = res.status().as_u16();
                let ra = parse_retry_after(res.headers().get(reqwest::header::RETRY_AFTER));
                return Err(FetchErr::Failed {
                    msg: format!("LRCLIB answered {}", st),
                    retry_after: ra,
                });
            }
            let body = read_bounded_text(res).await.ok_or_else(|| FetchErr::Failed {
                msg: "LRCLIB response too large".to_string(),
                retry_after: None,
            })?;
            if let Ok(val) = serde_json::from_str::<Value>(&body) {
                if let Some(hit) = Self::best(&val, seconds, &qt, &qa) {
                    return Ok(hit);
                }
            }
        }
        Ok(LyricsResult::status("notfound"))
    }

    pub fn queries(title: &str, artist: &str) -> Vec<(String, String)> {
        let first = Self::first_artist(artist);
        let bare = Self::without_trailing_groups(title);
        if bare == title && first == artist {
            return vec![(title.to_string(), artist.to_string())];
        }
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut push = |t: String, a: String| {
            let pair = (t, a);
            if seen.insert(pair.clone()) {
                out.push(pair);
            }
        };
        push(title.to_string(), artist.to_string());
        if first != artist {
            push(title.to_string(), first.clone());
        }
        if bare != title {
            push(bare.clone(), artist.to_string());
            if first != artist {
                push(bare.clone(), first);
            }
        }
        push(bare, String::new());
        out
    }

    pub fn split_artist_album(artist: &str) -> Option<(String, String)> {
        let sep = " \u{2014} ";
        let at = artist.find(sep)?;
        if at == 0 {
            return None;
        }
        let left = artist[..at].trim();
        let right = artist[at + sep.len()..].trim();
        (!left.is_empty() && !right.is_empty()).then(|| (left.to_string(), right.to_string()))
    }

    pub fn first_artist(artist: &str) -> String {
        let mut a = artist.trim();
        if let Some(cut) = a.find(['/', '、', '&', ';', '；', ',']) {
            if cut > 0 {
                a = a[..cut].trim();
            }
        }
        TRAILING_GROUP_RE.replace_all(a, "").trim().to_string()
    }

    pub fn without_trailing_groups(title: &str) -> String {
        let mut t = title.trim().to_string();
        loop {
            let shorter = TRAILING_GROUP_RE.replace_all(&t, "").trim().to_string();
            if shorter == t || shorter.is_empty() {
                return t;
            }
            t = shorter;
        }
    }

    pub fn best(
        results: &Value,
        seconds: i32,
        title: &str,
        artist: &str,
    ) -> Option<LyricsResult> {
        let arr = results.as_array()?;
        let field = |e: &Value, name: &str| {
            e.get(name)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string()
        };
        let same = |e: &Value| -> i32 {
            let t_match = if !title.is_empty() && field(e, "trackName").eq_ignore_ascii_case(title) {
                2
            } else {
                0
            };
            let a_match =
                if !artist.is_empty() && field(e, "artistName").eq_ignore_ascii_case(artist) {
                    1
                } else {
                    0
                };
            t_match + a_match
        };

        let mut candidates: Vec<(i32, bool, f64, LyricsResult)> = Vec::new();
        for e in arr {
            if !e.is_object() {
                continue;
            }
            let Some(res) = Self::from_entry(e) else {
                continue;
            };
            let off = e
                .get("duration")
                .and_then(|v| v.as_f64())
                .map(|d| (d - seconds as f64).abs())
                .unwrap_or(999.0);
            if seconds > 0 && off > 5.0 {
                continue;
            }
            let has_synced = res.synced.is_some();
            candidates.push((same(e), has_synced, if seconds > 0 { off } else { 0.0 }, res));
        }

        candidates.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| a.2.partial_cmp(&b.2).unwrap_or(std::cmp::Ordering::Equal))
        });
        candidates.into_iter().next().map(|x| x.3)
    }

    pub fn from_entry(e: &Value) -> Option<LyricsResult> {
        let obj = e.as_object()?;
        let text = |k: &str| {
            obj.get(k)
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        let instrumental = obj.get("instrumental") == Some(&Value::Bool(true));
        let synced = text("syncedLyrics");
        let plain = text("plainLyrics");
        if !instrumental && synced.is_none() && plain.is_none() {
            return None;
        }
        Some(LyricsResult {
            status: "ok".to_string(),
            title: None,
            artist: None,
            synced,
            plain,
            instrumental,
        })
    }

    pub fn clean_query(title: &str, artist: Option<&str>) -> (String, String) {
        let mut t = EXTRAS_RE.replace_all(title, "").trim().to_string();
        let mut a = artist.unwrap_or("").trim().to_string();
        if a.len() >= 8 && a[a.len() - 8..].eq_ignore_ascii_case(" - Topic") {
            a = a[..a.len() - 8].trim().to_string();
        }
        if a.ends_with("VEVO") && a.len() > 4 {
            a = a[..a.len() - 4].trim().to_string();
        }
        if let Some(dash) = t.find(" - ") {
            if dash > 0 {
                let left = t[..dash].trim();
                let right = t[dash + 3..].trim();
                let left_no_sp = SPACES_RE.replace_all(left, "");
                let a_no_sp = SPACES_RE.replace_all(&a, "");
                let low_left = left.to_ascii_lowercase();
                let low_a = a.to_ascii_lowercase();
                if !right.is_empty()
                    && (a.is_empty()
                        || low_left.contains(&low_a)
                        || low_a.contains(&low_left)
                        || left_no_sp.eq_ignore_ascii_case(&a_no_sp))
                {
                    a = left.to_string();
                    t = right.to_string();
                }
            }
        }
        (
            SPACES_RE.replace_all(&t, " ").trim().to_string(),
            SPACES_RE.replace_all(&a, " ").trim().to_string(),
        )
    }
}

enum FetchErr {
    Paused(i64),
    Failed {
        msg: String,
        retry_after: Option<Duration>,
    },
}

fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

async fn read_bounded_text(res: reqwest::Response) -> Option<String> {
    if res.content_length().is_some_and(|n| n > MAX_BODY_BYTES as u64) {
        return None;
    }
    let mut res = res;
    let mut buf = Vec::new();
    while let Ok(Some(chunk)) = res.chunk().await {
        if buf.len() + chunk.len() > MAX_BODY_BYTES {
            return None;
        }
        buf.extend_from_slice(&chunk);
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn parse_retry_after(header: Option<&reqwest::header::HeaderValue>) -> Option<Duration> {
    let s = header?.to_str().ok()?.trim();
    if let Ok(secs) = s.parse::<u64>() {
        return (secs > 0).then(|| Duration::from_secs(secs));
    }
    if let Ok(dt) = DateTime::parse_from_rfc2822(s) {
        let left = dt.timestamp_millis() - hyperdeck_core::paths::now_unix_ms();
        return (left > 0).then(|| Duration::from_millis(left as u64));
    }
    None
}

fn mono_ms() -> i64 {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    START.elapsed().as_millis() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_query_split_and_queries_cascade() {
        assert_eq!(
            LyricsService::clean_query("Tan Bionica - Ciudad Magica (Official Video)", Some("TanBionicaVEVO")),
            ("Ciudad Magica".to_string(), "Tan Bionica".to_string())
        );
        assert_eq!(
            LyricsService::split_artist_album("Glocky \u{2014} Northside Melodies"),
            Some(("Glocky".to_string(), "Northside Melodies".to_string()))
        );
        let qs = LyricsService::queries("Song (Live)", "Artist A / Artist B");
        assert!(qs.contains(&("Song (Live)".into(), "Artist A / Artist B".into())));
        assert!(qs.contains(&("Song (Live)".into(), "Artist A".into())));
        assert!(qs.contains(&("Song".into(), "Artist A".into())));
        assert!(qs.contains(&("Song".into(), "".into())));
    }

    #[test]
    fn best_prefers_exact_name_and_synced_within_duration() {
        let results = serde_json::json!([
            { "trackName": "Home", "artistName": "Other", "duration": 200.0, "plainLyrics": "p" },
            { "trackName": "Home", "artistName": "Band", "duration": 201.0, "syncedLyrics": "[00:01.00] hi" },
            { "trackName": "Coming Home", "artistName": "Band", "duration": 200.0, "syncedLyrics": "[00:01.00] no" }
        ]);
        let hit = LyricsService::best(&results, 200, "Home", "Band").unwrap();
        assert_eq!(hit.synced.as_deref(), Some("[00:01.00] hi"));
    }

    #[tokio::test]
    async fn wanted_respects_widget_lookup_opt_in() {
        let dir = std::env::temp_dir().join(format!("pb_lyrics_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.json");
        std::fs::write(
            &cfg_path,
            r#"{"pages":[{"id":"music","title":"Music","icon":"🎵","enabled":true,"widgets":[{"id":"l1","type":"lyrics","x":0,"y":0,"w":4,"h":4,"options":{"lookup":false}},{"id":"l2","type":"lyrics","x":4,"y":0,"w":4,"h":4,"options":{"lookup":true}}]}]}"#,
        )
        .unwrap();
        let svc = LyricsService::new(ConfigStore::new(cfg_path));
        assert!(!svc.wanted(None, Some("music/l1")));
        assert!(svc.wanted(None, Some("music/l2")));
        assert!(!svc.wanted(None, None));
        let off = svc.for_track(None, None, Some("music/l1")).await;
        assert_eq!(off.status, "off");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

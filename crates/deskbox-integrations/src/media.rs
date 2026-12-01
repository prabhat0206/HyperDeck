use base64::Engine;
use chrono::{DateTime, Utc};
use deskbox_core::security::is_public_ip;
use deskbox_core::state::StateSignal;
use deskbox_core::traits::{advance_position_ms, normalize_playback_rate, AlbumArt, MediaSnapshot};
use serde_json::Value;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI32, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use url::Url;

use crate::tool_process::{any_process_named, find_tool, run_tool};

const MAX_ART_BYTES: usize = 5 * 1024 * 1024;
const ART_DEADLINE_SECS: u64 = 5;
const ACTIVE_POLL: Duration = Duration::from_secs(1);
const IDLE_POLL: Duration = Duration::from_secs(10);
const WANTED_FOR_MS: i64 = 15_000;
const FRESH_FOR_MS: i64 = 2_000;
const ANCHOR_EVERY_SECS: i64 = 5;

pub fn media_changed(before: Option<&MediaSnapshot>, after: Option<&MediaSnapshot>) -> bool {
    match (before, after) {
        (None, None) => false,
        (Some(_), None) | (None, Some(_)) => true,
        (Some(b), Some(a)) => {
            let br = normalize_playback_rate(Some(b.playback_rate));
            let ar = normalize_playback_rate(Some(a.playback_rate));
            if b.title != a.title
                || b.artist != a.artist
                || b.app != a.app
                || b.playing != a.playing
                || b.dur_ms != a.dur_ms
                || b.art_id != a.art_id
                || (br - ar).abs() > 0.001
            {
                return true;
            }
            let max_step = 3000.0_f64.max((3000.0 * ar).ceil()) as i64;
            (a.pos_ms - b.pos_ms).abs() > max_step
        }
    }
}

#[derive(Clone)]
struct ShownMedia {
    snap: MediaSnapshot,
}

#[derive(Default)]
struct MacTracker {
    system_media: bool,
    art_key: String,
    art_encoded: String,
    art_url: String,
    position_key: String,
    position_ms: i64,
    last_raw_position_ms: i64,
    position_at: Option<DateTime<Utc>>,
    anchor_key: String,
    anchor_playing: bool,
    anchor_at: Option<DateTime<Utc>>,
    source_key: String,
    source: String,
    source_at: Option<DateTime<Utc>>,
    last_sample_at: Option<Instant>,
}

pub struct MediaMonitor {
    state_signal: StateSignal,
    shown: RwLock<Option<ShownMedia>>,
    art: RwLock<Option<AlbumArt>>,
    art_id: AtomicI32,
    poll_gate: AsyncMutex<()>,
    tracker: Mutex<MacTracker>,
    last_request_ms: AtomicI64,
    last_reading_ms: AtomicI64,
    wake: Arc<Notify>,
    shutdown: Arc<Notify>,
    nowplaying_path: Option<PathBuf>,
    osascript_path: Option<PathBuf>,
    sips_path: Option<PathBuf>,
}

impl MediaMonitor {
    pub fn new(state_signal: StateSignal) -> Arc<Self> {
        Arc::new(Self {
            state_signal,
            shown: RwLock::new(None),
            art: RwLock::new(None),
            art_id: AtomicI32::new(0),
            poll_gate: AsyncMutex::new(()),
            tracker: Mutex::new(MacTracker::default()),
            last_request_ms: AtomicI64::new(-WANTED_FOR_MS),
            last_reading_ms: AtomicI64::new(i64::MIN / 2),
            wake: Arc::new(Notify::new()),
            shutdown: Arc::new(Notify::new()),
            nowplaying_path: find_tool("nowplaying-cli"),
            osascript_path: find_tool("osascript"),
            sips_path: find_tool("sips"),
        })
    }

    pub fn stop(&self) {
        self.shutdown.notify_waiters();
    }

    pub fn peek(&self) -> Option<MediaSnapshot> {
        self.shown.read().unwrap().as_ref().map(|s| s.snap.clone())
    }

    pub fn art(&self) -> Option<AlbumArt> {
        self.art.read().unwrap().clone()
    }

    pub fn snapshot(&self) -> Option<MediaSnapshot> {
        let now = mono_ms();
        let prev = self.last_request_ms.swap(now, Ordering::AcqRel);
        if Self::is_idle(prev, now) {
            self.wake.notify_waiters();
        }
        self.peek()
    }

    pub fn is_idle(last_request: i64, now: i64) -> bool {
        now - last_request >= WANTED_FOR_MS
    }

    pub fn is_stale(last_reading: i64, now: i64) -> bool {
        now - last_reading > FRESH_FOR_MS
    }

    fn currently_idle(&self) -> bool {
        Self::is_idle(self.last_request_ms.load(Ordering::Acquire), mono_ms())
    }

    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                self.poll(false).await;
                let dur = if self.currently_idle() {
                    IDLE_POLL
                } else {
                    ACTIVE_POLL
                };
                tokio::select! {
                    _ = self.shutdown.notified() => break,
                    _ = self.wake.notified() => {}
                    _ = tokio::time::sleep(dur) => {}
                }
            }
        })
    }

    async fn refresh_if_idle(&self) {
        if !Self::is_stale(self.last_reading_ms.load(Ordering::Acquire), mono_ms()) {
            return;
        }
        self.poll(true).await;
    }

    pub async fn poll(&self, only_if_stale: bool) {
        let _guard = self.poll_gate.lock().await;
        if only_if_stale && !Self::is_stale(self.last_reading_ms.load(Ordering::Acquire), mono_ms())
        {
            return;
        }
        let before = self.peek();
        let asked = mono_ms();

        let (mut snap_opt, art_url, sys_media) = self.read_mac().await;
        let sampled_at = {
            let t = self.tracker.lock().unwrap();
            if sys_media {
                t.last_sample_at.unwrap_or_else(Instant::now)
            } else {
                Instant::now()
            }
        };

        if let Some(ref mut snap) = snap_opt {
            if !sys_media {
                let need_fetch = {
                    let mut t = self.tracker.lock().unwrap();
                    if !t.art_key.is_empty() {
                        t.art_key.clear();
                        t.art_encoded.clear();
                        t.art_url = "\0".to_string();
                    }
                    if art_url != t.art_url {
                        t.art_url = art_url.clone();
                        true
                    } else {
                        false
                    }
                };
                if need_fetch {
                    let loaded = self.load_art(&art_url).await;
                    let mut art_guard = self.art.write().unwrap();
                    match loaded {
                        None => *art_guard = None,
                        Some(next) => {
                            let changed = art_guard.as_ref().is_none_or(|cur| {
                                cur.mime != next.mime || cur.bytes != next.bytes
                            });
                            if changed {
                                *art_guard = Some(next);
                                self.art_id.fetch_add(1, Ordering::AcqRel);
                            }
                        }
                    }
                }
            }
            let art_present = self.art.read().unwrap().is_some();
            snap.art_id = if art_present {
                self.art_id.load(Ordering::Acquire)
            } else {
                0
            };
            snap.sampled_at = Some(sampled_at);
            *self.shown.write().unwrap() = Some(ShownMedia {
                snap: snap.clone(),
            });
        } else {
            *self.shown.write().unwrap() = None;
            *self.art.write().unwrap() = None;
            let mut t = self.tracker.lock().unwrap();
            t.art_key.clear();
            t.art_encoded.clear();
            t.art_url.clear();
            t.position_key.clear();
        }

        self.last_reading_ms.store(asked, Ordering::Release);
        let after = self.peek();
        if media_changed(before.as_ref(), after.as_ref()) {
            self.state_signal.poke();
        }
    }

    async fn read_mac(&self) -> (Option<MediaSnapshot>, String, bool) {
        let raw_json = if let Some(ref cli) = self.nowplaying_path {
            run_tool(
                &cli.to_string_lossy(),
                &["get-raw"],
                Duration::from_secs(4),
                None,
                &[],
            )
            .await
            .ok()
            .filter(|r| r.exit_code == 0)
            .map(|r| r.output)
        } else {
            None
        };

        if let Some(json) = raw_json.as_deref().filter(|s| !s.trim().is_empty()) {
            if let Some(snap) = self.parse_mac_system_media(json, Utc::now()).await {
                self.tracker.lock().unwrap().system_media = true;
                return (Some(snap), String::new(), true);
            }
        }
        self.tracker.lock().unwrap().system_media = false;
        if Self::fallback_app_running() {
            let (snap, art_url) = self.read_mac_applescript().await;
            (snap, art_url, false)
        } else {
            (None, String::new(), false)
        }
    }

    pub fn fallback_app_running() -> bool {
        any_process_named(&["Spotify", "Music"])
    }

    pub async fn parse_mac_system_media(
        &self,
        json: &str,
        now: DateTime<Utc>,
    ) -> Option<MediaSnapshot> {
        let Ok(Value::Object(data)) = serde_json::from_str::<Value>(json) else {
            self.tracker.lock().unwrap().position_key.clear();
            return None;
        };
        const PREFIX: &str = "kMRMediaRemoteNowPlayingInfo";
        let str_k = |k: &str| {
            data.get(&format!("{}{}", PREFIX, k))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        };
        let num_k = |k: &str| {
            data.get(&format!("{}{}", PREFIX, k))
                .and_then(|v| v.as_f64())
                .filter(|n| n.is_finite())
                .unwrap_or(0.0)
        };

        let title = str_k("Title");
        if title.trim().is_empty() {
            self.tracker.lock().unwrap().position_key.clear();
            return None;
        }

        let bundle = str_k("ClientBundleIdentifier");
        let mut app = match bundle.as_str() {
            "com.apple.WebKit.GPU" | "com.apple.Safari" => "Safari".to_string(),
            "com.google.Chrome" => "Chrome".to_string(),
            "org.mozilla.firefox" => "Firefox".to_string(),
            "com.apple.Music" => "Music".to_string(),
            "com.spotify.client" => "Spotify".to_string(),
            "com.github.th-ch.youtube-music"
            | "com.google.Chrome.app.cinhimbnkkaeohfgghhklpknlkffjgod" => {
                "YouTube Music".to_string()
            }
            b if b.starts_with("com.google.Chrome.app.") => "Chrome".to_string(),
            "" => "Mac".to_string(),
            b => b.rsplit('.').next().unwrap_or("Mac").to_string(),
        };

        let source_key = format!("{}\n{}", bundle, title);
        let need_yt = {
            let t = self.tracker.lock().unwrap();
            t.source_key != source_key
                || t.source_at
                    .is_none_or(|at| (now - at).num_seconds() > 10)
        };
        if need_yt {
            let src = self.read_youtube_source(&bundle, &title).await;
            let mut t = self.tracker.lock().unwrap();
            t.source_key = source_key.clone();
            t.source_at = Some(now);
            t.source = src;
        }
        {
            let t = self.tracker.lock().unwrap();
            if !t.source.is_empty() {
                app = t.source.clone();
            }
        }

        let duration = num_k("Duration").max(0.0);
        let duration_ms = (duration * 1000.0) as i64;
        let raw_rate = num_k("PlaybackRate");
        let playing = raw_rate > 0.0;
        let playback_rate = normalize_playback_rate(Some(raw_rate));
        let raw_position = (num_k("ElapsedTime").max(0.0) * 1000.0) as i64;
        let position_key = format!("{}\n{}", source_key, num_k("UniqueIdentifier"));
        let published_at = Self::mac_published_at(data.get("kMRMediaRemoteNowPlayingInfoTimestamp"), now);

        let need_anchor;
        let mut pos_ms;
        {
            let mut t = self.tracker.lock().unwrap();
            t.last_sample_at = Some(Instant::now());
            if position_key != t.position_key {
                t.position_key = position_key.clone();
                t.position_ms = raw_position;
                t.last_raw_position_ms = raw_position;
                t.anchor_at = None;
            } else {
                let elapsed_ms = t
                    .position_at
                    .map(|at| (now - at).num_milliseconds() as f64)
                    .unwrap_or(0.0);
                let predicted = advance_position_ms(
                    t.position_ms,
                    elapsed_ms,
                    playing,
                    Some(playback_rate),
                    duration_ms,
                );
                t.position_ms = if raw_position != t.last_raw_position_ms {
                    raw_position
                } else {
                    predicted
                };
                t.last_raw_position_ms = raw_position;
            }

            if let Some(pub_at) = published_at {
                t.position_ms = advance_position_ms(
                    raw_position,
                    (now - pub_at).num_milliseconds() as f64,
                    playing,
                    Some(playback_rate),
                    duration_ms,
                );
                t.last_raw_position_ms = raw_position;
                need_anchor = false;
            } else if bundle == "com.spotify.client" || bundle == "com.apple.Music" {
                need_anchor = position_key != t.anchor_key
                    || playing != t.anchor_playing
                    || t.anchor_at
                        .is_none_or(|at| (now - at).num_seconds() >= ANCHOR_EVERY_SECS);
                if need_anchor {
                    t.anchor_key = position_key.clone();
                    t.anchor_playing = playing;
                    t.anchor_at = Some(now);
                }
            } else {
                need_anchor = false;
            }
            pos_ms = t.position_ms;
        }

        if need_anchor {
            if let Some(from_player) = self.read_app_position(&bundle).await {
                let mut t = self.tracker.lock().unwrap();
                t.position_ms = from_player;
                t.last_raw_position_ms = raw_position;
                pos_ms = from_player;
            }
        }

        {
            let mut t = self.tracker.lock().unwrap();
            t.position_at = Some(now);
            if duration_ms > 0 {
                pos_ms = pos_ms.min(duration_ms);
                t.position_ms = pos_ms;
            }
            if position_key != t.art_key {
                t.art_key = position_key;
                t.art_encoded.clear();
                *self.art.write().unwrap() = None;
            }
        }

        let encoded = data
            .get("kMRMediaRemoteNowPlayingInfoArtworkData")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if encoded.is_empty() {
            self.tracker.lock().unwrap().art_encoded.clear();
            *self.art.write().unwrap() = None;
        } else {
            let changed_enc = { self.tracker.lock().unwrap().art_encoded != encoded };
            if changed_enc {
                let decoded = self.decode_mac_art(encoded).await;
                match decoded {
                    None => {
                        self.tracker.lock().unwrap().art_encoded.clear();
                        *self.art.write().unwrap() = None;
                    }
                    Some(next_art) => {
                        self.tracker.lock().unwrap().art_encoded = encoded.to_string();
                        let mut art_guard = self.art.write().unwrap();
                        let diff = art_guard.as_ref().is_none_or(|cur| {
                            cur.mime != next_art.mime || cur.bytes != next_art.bytes
                        });
                        if diff {
                            *art_guard = Some(next_art);
                            self.art_id.fetch_add(1, Ordering::AcqRel);
                        }
                    }
                }
            }
        }

        let art_id = if self.art.read().unwrap().is_some() {
            self.art_id.load(Ordering::Acquire)
        } else {
            0
        };
        Some(MediaSnapshot {
            app,
            title,
            artist: str_k("Artist"),
            album: str_k("Album"),
            playing,
            pos_ms,
            dur_ms: duration_ms,
            art_id,
            can_seek: duration > 0.0,
            playback_rate,
            sampled_at: self.tracker.lock().unwrap().last_sample_at,
        })
    }

    pub fn mac_published_at(value: Option<&Value>, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let v = value?;
        let at = if let Some(s) = v.as_str() {
            DateTime::parse_from_rfc3339(s)
                .ok()
                .map(|d| d.with_timezone(&Utc))?
        } else if let Some(secs) = v.as_f64().filter(|n| n.is_finite() && *n > 1e9 && *n < 1e11)
        {
            DateTime::from_timestamp_millis((secs * 1000.0) as i64)?
        } else {
            return None;
        };
        let age_ms = (now - at).num_milliseconds();
        if age_ms < -5000 || age_ms > 12 * 3600 * 1000 {
            None
        } else {
            Some(at)
        }
    }

    async fn read_youtube_source(&self, bundle: &str, title: &str) -> String {
        let script = match bundle {
            "com.apple.WebKit.GPU" | "com.apple.Safari" => {
                r#"if application "Safari" is not running then return ""
set matches to ""
tell application "Safari"
  repeat with w in windows
    repeat with t in tabs of w
      try
        set u to URL of t
        if u contains "youtube.com/" then
          set sourceName to "YouTube"
          if u contains "music.youtube.com/" then set sourceName to "YouTube Music"
          set matches to matches & sourceName & (ASCII character 9) & (name of t) & linefeed
        end if
      end try
    end repeat
  end repeat
end tell
return matches"#
            }
            "com.google.Chrome" => {
                r#"if application "Google Chrome" is not running then return ""
set matches to ""
tell application "Google Chrome"
  repeat with w in windows
    repeat with t in tabs of w
      try
        set u to URL of t
        if u contains "youtube.com/" then
          set sourceName to "YouTube"
          if u contains "music.youtube.com/" then set sourceName to "YouTube Music"
          set matches to matches & sourceName & (ASCII character 9) & (title of t) & linefeed
        end if
      end try
    end repeat
  end repeat
end tell
return matches"#
            }
            _ => return String::new(),
        };
        let Some(ref osa) = self.osascript_path else {
            return String::new();
        };
        let Ok(out) = run_tool(
            &osa.to_string_lossy(),
            &["-e", script],
            Duration::from_secs(3),
            None,
            &[],
        )
        .await
        else {
            return String::new();
        };
        if out.exit_code != 0 {
            return String::new();
        }
        let low_title = title.to_ascii_lowercase();
        for line in out.output.lines() {
            let clean = line.trim_end_matches('\r');
            if let Some((src, tab_title)) = clean.split_once('\t') {
                if tab_title.to_ascii_lowercase().contains(&low_title) {
                    return src.to_string();
                }
            }
        }
        String::new()
    }

    async fn read_app_position(&self, bundle: &str) -> Option<i64> {
        let app = if bundle == "com.spotify.client" {
            "Spotify"
        } else {
            "Music"
        };
        let osa = self.osascript_path.as_ref()?;
        let script = format!(
            "if application \"{}\" is running then tell application \"{}\" to return (player position as string)",
            app, app
        );
        let res = run_tool(
            &osa.to_string_lossy(),
            &["-e", &script],
            Duration::from_secs(3),
            None,
            &[],
        )
        .await
        .ok()?;
        if res.exit_code != 0 {
            return None;
        }
        let norm = res.output.trim().replace(',', ".");
        let secs = norm.parse::<f64>().ok().filter(|n| n.is_finite() && *n >= 0.0)?;
        Some((secs * 1000.0) as i64)
    }

    async fn decode_mac_art(&self, encoded: &str) -> Option<AlbumArt> {
        if encoded.is_empty() || encoded.len() > 8_000_000 {
            return None;
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded.as_bytes())
            .ok()?;
        if let Some(mime) = sniff_image_mime(&bytes) {
            if mime != "image/gif" {
                return Some(AlbumArt { bytes, mime });
            }
        }
        // Safari often publishes TIFF; Android WebView cannot display TIFF.
        let sips = self.sips_path.as_ref()?;
        let id = uuid::Uuid::new_v4();
        let input = std::env::temp_dir().join(format!("pb_art_{}.raw", id));
        let output = std::env::temp_dir().join(format!("pb_art_{}.png", id));
        if std::fs::write(&input, &bytes).is_err() {
            return None;
        }
        let res = run_tool(
            &sips.to_string_lossy(),
            &[
                "-s",
                "format",
                "png",
                &input.to_string_lossy(),
                "--out",
                &output.to_string_lossy(),
            ],
            Duration::from_secs(5),
            None,
            &[],
        )
        .await;
        let _ = std::fs::remove_file(&input);
        let art = match res {
            Ok(o) if o.exit_code == 0 => std::fs::read(&output).ok().map(|b| AlbumArt {
                bytes: b,
                mime: "image/png",
            }),
            _ => None,
        };
        let _ = std::fs::remove_file(&output);
        art
    }

    async fn read_mac_applescript(&self) -> (Option<MediaSnapshot>, String) {
        let Some(ref osa) = self.osascript_path else {
            return (None, String::new());
        };
        const SCRIPT: &str = r#"if application "Spotify" is running then
  tell application "Spotify"
    if player state is stopped then return ""
    set t to current track
    return "Spotify" & tab & (player state as string) & tab & (name of t) & tab & (artist of t) & tab & (album of t) & tab & (player position as string) & tab & ((duration of t) / 1000 as string) & tab & (artwork url of t)
  end tell
else if application "Music" is running then
  tell application "Music"
    if player state is stopped then return ""
    set t to current track
    return "Music" & tab & (player state as string) & tab & (name of t) & tab & (artist of t) & tab & (album of t) & tab & (player position as string) & tab & ((duration of t) as string) & tab & ""
  end tell
end if
return """#;
        let Ok(res) = run_tool(
            &osa.to_string_lossy(),
            &["-e", SCRIPT],
            Duration::from_secs(4),
            None,
            &[],
        )
        .await
        else {
            return (None, String::new());
        };
        Self::parse_mac_applescript(Some(&res.output))
    }

    pub fn parse_mac_applescript(output: Option<&str>) -> (Option<MediaSnapshot>, String) {
        let Some(line) = output.map(|s| s.trim_end_matches(['\r', '\n'])) else {
            return (None, String::new());
        };
        if line.trim().is_empty() {
            return (None, String::new());
        }
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() < 8 {
            return (None, String::new());
        }
        let parse_sec = |s: &str| -> i64 {
            s.trim()
                .replace(',', ".")
                .parse::<f64>()
                .ok()
                .filter(|n| n.is_finite())
                .map(|v| (v * 1000.0) as i64)
                .unwrap_or(0)
        };
        let snap = MediaSnapshot {
            app: f[0].trim().to_string(),
            title: f[2].to_string(),
            artist: f[3].to_string(),
            album: f[4].to_string(),
            playing: f[1].trim() == "playing",
            pos_ms: parse_sec(f[5]),
            dur_ms: parse_sec(f[6]),
            art_id: 0,
            can_seek: true,
            playback_rate: 1.0,
            sampled_at: Some(Instant::now()),
        };
        (Some(snap), f[7].trim().to_string())
    }

    async fn load_art(&self, url: &str) -> Option<AlbumArt> {
        if url.is_empty() {
            return None;
        }
        let lower = url.to_ascii_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") {
            let bytes = download_public_art(url).await?;
            let mime = sniff_image_mime(&bytes)?;
            return Some(AlbumArt { bytes, mime });
        }
        None
    }

    pub async fn control(&self, action: &str, ms: Option<i64>) -> bool {
        self.refresh_if_idle().await;
        let sys_media = self.tracker.lock().unwrap().system_media;
        let ok = if sys_media {
            if let Some(ref cli) = self.nowplaying_path {
                let mut args: Vec<String> = Vec::new();
                match action {
                    "playpause" => args.push("togglePlayPause".to_string()),
                    "next" => args.push("next".to_string()),
                    "prev" => args.push("previous".to_string()),
                    "seek" if ms.is_some() => {
                        args.push("seek".to_string());
                        args.push(format!("{:.3}", ms.unwrap() as f64 / 1000.0));
                    }
                    _ => {}
                }
                if args.is_empty() {
                    false
                } else {
                    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                    run_tool(
                        &cli.to_string_lossy(),
                        &refs,
                        Duration::from_secs(4),
                        None,
                        &[],
                    )
                    .await
                    .is_ok_and(|r| r.exit_code == 0)
                }
            } else {
                false
            }
        } else if let Some(ref osa) = self.osascript_path {
            let app = self
                .peek()
                .map(|s| s.app)
                .filter(|a| a == "Spotify" || a == "Music")
                .unwrap_or_else(|| "Spotify".to_string());
            let cmd = match action {
                "playpause" => Some("playpause".to_string()),
                "next" => Some("next track".to_string()),
                "prev" => Some("previous track".to_string()),
                "seek" if ms.is_some() => Some(format!(
                    "set player position to {:.3}",
                    ms.unwrap() as f64 / 1000.0
                )),
                _ => None,
            };
            if let Some(c) = cmd {
                let script = format!("tell application \"{}\" to {}", app, c);
                run_tool(
                    &osa.to_string_lossy(),
                    &["-e", &script],
                    Duration::from_secs(4),
                    None,
                    &[],
                )
                .await
                .is_ok_and(|r| r.exit_code == 0)
            } else {
                false
            }
        } else {
            false
        };

        if action == "seek" {
            self.forget_player_position();
        }
        self.poll(false).await;
        ok
    }

    pub fn forget_player_position(&self) {
        self.tracker.lock().unwrap().anchor_at = None;
    }

    pub async fn pause(&self) -> bool {
        self.refresh_if_idle().await;
        let shown = self.peek();
        let Some(snap) = shown.filter(|s| s.playing) else {
            return false;
        };
        let sys_media = self.tracker.lock().unwrap().system_media;
        let ok = if sys_media {
            if let Some(ref cli) = self.nowplaying_path {
                run_tool(
                    &cli.to_string_lossy(),
                    &["pause"],
                    Duration::from_secs(4),
                    None,
                    &[],
                )
                .await
                .is_ok_and(|r| r.exit_code == 0)
            } else {
                false
            }
        } else if (snap.app == "Spotify" || snap.app == "Music") && self.osascript_path.is_some()
        {
            let osa = self.osascript_path.as_ref().unwrap();
            let script = format!("tell application \"{}\" to pause", snap.app);
            run_tool(
                &osa.to_string_lossy(),
                &["-e", &script],
                Duration::from_secs(4),
                None,
                &[],
            )
            .await
            .is_ok_and(|r| r.exit_code == 0)
        } else {
            false
        };
        self.poll(false).await;
        ok
    }
}

pub fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 3 && bytes[0] == 0xff && bytes[1] == 0xd8 && bytes[2] == 0xff {
        return Some("image/jpeg");
    }
    if bytes.len() >= 4 && bytes[..4] == [0x89, 0x50, 0x4e, 0x47] {
        return Some("image/png");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some("image/gif");
    }
    None
}

async fn download_public_art(raw_url: &str) -> Option<Vec<u8>> {
    let parsed = Url::parse(raw_url).ok()?;
    let host = parsed.host_str()?;
    let port = parsed.port_or_known_default()?;
    let resolved = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::net::lookup_host((host, port)),
    )
    .await
    .ok()?
    .ok()?;
    let mut public_addrs: Vec<SocketAddr> = resolved
        .filter(|addr| is_public_ip(addr.ip()))
        .collect();
    if public_addrs.is_empty() {
        return None;
    }
    public_addrs.sort_by_key(|a| if a.is_ipv4() { 0 } else { 1 });

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(Duration::from_secs(ART_DEADLINE_SECS))
        .resolve_to_addrs(host, &public_addrs)
        .build()
        .ok()?;
    let mut res = tokio::time::timeout(
        Duration::from_secs(ART_DEADLINE_SECS),
        client.get(parsed).send(),
    )
    .await
    .ok()?
    .ok()?;
    if !res.status().is_success() {
        return None;
    }
    if res.content_length().is_some_and(|n| n > MAX_ART_BYTES as u64) {
        return None;
    }
    let mut buf = Vec::new();
    while let Ok(Some(chunk)) = res.chunk().await {
        if buf.len() + chunk.len() > MAX_ART_BYTES {
            return None;
        }
        buf.extend_from_slice(&chunk);
    }
    Some(buf)
}

fn mono_ms() -> i64 {
    static START: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);
    START.elapsed().as_millis() as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[tokio::test]
    async fn parses_mac_system_media_and_applescript_output() {
        let mon = MediaMonitor::new(StateSignal::new());
        let now = Utc.with_ymd_and_hms(2026, 12, 1, 12, 0, 10).unwrap();
        let json = r#"{
            "kMRMediaRemoteNowPlayingInfoTitle": "Starlight",
            "kMRMediaRemoteNowPlayingInfoArtist": "Muse",
            "kMRMediaRemoteNowPlayingInfoAlbum": "Black Holes",
            "kMRMediaRemoteNowPlayingInfoClientBundleIdentifier": "com.apple.Music",
            "kMRMediaRemoteNowPlayingInfoDuration": 240.0,
            "kMRMediaRemoteNowPlayingInfoPlaybackRate": 1.0,
            "kMRMediaRemoteNowPlayingInfoElapsedTime": 30.0,
            "kMRMediaRemoteNowPlayingInfoUniqueIdentifier": 42,
            "kMRMediaRemoteNowPlayingInfoTimestamp": "2026-12-01T12:00:05Z"
        }"#;
        let snap = mon.parse_mac_system_media(json, now).await.unwrap();
        assert_eq!(snap.app, "Music");
        assert_eq!(snap.title, "Starlight");
        assert_eq!(snap.pos_ms, 35_000);
        assert_eq!(snap.dur_ms, 240_000);
        assert!(snap.playing);

        let (as_snap, art) = MediaMonitor::parse_mac_applescript(Some(
            "Music\tplaying\tSong\tArtist\tAlbum\t12,5\t180\t\n",
        ));
        let s = as_snap.unwrap();
        assert_eq!(s.app, "Music");
        assert_eq!(s.pos_ms, 12_500);
        assert_eq!(art, "");
    }

    #[test]
    fn sniff_and_media_changed_work() {
        assert_eq!(sniff_image_mime(&[0xff, 0xd8, 0xff, 0xe0]), Some("image/jpeg"));
        assert_eq!(sniff_image_mime(&[0x89, 0x50, 0x4e, 0x47]), Some("image/png"));
        assert_eq!(sniff_image_mime(b"NOTIMAGE"), None);

        let a = MediaSnapshot {
            app: "Spotify".into(),
            title: "A".into(),
            artist: "B".into(),
            album: "".into(),
            playing: true,
            pos_ms: 1000,
            dur_ms: 60000,
            art_id: 1,
            can_seek: true,
            playback_rate: 1.0,
            sampled_at: None,
        };
        let mut b = a.clone();
        b.pos_ms = 2000;
        assert!(!media_changed(Some(&a), Some(&b)));
        b.pos_ms = 9000;
        assert!(media_changed(Some(&a), Some(&b)));
    }
}

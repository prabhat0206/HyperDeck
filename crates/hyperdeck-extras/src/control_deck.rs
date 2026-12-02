use crate::obs::{ObsMonitor, VirtualCameraStop};
use crate::radio::{RadioLogo, RadioLogoCache};
use hyperdeck_core::config::{AgentConfig, ConfigStore, DeckAction, DeckLevel, DeckProfile, Shortcut};
use hyperdeck_core::paths::{now_unix_ms, AppPaths};
use hyperdeck_core::push::PushStore;
use hyperdeck_core::traits::MediaSnapshot;
use hyperdeck_integrations::media::MediaMonitor;
use hyperdeck_integrations::plex::PlexControl;
use hyperdeck_integrations::spotify::SpotifyControl;
use hyperdeck_integrations::tool_process::{find_tool, run_tool};
#[cfg(target_os = "macos")]
use hyperdeck_macos::apps::AppCatalog;
#[cfg(target_os = "macos")]
use hyperdeck_macos::audio::{parse_prefixed_device_id, AudioControl, AudioDeviceInfo};
#[cfg(target_os = "macos")]
use hyperdeck_macos::dock::{DockSnapshot, MacDock};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use tokio::sync::{Mutex as AsyncMutex, Notify};
use url::Url;

const LEVELS_CACHE_MS: i64 = 100;
const PLAYER_CACHE_TTL_MS: i64 = 15_000;

static GH_REPO_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$").unwrap());
static GH_WORKFLOW_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_.-]+$").unwrap());

pub type ShortcutRunFn = Arc<dyn Fn(&AgentConfig, &str) -> Result<(), String> + Send + Sync>;
pub type BuiltinCmdFn = Arc<dyn Fn(&AgentConfig, &str) -> Result<(), String> + Send + Sync>;
pub type KeysFn = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;
pub type TextFn = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeckItem {
    pub id: String,
    pub name: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rev: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeckDevice {
    pub id: String,
    pub name: String,
    pub direction: String,
    pub default: bool,
    pub volume: i32,
    pub muted: bool,
    pub peak: f64,
    pub channels: i32,
    pub can_control: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel_volumes: Option<Vec<i32>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeckSession {
    pub id: String,
    pub name: String,
    pub pid: i32,
    pub device_id: String,
    pub volume: i32,
    pub muted: bool,
    pub peak: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub process_name: Option<String>,
    pub active: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct DeckAudio {
    pub available: bool,
    pub error: Option<String>,
    pub devices: Vec<DeckDevice>,
    pub sessions: Vec<DeckSession>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub defaults: Option<HashMap<String, String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeckMedia {
    pub id: String,
    pub name: String,
    pub title: String,
    pub playing: bool,
    pub position: i64,
    pub duration: i64,
    pub can_seek: bool,
    pub can_shuffle: bool,
    pub can_repeat: bool,
    pub shuffle: bool,
    pub repeat: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeckMonitor {
    pub id: String,
    pub name: String,
    pub brightness: Option<i32>,
    pub width: i32,
    pub height: i32,
    pub hz: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeckResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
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

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MeterLevel {
    pub id: String,
    pub peak: f64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MeterLevels {
    pub devices: Vec<MeterLevel>,
    pub sessions: Vec<MeterLevel>,
}

// --- Leases & Confirmations ---

#[derive(Clone)]
struct LeaseEntry {
    device: String,
    started: i64,
    expires: i64,
}

pub struct MicrophoneLeases {
    leases: Mutex<HashMap<String, LeaseEntry>>,
    original: Mutex<HashMap<String, bool>>,
}

impl Default for MicrophoneLeases {
    fn default() -> Self {
        Self {
            leases: Mutex::new(HashMap::new()),
            original: Mutex::new(HashMap::new()),
        }
    }
}

impl MicrophoneLeases {
    pub fn begin(
        &self,
        device: &str,
        read_muted: impl Fn(&str) -> Option<bool>,
        write_muted: impl Fn(&str, bool) -> bool,
    ) -> Option<String> {
        let now = now_unix_ms();
        self.sweep(false, &write_muted);
        let mut leases = self.leases.lock().unwrap();
        let mut orig = self.original.lock().unwrap();
        if leases.len() >= 32 {
            return None;
        }
        if !orig.contains_key(device) {
            let muted = read_muted(device)?;
            orig.insert(device.to_string(), muted);
        }
        if !write_muted(device, false) {
            Self::restore_locked(&leases, &mut orig, device, &write_muted);
            return None;
        }
        let id = uuid::Uuid::new_v4().simple().to_string();
        leases.insert(
            id.clone(),
            LeaseEntry {
                device: device.to_string(),
                started: now,
                expires: now + 3000,
            },
        );
        Some(id)
    }

    pub fn renew(&self, id: &str, write_muted: impl Fn(&str, bool) -> bool) -> bool {
        let now = now_unix_ms();
        self.sweep(false, &write_muted);
        let mut leases = self.leases.lock().unwrap();
        let Some(lease) = leases.get_mut(id) else {
            return false;
        };
        if now - lease.started >= 60_000 {
            return false;
        }
        lease.expires = (now + 3000).min(lease.started + 60_000);
        true
    }

    pub fn end(&self, id: &str, write_muted: impl Fn(&str, bool) -> bool) -> bool {
        let mut leases = self.leases.lock().unwrap();
        let mut orig = self.original.lock().unwrap();
        let Some(lease) = leases.remove(id) else {
            return false;
        };
        Self::restore_locked(&leases, &mut orig, &lease.device, &write_muted);
        true
    }

    pub fn sweep(&self, all: bool, write_muted: &impl Fn(&str, bool) -> bool) {
        let now = now_unix_ms();
        let mut leases = self.leases.lock().unwrap();
        let mut orig = self.original.lock().unwrap();
        let expired: Vec<String> = leases
            .iter()
            .filter(|(_, l)| all || l.expires <= now)
            .map(|(k, _)| k.clone())
            .collect();
        for id in expired {
            leases.remove(&id);
        }
        let devs: Vec<String> = orig.keys().cloned().collect();
        for d in devs {
            Self::restore_locked(&leases, &mut orig, &d, write_muted);
        }
    }

    pub fn abandon_all(&self) -> HashMap<String, bool> {
        let mut leases = self.leases.lock().unwrap();
        let mut orig = self.original.lock().unwrap();
        let copy = orig.clone();
        leases.clear();
        orig.clear();
        copy
    }

    pub fn reopened(&self, device: &str) {
        let mut orig = self.original.lock().unwrap();
        if orig.contains_key(device) {
            orig.insert(device.to_string(), false);
        }
    }

    fn restore_locked(
        leases: &HashMap<String, LeaseEntry>,
        orig: &mut HashMap<String, bool>,
        device: &str,
        write_muted: &impl Fn(&str, bool) -> bool,
    ) {
        if leases.values().any(|l| l.device == device) {
            return;
        }
        if let Some(m) = orig.get(device).copied() {
            if write_muted(device, m) {
                orig.remove(device);
            }
        }
    }
}

pub struct PowerConfirmations {
    pending: Mutex<HashMap<String, (String, i64)>>,
}

impl Default for PowerConfirmations {
    fn default() -> Self {
        Self {
            pending: Mutex::new(HashMap::new()),
        }
    }
}

impl PowerConfirmations {
    pub fn arm(&self, action: &str) -> Result<String, String> {
        let now = now_unix_ms();
        let mut map = self.pending.lock().unwrap();
        map.retain(|_, (_, at)| now - *at <= 6000);
        if map.len() >= 64 {
            return Err("Too many pending confirmations".to_string());
        }
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        map.insert(nonce.clone(), (action.to_string(), now));
        Ok(nonce)
    }

    pub fn consume(&self, nonce: &str, action: &str) -> bool {
        let now = now_unix_ms();
        let mut map = self.pending.lock().unwrap();
        let Some((act, at)) = map.get(nonce) else {
            return false;
        };
        let age = now - *at;
        if act != action || !(1500..=6000).contains(&age) {
            return false;
        }
        map.remove(nonce);
        true
    }
}

// --- ControlTasks ---

struct TaskJob {
    state: Arc<Mutex<String>>,
    output: Arc<Mutex<String>>,
    cancel: Arc<Notify>,
    running: Arc<std::sync::atomic::AtomicBool>,
}

pub struct ControlTasks {
    config: ConfigStore,
    jobs: Mutex<HashMap<String, Arc<TaskJob>>>,
}

impl ControlTasks {
    pub fn new(config: ConfigStore) -> Self {
        Self {
            config,
            jobs: Mutex::new(HashMap::new()),
        }
    }

    pub fn state(&self, id: &str) -> String {
        self.jobs
            .lock()
            .unwrap()
            .get(id)
            .map(|j| j.state.lock().unwrap().clone())
            .unwrap_or_else(|| "Not started".to_string())
    }

    pub fn output(&self, id: &str) -> String {
        self.jobs
            .lock()
            .unwrap()
            .get(id)
            .map(|j| j.output.lock().unwrap().clone())
            .unwrap_or_else(|| "No task output".to_string())
    }

    pub fn stop_if_running(&self, id: &str) {
        if let Some(job) = self.jobs.lock().unwrap().get(id).cloned() {
            if job.running.load(Ordering::Acquire) {
                job.cancel.notify_waiters();
            }
        }
    }

    pub fn stop_all(&self) {
        let jobs: Vec<Arc<TaskJob>> = self.jobs.lock().unwrap().values().cloned().collect();
        for j in jobs {
            j.cancel.notify_waiters();
        }
    }

    pub fn start(&self, action: &DeckAction, stop: bool) -> DeckResult {
        if stop {
            let jobs = self.jobs.lock().unwrap();
            let Some(cur) = jobs.get(&action.id) else {
                return DeckResult::err("This task is not running");
            };
            if !cur.running.load(Ordering::Acquire) {
                return DeckResult::err("This task is not running");
            }
            cur.cancel.notify_waiters();
            return DeckResult::ok();
        }
        {
            let jobs = self.jobs.lock().unwrap();
            if let Some(prev) = jobs.get(&action.id) {
                if prev.running.load(Ordering::Acquire) {
                    return DeckResult::err("This task is already running");
                }
            }
        }
        let cfg = self.config.get();
        let Some(sc) = cfg
            .shortcuts
            .into_iter()
            .find(|s| s.id == action.target && !s.cmd.starts_with("builtin:"))
        else {
            return DeckResult::err("Choose an executable shortcut for this task");
        };

        let job = Arc::new(TaskJob {
            state: Arc::new(Mutex::new("Starting".to_string())),
            output: Arc::new(Mutex::new(String::new())),
            cancel: Arc::new(Notify::new()),
            running: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        });
        self.jobs.lock().unwrap().insert(action.id.clone(), job.clone());

        let timeout = if action.kind == "server" {
            Duration::from_secs(24 * 3600)
        } else {
            Duration::from_secs(30 * 60)
        };
        tokio::spawn(Self::run_job(job, sc, timeout));
        DeckResult::ok()
    }

    async fn run_job(job: Arc<TaskJob>, sc: Shortcut, timeout: Duration) {
        use tokio::io::AsyncReadExt;
        let Some(prog) = hyperdeck_core::helpers::resolve_shortcut_executable(&sc.cmd, sc.cwd.as_deref()) else {
            *job.state.lock().unwrap() = "Failed to start".to_string();
            job.running.store(false, Ordering::Release);
            return;
        };
        let Ok(args) = hyperdeck_core::helpers::shortcut_arguments(sc.args.as_deref(), None) else {
            *job.state.lock().unwrap() = "Failed to start".to_string();
            job.running.store(false, Ordering::Release);
            return;
        };
        let cwd = sc
            .cwd
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(Path::new)
            .filter(|p| p.is_dir())
            .map(|p| p.to_path_buf())
            .unwrap_or_else(std::env::temp_dir);

        let mut cmd = tokio::process::Command::new(prog);
        cmd.args(&args)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(_) => {
                *job.state.lock().unwrap() = "Failed to start".to_string();
                job.running.store(false, Ordering::Release);
                return;
            }
        };
        *job.state.lock().unwrap() = "Running".to_string();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let out_ref = job.output.clone();

        let drain = |mut reader: Option<tokio::process::ChildStdout>,
                     out_buf: Arc<Mutex<String>>| async move {
            let Some(ref mut r) = reader else { return };
            let mut buf = [0u8; 2048];
            while let Ok(n) = r.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                let s = String::from_utf8_lossy(&buf[..n]);
                let mut g = out_buf.lock().unwrap();
                g.push_str(&s);
                if g.len() > 65_536 {
                    let cut = g.len() - 65_536;
                    g.drain(..cut);
                }
            }
        };
        let drain_err = |mut reader: Option<tokio::process::ChildStderr>,
                         out_buf: Arc<Mutex<String>>| async move {
            let Some(ref mut r) = reader else { return };
            let mut buf = [0u8; 2048];
            while let Ok(n) = r.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                let s = String::from_utf8_lossy(&buf[..n]);
                let mut g = out_buf.lock().unwrap();
                g.push_str(&s);
                if g.len() > 65_536 {
                    let cut = g.len() - 65_536;
                    g.drain(..cut);
                }
            }
        };

        let out_h = tokio::spawn(drain(stdout, out_ref.clone()));
        let err_h = tokio::spawn(drain_err(stderr, out_ref));

        let final_state = tokio::select! {
            status = child.wait() => {
                match status {
                    Ok(st) if st.success() => "Completed".to_string(),
                    Ok(st) => format!("Failed ({})", st.code().unwrap_or(-1)),
                    Err(_) => "Failed (-1)".to_string(),
                }
            }
            _ = job.cancel.notified() => {
                let _ = child.kill().await;
                "Stopped".to_string()
            }
            _ = tokio::time::sleep(timeout) => {
                let _ = child.kill().await;
                "Timed out".to_string()
            }
        };
        let _ = tokio::time::timeout(Duration::from_secs(1), out_h).await;
        let _ = tokio::time::timeout(Duration::from_secs(1), err_h).await;
        *job.state.lock().unwrap() = final_state;
        job.running.store(false, Ordering::Release);
    }
}

// --- Sound / Radio Player Process Tracker ---

struct SoundPlayer {
    sounds: Mutex<HashMap<String, Child>>,
    file_cache: Mutex<Option<(i64, Option<(String, String)>)>>,
    stream_cache: Mutex<Option<(i64, Option<(String, String)>)>>,
    on_stopped: Mutex<Option<Arc<dyn Fn(&str) + Send + Sync>>>,
}

impl SoundPlayer {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            sounds: Mutex::new(HashMap::new()),
            file_cache: Mutex::new(None),
            stream_cache: Mutex::new(None),
            on_stopped: Mutex::new(None),
        })
    }

    fn set_on_stopped(&self, cb: Arc<dyn Fn(&str) + Send + Sync>) {
        *self.on_stopped.lock().unwrap() = Some(cb);
    }

    fn resolve_player(&self, is_stream: bool) -> Option<(String, String)> {
        let now = now_unix_ms();
        let cache = if is_stream {
            &self.stream_cache
        } else {
            &self.file_cache
        };
        if let Some((at, ref cached)) = *cache.lock().unwrap() {
            if now - at < PLAYER_CACHE_TTL_MS {
                return cached.clone();
            }
        }
        let found = Self::find_installed(is_stream);
        *cache.lock().unwrap() = Some((now, found.clone()));
        found
    }

    fn find_installed(is_stream: bool) -> Option<(String, String)> {
        for tool in ["ffplay", "mpv", "cvlc", "vlc"] {
            if let Some(p) = find_tool(tool) {
                return Some((tool.to_string(), p.to_string_lossy().into_owned()));
            }
        }
        if !is_stream && cfg!(target_os = "macos") {
            if let Some(p) = find_tool("afplay") {
                return Some(("afplay".to_string(), p.to_string_lossy().into_owned()));
            }
        }
        None
    }

    fn action_state(&self, kind: &str, id: &str) -> Option<&'static str> {
        if kind != "sound" && kind != "radio" {
            return None;
        }
        self.resolve_player(kind == "radio")?;
        let mut g = self.sounds.lock().unwrap();
        Self::reap_finished_locked(&mut g);
        Some(if g.contains_key(id) { "Playing" } else { "Stopped" })
    }

    fn reap_finished_locked(g: &mut HashMap<String, Child>) -> Vec<String> {
        let mut ended = Vec::new();
        let keys: Vec<String> = g.keys().cloned().collect();
        for k in keys {
            if let Some(ch) = g.get_mut(&k) {
                if matches!(ch.try_wait(), Ok(Some(_)) | Err(_)) {
                    g.remove(&k);
                    ended.push(k);
                }
            }
        }
        ended
    }

    fn reap(&self) {
        let ended = {
            let mut g = self.sounds.lock().unwrap();
            Self::reap_finished_locked(&mut g)
        };
        if !ended.is_empty() {
            if let Some(cb) = self.on_stopped.lock().unwrap().clone() {
                for id in ended {
                    cb(&id);
                }
            }
        }
    }

    fn play(&self, id: &str, target: &str, volume: i32) -> Result<(), String> {
        let trimmed = target.trim();
        if trimmed.is_empty() {
            return Err("Playback target is empty".to_string());
        }
        let is_stream = Url::parse(trimmed)
            .ok()
            .is_some_and(|u| u.scheme() == "http" || u.scheme() == "https");
        let file_or_url = if !is_stream {
            let p = Path::new(trimmed);
            if !p.is_file() {
                return Err("Sound file not found".to_string());
            }
            p.canonicalize()
                .map(|c| c.to_string_lossy().into_owned())
                .unwrap_or_else(|_| trimmed.to_string())
        } else {
            trimmed.to_string()
        };

        let Some((kind, exe)) = self.resolve_player(is_stream) else {
            return Err("Install ffplay, mpv, or vlc for audio playback".to_string());
        };
        let vol = volume.clamp(0, 100);
        let norm_vol = format!("{:.2}", vol as f64 / 100.0);

        let mut cmd = Command::new(&exe);
        cmd.current_dir(std::env::temp_dir())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        match kind.as_str() {
            "ffplay" => {
                cmd.args([
                    "-nodisp",
                    "-autoexit",
                    "-vn",
                    "-sn",
                    "-loglevel",
                    "error",
                    "-volume",
                    &vol.to_string(),
                    "-i",
                    &file_or_url,
                ]);
            }
            "mpv" => {
                cmd.args([
                    "--no-config",
                    "--no-terminal",
                    "--no-video",
                    "--really-quiet",
                    &format!("--volume={}", vol),
                    "--",
                    &file_or_url,
                ]);
            }
            "afplay" => {
                cmd.args(["-v", &norm_vol, &file_or_url]);
            }
            _ => {
                cmd.args([
                    "--intf",
                    "dummy",
                    "--no-one-instance",
                    "--play-and-exit",
                    "--no-video",
                    "--quiet",
                    &format!("--gain={}", norm_vol),
                    "--",
                    &file_or_url,
                ]);
            }
        }
        let mut g = self.sounds.lock().unwrap();
        Self::stop_locked(&mut g, Some(id));
        let child = cmd.spawn().map_err(|_| "Could not start audio player".to_string())?;
        g.insert(id.to_string(), child);
        Ok(())
    }

    fn stop(&self, id: Option<&str>) {
        let mut g = self.sounds.lock().unwrap();
        Self::stop_locked(&mut g, id);
    }

    fn stop_locked(g: &mut HashMap<String, Child>, id: Option<&str>) {
        let keys: Vec<String> = g
            .keys()
            .filter(|k| id.is_none_or(|target| k.as_str() == target))
            .cloned()
            .collect();
        for k in keys {
            if let Some(mut ch) = g.remove(&k) {
                let _ = ch.kill();
                let _ = ch.wait();
            }
        }
    }
}

// --- ControlDeck ---

struct RadioTracker {
    active_radios: HashSet<String>,
    last_radio_id: Option<String>,
    started_at: i64,
    elapsed_ms: i64,
}

pub struct ControlDeck {
    config: ConfigStore,
    #[cfg(target_os = "macos")]
    audio: Arc<AudioControl>,
    #[cfg(target_os = "macos")]
    apps: Arc<AppCatalog>,
    media: Arc<MediaMonitor>,
    spotify: Arc<SpotifyControl>,
    plex: Arc<PlexControl>,
    obs: Arc<ObsMonitor>,
    #[allow(dead_code)]
    push: PushStore,
    run_shortcut: ShortcutRunFn,
    run_builtin: BuiltinCmdFn,
    send_keys: KeysFn,
    type_text: TextFn,
    tasks: ControlTasks,
    ptt: MicrophoneLeases,
    ptt_gate: Mutex<()>,
    panic_pending: Mutex<HashSet<String>>,
    mics_to_reopen: Mutex<HashSet<String>>,
    mics_recorded: AtomicI64,
    power: PowerConfirmations,
    profiles_gate: AsyncMutex<()>,
    levels_cache: Mutex<Option<(i64, MeterLevels)>>,
    audio_cache: Mutex<Option<(i64, DeckAudio)>>,
    sleep: Mutex<HashMap<String, i64>>,
    logos: RadioLogoCache,
    radio_gate: Mutex<()>,
    radio_state: Mutex<RadioTracker>,
    focus_gate: AsyncMutex<()>,
    sound_player: Arc<SoundPlayer>,
    action_results: Mutex<HashMap<String, String>>,
    shutdown: Arc<Notify>,
}

impl ControlDeck {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: ConfigStore,
        #[cfg(target_os = "macos")] audio: Arc<AudioControl>,
        #[cfg(target_os = "macos")] apps: Arc<AppCatalog>,
        media: Arc<MediaMonitor>,
        spotify: Arc<SpotifyControl>,
        plex: Arc<PlexControl>,
        obs: Arc<ObsMonitor>,
        push: PushStore,
        run_shortcut: ShortcutRunFn,
        run_builtin: BuiltinCmdFn,
        send_keys: KeysFn,
        type_text: TextFn,
    ) -> Arc<Self> {
        let sound_player = SoundPlayer::new();
        let deck = Arc::new(Self {
            config: config.clone(),
            #[cfg(target_os = "macos")]
            audio,
            #[cfg(target_os = "macos")]
            apps,
            media,
            spotify,
            plex,
            obs,
            push,
            run_shortcut,
            run_builtin,
            send_keys,
            type_text,
            tasks: ControlTasks::new(config),
            ptt: MicrophoneLeases::default(),
            ptt_gate: Mutex::new(()),
            panic_pending: Mutex::new(HashSet::new()),
            mics_to_reopen: Mutex::new(HashSet::new()),
            mics_recorded: AtomicI64::new(0),
            power: PowerConfirmations::default(),
            profiles_gate: AsyncMutex::new(()),
            levels_cache: Mutex::new(None),
            audio_cache: Mutex::new(None),
            sleep: Mutex::new(HashMap::new()),
            logos: RadioLogoCache::default(),
            radio_gate: Mutex::new(()),
            radio_state: Mutex::new(RadioTracker {
                active_radios: HashSet::new(),
                last_radio_id: None,
                started_at: 0,
                elapsed_ms: 0,
            }),
            focus_gate: AsyncMutex::new(()),
            sound_player: sound_player.clone(),
            action_results: Mutex::new(HashMap::new()),
            shutdown: Arc::new(Notify::new()),
        });
        let weak = Arc::downgrade(&deck);
        sound_player.set_on_stopped(Arc::new(move |id| {
            if let Some(d) = weak.upgrade() {
                d.on_sound_stopped(id);
            }
        }));
        deck
    }

    pub fn stop(&self) {
        self.shutdown.notify_waiters();
    }

    fn invalidate(&self) {
        *self.audio_cache.lock().unwrap() = None;
    }

    fn native_audio(&self) -> DeckAudio {
        #[cfg(target_os = "macos")]
        {
            let snap = self.audio.snapshot();
            let list = AudioControl::list_devices();
            let mic_muted_override = AudioControl::mic_muted();
            let (devices, defaults) = build_macos_deck_devices(
                &list,
                snap.as_ref().map(|s| (s.volume, s.muted, s.can_control)),
                mic_muted_override,
            );
            if devices.is_empty() {
                if let Some(a) = snap {
                    return DeckAudio {
                        available: true,
                        error: None,
                        devices: vec![DeckDevice {
                            id: "default".to_string(),
                            name: "System output".to_string(),
                            direction: "output".to_string(),
                            default: true,
                            volume: a.volume,
                            muted: a.muted,
                            peak: 0.0,
                            channels: 1,
                            can_control: a.can_control,
                            channel_volumes: None,
                        }],
                        sessions: Vec::new(),
                        defaults: None,
                    };
                }
                return DeckAudio {
                    available: false,
                    error: Some("Audio backend is unavailable".to_string()),
                    devices: Vec::new(),
                    sessions: Vec::new(),
                    defaults: None,
                };
            }
            return DeckAudio {
                available: true,
                error: None,
                devices,
                sessions: Vec::new(),
                defaults: Some(defaults),
            };
        }
        #[cfg(not(target_os = "macos"))]
        {
            DeckAudio {
                available: false,
                error: Some("Audio backend is unavailable".to_string()),
                ..Default::default()
            }
        }
    }

    fn cached_audio(&self) -> DeckAudio {
        let now = now_unix_ms();
        let mut g = self.audio_cache.lock().unwrap();
        if let Some((at, ref a)) = *g {
            if now - at < 400 {
                return a.clone();
            }
        }
        let fresh = self.native_audio();
        *g = Some((now, fresh.clone()));
        fresh
    }

    fn set_device(&self, id: &str, volume: Option<i32>, muted: Option<bool>) -> bool {
        self.set_device_dir(id, None, volume, muted)
    }

    fn set_device_dir(
        &self,
        id: &str,
        direction: Option<&str>,
        volume: Option<i32>,
        muted: Option<bool>,
    ) -> bool {
        #[cfg(target_os = "macos")]
        {
            let audio_snap = self.cached_audio();
            let (prefix_dir, raw_id) = parse_prefixed_device_id(id);
            let dir_hint = parse_direction_hint(direction).or(prefix_dir);
            let dev = audio_snap.devices.iter().find(|d| {
                let matches_id = d.id == id || parse_prefixed_device_id(&d.id).1 == raw_id;
                matches_id && dir_hint.is_none_or(|is_in| (d.direction == "input") == is_in)
            });
            let Some(dev) = dev else {
                return false;
            };
            let is_input = dir_hint.unwrap_or_else(|| dev.direction == "input");
            let ok = self
                .audio
                .set_device_state(raw_id, Some(is_input), volume, muted);
            self.invalidate();
            ok
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (id, direction, volume, muted);
            false
        }
    }

    fn set_default_device(&self, id: &str, is_input_hint: Option<bool>) -> bool {
        #[cfg(target_os = "macos")]
        {
            let a = self.cached_audio();
            let (prefix_dir, raw_id) = parse_prefixed_device_id(id);
            let is_input = is_input_hint.or(prefix_dir).unwrap_or_else(|| {
                a.devices
                    .iter()
                    .find(|d| d.id == id || parse_prefixed_device_id(&d.id).1 == raw_id)
                    .is_some_and(|d| d.direction == "input")
            });
            let ok = AudioControl::set_default_device(raw_id, is_input);
            self.invalidate();
            if ok && !is_input {
                self.audio.refresh_after_switch();
            }
            ok
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (id, is_input_hint);
            false
        }
    }

    pub fn levels(&self) -> MeterLevels {
        let now = now_unix_ms();
        let mut cache = self.levels_cache.lock().unwrap();
        if let Some((at, ref val)) = *cache {
            if now - at < LEVELS_CACHE_MS {
                return val.clone();
            }
        }
        let a = self.native_audio();
        let val = MeterLevels {
            devices: a
                .devices
                .into_iter()
                .map(|d| MeterLevel { id: d.id, peak: d.peak })
                .collect(),
            sessions: Vec::new(),
        };
        *cache = Some((now_unix_ms(), val.clone()));
        val
    }

    pub async fn snapshot(&self, _levels: bool) -> Value {
        let c = self.config.get();
        let media = match self.media.snapshot() {
            Some(m) => vec![DeckMedia {
                id: "current".to_string(),
                name: m.app,
                title: m.title,
                playing: m.playing,
                position: m.pos_ms,
                duration: m.dur_ms,
                can_seek: m.can_seek,
                can_shuffle: false,
                can_repeat: false,
                shuffle: false,
                repeat: "None".to_string(),
            }],
            None => Vec::new(),
        };
        let sleep: Vec<Value> = self
            .sleep
            .lock()
            .unwrap()
            .iter()
            .map(|(id, at)| json!({ "id": id, "at": at }))
            .collect();
        let mut actions: Vec<DeckItem> = c
            .controls
            .actions
            .iter()
            .filter(|a| a.enabled)
            .map(|a| self.describe_action(a, &c))
            .collect();
        #[cfg(target_os = "macos")]
        {
            let dock_flags = MacDock::widget_flags(&c);
            if dock_flags.enabled {
                let cfg_clone = c.clone();
                let apps_clone = self.apps.clone();
                if let Ok(dock_snap) =
                    tokio::task::spawn_blocking(move || MacDock::snapshot(&cfg_clone, &apps_clone))
                        .await
                {
                    let existing: HashSet<String> = actions.iter().map(|a| a.id.clone()).collect();
                    for item in dock_snapshot_to_deck_items(&dock_snap, dock_flags.show_prefs) {
                        if !existing.contains(&item.id) {
                            actions.push(item);
                        }
                    }
                }
            }
        }
        let shortcuts: Vec<DeckItem> = c.shortcuts.iter().map(Self::describe_shortcut).collect();
        let profiles: Vec<DeckItem> = c
            .controls
            .profiles
            .iter()
            .map(|p| DeckItem {
                id: p.id.clone(),
                name: p.label.clone(),
                kind: "profile".to_string(),
                state: None,
                available: true,
                rev: None,
            })
            .collect();

        json!({
            "platform": AppPaths::os_name(),
            "audio": self.cached_audio(),
            "media": media,
            "mediaError": Value::Null,
            "monitors": Vec::<DeckMonitor>::new(),
            "powerPlans": Vec::<DeckItem>::new(),
            "midi": Vec::<DeckItem>::new(),
            "hardwareLoading": false,
            "actions": actions,
            "shortcuts": shortcuts,
            "profiles": profiles,
            "allowListening": false,
            "allowPower": c.controls.allow_power,
            "ducking": false,
            "micsToUnmute": self.mics_to_unmute(),
            "sleep": sleep,
        })
    }

    fn describe_shortcut(s: &Shortcut) -> DeckItem {
        let kind = match s.cmd.as_str() {
            "builtin:keys" => "keys",
            "builtin:text" => "text",
            "builtin:macro" => "macro",
            c if c.starts_with("builtin:") => "shortcut",
            _ => "app",
        };
        DeckItem {
            id: s.id.clone(),
            name: s.label.clone(),
            kind: kind.to_string(),
            state: None,
            available: true,
            rev: None,
        }
    }

    fn describe_action(&self, action: &DeckAction, cfg: &AgentConfig) -> DeckItem {
        let mut state = if action.kind == "task" || action.kind == "server" {
            Some(self.tasks.state(&action.id))
        } else {
            self.action_results
                .lock()
                .unwrap()
                .get(&action.id)
                .cloned()
        };
        let mut available = true;
        if action.kind == "sound" || action.kind == "radio" {
            if action.kind == "radio" {
                let st = self.sound_player.action_state("radio", &action.id);
                if st.is_some_and(|x| x != "Playing") {
                    self.on_sound_stopped_core(&action.id);
                }
                state = st.map(str::to_string);
            } else {
                state = self
                    .sound_player
                    .action_state("sound", &action.id)
                    .map(str::to_string);
            }
            available = state.is_some();
            if state.is_none() {
                state = Some("Install ffplay, mpv, or vlc".to_string());
            }
        } else if action.kind == "workflow" && find_tool("gh").is_none() {
            available = false;
            state = Some("Install GitHub CLI".to_string());
        } else if action.kind == "playlist"
            && cfg
                .controls
                .spotify_client_id
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
            && cfg
                .controls
                .spotify_token
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
        {
            available = false;
            state = Some("Connect Spotify in desktop settings".to_string());
        } else if action.kind == "plex-playlist"
            && (cfg
                .controls
                .plex_url
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
                || cfg
                    .controls
                    .plex_token
                    .as_deref()
                    .is_none_or(|s| s.trim().is_empty()))
        {
            available = false;
            state = Some("Connect Plex in desktop settings".to_string());
        } else if matches!(
            action.kind.as_str(),
            "app" | "project" | "shortcut" | "focus"
        ) {
            let sc = cfg.shortcuts.iter().find(|s| s.id == action.target);
            available = sc.is_some();
            state = Some(if sc.is_none() {
                "Shortcut is missing".to_string()
            } else {
                "Ready".to_string()
            });
        } else if matches!(
            action.kind.as_str(),
            "midi" | "mixer" | "mixer-mute" | "audio-route" | "service"
        ) {
            available = false;
            state = Some("Unavailable".to_string());
        }

        let rev = if action.kind == "radio" {
            let full = RadioLogoCache::cache_key(action, cfg.controls.allow_online_radio_logos);
            Some(full[..12].to_string())
        } else {
            None
        };
        DeckItem {
            id: action.id.clone(),
            name: action.label.clone(),
            kind: action.kind.clone(),
            state,
            available,
            rev,
        }
    }

    pub fn capture_profile(&self) -> Result<DeckProfile, String> {
        let a = self.native_audio();
        if !a.available {
            return Err("Audio is unavailable".to_string());
        }
        Ok(DeckProfile {
            id: format!("profile-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]),
            label: "Audio profile".to_string(),
            defaults: a.defaults.unwrap_or_default(),
            levels: a
                .devices
                .into_iter()
                .filter(|d| d.can_control)
                .map(|d| DeckLevel {
                    kind: "device".to_string(),
                    id: d.id,
                    volume: d.volume,
                    muted: d.muted,
                })
                .collect(),
            actions: Vec::new(),
            output: None,
            input: None,
        })
    }

    pub fn task_output(&self, id: &str) -> String {
        self.tasks.output(id)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn act(
        &self,
        kind: &str,
        id: Option<&str>,
        op: Option<&str>,
        direction: Option<&str>,
        value: Option<i32>,
        muted: Option<bool>,
        lease: Option<&str>,
    ) -> DeckResult {
        let id = id.unwrap_or("");
        let op = op.unwrap_or("");
        if id.len() > 2048 || op.len() > 64 || lease.is_some_and(|l| l.len() > 64) {
            return DeckResult::err("Invalid control request");
        }
        match kind {
            "device" => {
                if value.is_none() && muted.is_none() {
                    return DeckResult::err("Choose a volume or mute state");
                }
                let a = self.cached_audio();
                let dir_hint = parse_direction_hint(direction);
                if !a.devices.iter().any(|d| {
                    d.id == id
                        && d.can_control
                        && dir_hint.is_none_or(|is_in| (d.direction == "input") == is_in)
                }) || value.is_some_and(|v| !(0..=100).contains(&v))
                {
                    return DeckResult::err("Audio device is unavailable");
                }
                let ok = if muted.is_some() {
                    let _g = self.ptt_gate.lock().unwrap();
                    let ok = self.set_device_dir(id, direction, value, muted);
                    if ok {
                        self.panic_pending.lock().unwrap().remove(id);
                        self.mics_to_reopen.lock().unwrap().remove(id);
                    }
                    ok
                } else {
                    self.set_device_dir(id, direction, value, muted)
                };
                self.invalidate();
                DeckResult {
                    ok,
                    error: (!ok).then(|| "This control is unavailable on the selected device".to_string()),
                    lease: None,
                    mics: None,
                    camera: None,
                }
            }
            "default" => {
                if !matches!(op, "" | "all" | "media" | "communications" | "console") {
                    return DeckResult::err("Unknown audio role");
                }
                let is_input_hint = parse_direction_hint(direction);
                let ok = self.set_default_device(id, is_input_hint);
                DeckResult {
                    ok,
                    error: (!ok).then(|| "Audio device is unavailable".to_string()),
                    lease: None,
                    mics: None,
                    camera: None,
                }
            }
            "media" => {
                if matches!(op, "next" | "prev" | "playpause") {
                    let _focus = self.focus_gate.lock().await;
                    let was_playing = self
                        .media
                        .snapshot()
                        .is_some_and(|m| m.playing);
                    let ok = if id == "current" {
                        self.media
                            .control(op, value.map(|v| v as i64))
                            .await
                    } else {
                        false
                    };
                    if ok && (op == "next" || op == "prev" || (op == "playpause" && !was_playing)) {
                        self.stop_all_radios(None, true);
                    }
                    return DeckResult {
                        ok,
                        error: (!ok).then(|| "Media control unavailable".to_string()),
                        lease: None,
                        mics: None,
                        camera: None,
                    };
                }
                let ok = if id == "current" {
                    if op == "pause" {
                        self.media.pause().await
                    } else {
                        self.media
                            .control(op, value.map(|v| v as i64))
                            .await
                    }
                } else {
                    false
                };
                DeckResult {
                    ok,
                    error: (!ok).then(|| "Media control unavailable".to_string()),
                    lease: None,
                    mics: None,
                    camera: None,
                }
            }
            "ptt" => {
                let _g = self.ptt_gate.lock().unwrap();
                self.retry_panic_mutes_locked();
                if op == "begin" {
                    if self.panic_pending.lock().unwrap().contains(id) {
                        return DeckResult::err("Microphone is unavailable");
                    }
                    let tok = self.ptt.begin(
                        id,
                        |dev| {
                            self.native_audio()
                                .devices
                                .into_iter()
                                .find(|d| d.id == dev && d.direction == "input")
                                .map(|d| d.muted)
                        },
                        |dev, m| self.set_device(dev, None, Some(m)),
                    );
                    return match tok {
                        Some(l) => DeckResult {
                            ok: true,
                            error: None,
                            lease: Some(l),
                            mics: None,
                            camera: None,
                        },
                        None => DeckResult::err("Microphone is unavailable"),
                    };
                }
                let ok = match lease {
                    Some(l) if op == "renew" => {
                        self.ptt.renew(l, |dev, m| self.set_device(dev, None, Some(m)))
                    }
                    Some(l) if op == "end" => {
                        self.ptt.end(l, |dev, m| self.set_device(dev, None, Some(m)))
                    }
                    _ => false,
                };
                DeckResult {
                    ok,
                    error: (!ok).then(|| "Microphone lease expired".to_string()),
                    lease: None,
                    mics: None,
                    camera: None,
                }
            }
            "profile" => self.apply_profile(id).await,
            "duck" => DeckResult::ok(),
            "sleep" => {
                if value.is_some_and(|v| v > 0) && self.media.snapshot().is_none() {
                    return DeckResult::err("Select an active media player");
                }
                let mut sl = self.sleep.lock().unwrap();
                if value.is_none_or(|v| v <= 0) {
                    sl.remove(id);
                } else {
                    let mins = value.unwrap().clamp(1, 360) as i64;
                    sl.insert(id.to_string(), now_unix_ms() + mins * 60_000);
                }
                DeckResult::ok()
            }
            "panic" => {
                let a = self.native_audio();
                let ctrl: Vec<DeckDevice> =
                    a.devices.into_iter().filter(|d| d.can_control).collect();
                if !a.available || ctrl.is_empty() {
                    return DeckResult::err("Audio is unavailable");
                }
                let _g = self.ptt_gate.lock().unwrap();
                let held = self.ptt.abandon_all();
                let at_rest = self.mic_mutes();
                self.mics_recorded.fetch_add(1, Ordering::AcqRel);
                let mut ok = true;
                for d in ctrl {
                    if d.direction == "input" && Self::open_at_rest(&d.id, &held, &at_rest) {
                        self.mics_to_reopen.lock().unwrap().insert(d.id.clone());
                    }
                    let muted_now = self.set_device(&d.id, None, Some(true));
                    if muted_now {
                        self.panic_pending.lock().unwrap().remove(&d.id);
                    } else if d.direction == "input" {
                        self.panic_pending.lock().unwrap().insert(d.id.clone());
                    }
                    ok &= muted_now;
                }
                self.invalidate();
                DeckResult {
                    ok,
                    error: (!ok).then(|| "Some audio devices could not be muted".to_string()),
                    lease: None,
                    mics: None,
                    camera: None,
                }
            }
            "mics-camera-off" => self.mics_camera_off().await,
            "mics-on" => self.mics_on(),
            "sound-stop" => {
                if id.is_empty() {
                    self.stop_all_radios(None, true);
                    self.sound_player.stop(None);
                } else {
                    self.stop_radio(id, true);
                }
                DeckResult::ok()
            }
            "action" => self.run_action(id, op, value).await,
            "power-arm" => {
                if !self.config.get().controls.allow_power
                    || !matches!(id, "sleep" | "restart" | "shutdown")
                {
                    return DeckResult::err("Enable power controls in desktop settings");
                }
                match self.power.arm(id) {
                    Ok(l) => DeckResult {
                        ok: true,
                        error: None,
                        lease: Some(l),
                        mics: None,
                        camera: None,
                    },
                    Err(e) => DeckResult::err(e),
                }
            }
            "power" => {
                if !self.config.get().controls.allow_power
                    || !lease.is_some_and(|l| self.power.consume(l, id))
                {
                    return DeckResult::err("Hold the power button to confirm");
                }
                let ok = self.run_mac_power(id).await;
                DeckResult {
                    ok,
                    error: (!ok).then(|| "Power control unavailable".to_string()),
                    lease: None,
                    mics: None,
                    camera: None,
                }
            }
            "lock" | "monitor-off" => {
                let cfg = self.config.get();
                let cmd = format!("builtin:{}", kind);
                let res = (self.run_builtin)(&cfg, &cmd);
                DeckResult {
                    ok: res.is_ok(),
                    error: res.err(),
                    lease: None,
                    mics: None,
                    camera: None,
                }
            }
            _ => DeckResult::err("Unknown control action"),
        }
    }

    async fn run_mac_power(&self, action: &str) -> bool {
        let script = match action {
            "sleep" => "tell application \"System Events\" to sleep",
            "restart" => "tell application \"System Events\" to restart",
            "shutdown" => "tell application \"System Events\" to shut down",
            _ => return false,
        };
        run_tool("osascript", &["-e", script], Duration::from_secs(5), None, &[])
            .await
            .is_ok_and(|o| o.exit_code == 0)
    }

    fn mic_mutes(&self) -> HashMap<String, bool> {
        let a = self.native_audio();
        if !a.available {
            return HashMap::new();
        }
        a.devices
            .into_iter()
            .filter(|d| d.direction == "input")
            .map(|d| (d.id, d.muted))
            .collect()
    }

    fn open_at_rest(
        id: &str,
        held: &HashMap<String, bool>,
        at_rest: &HashMap<String, bool>,
    ) -> bool {
        if let Some(&muted_before_hold) = held.get(id) {
            !muted_before_hold
        } else {
            at_rest.get(id).is_some_and(|&muted| !muted)
        }
    }

    fn retry_panic_mutes_locked(&self) {
        let pending: Vec<String> = self.panic_pending.lock().unwrap().iter().cloned().collect();
        for id in pending {
            if self.set_device(&id, None, Some(true)) {
                self.panic_pending.lock().unwrap().remove(&id);
            }
        }
    }

    fn mics_to_unmute(&self) -> usize {
        let (ids, recorded) = {
            let _g = self.ptt_gate.lock().unwrap();
            let ids: Vec<String> = self.mics_to_reopen.lock().unwrap().iter().cloned().collect();
            let rec = self.mics_recorded.load(Ordering::Acquire);
            (ids, rec)
        };
        if ids.is_empty() {
            return 0;
        }
        let a = self.cached_audio();
        if !a.available {
            return 0;
        }
        let present: HashSet<String> = a
            .devices
            .into_iter()
            .filter(|d| d.can_control && d.direction == "input" && ids.contains(&d.id))
            .map(|d| d.id)
            .collect();
        if present.len() < ids.len() {
            let _g = self.ptt_gate.lock().unwrap();
            if recorded == self.mics_recorded.load(Ordering::Acquire) {
                let mut reopen = self.mics_to_reopen.lock().unwrap();
                for id in &ids {
                    if !present.contains(id) {
                        reopen.remove(id);
                    }
                }
            }
        }
        present.len()
    }

    async fn mics_camera_off(&self) -> DeckResult {
        let a = self.native_audio();
        let mics: Vec<DeckDevice> = if a.available {
            a.devices
                .into_iter()
                .filter(|d| d.can_control && d.direction == "input")
                .collect()
        } else {
            Vec::new()
        };

        let mic_state = if mics.is_empty() {
            "unavailable"
        } else {
            let mut all = true;
            let _g = self.ptt_gate.lock().unwrap();
            let held = self.ptt.abandon_all();
            let at_rest = self.mic_mutes();
            self.mics_recorded.fetch_add(1, Ordering::AcqRel);
            for mic in &mics {
                if Self::open_at_rest(&mic.id, &held, &at_rest) {
                    self.mics_to_reopen.lock().unwrap().insert(mic.id.clone());
                }
                let muted_now = self.set_device(&mic.id, None, Some(true));
                if muted_now {
                    self.panic_pending.lock().unwrap().remove(&mic.id);
                } else {
                    self.panic_pending.lock().unwrap().insert(mic.id.clone());
                }
                all &= muted_now;
            }
            if all { "muted" } else { "pending" }
        };

        let cam_res = self.obs.stop_virtual_cam().await;
        let camera_state = match cam_res {
            VirtualCameraStop::Stopped => "stopped",
            VirtualCameraStop::AlreadyOff => "off",
            VirtualCameraStop::NotConnected => "not-connected",
            VirtualCameraStop::Failed => "failed",
        };
        let ok = mic_state == "muted"
            && matches!(
                cam_res,
                VirtualCameraStop::Stopped | VirtualCameraStop::AlreadyOff
            );
        let mic_text = match mic_state {
            "muted" => "Microphones muted",
            "pending" => "A microphone could not be muted; retrying",
            _ => "No microphone could be muted",
        };
        let camera_text = match camera_state {
            "stopped" => "OBS virtual camera stopped",
            "off" => "OBS virtual camera was already off",
            "not-connected" => "Camera not turned off: OBS is not connected",
            _ => "Camera not turned off: OBS did not stop the virtual camera",
        };
        DeckResult {
            ok,
            error: (!ok).then(|| format!("{} · {}", mic_text, camera_text)),
            lease: None,
            mics: Some(mic_state.to_string()),
            camera: Some(camera_state.to_string()),
        }
    }

    fn mics_on(&self) -> DeckResult {
        let _g = self.ptt_gate.lock().unwrap();
        let a = self.native_audio();
        if !a.available {
            return DeckResult {
                ok: false,
                error: Some("Audio is unavailable".to_string()),
                lease: None,
                mics: Some("failed".to_string()),
                camera: None,
            };
        }
        let mics: Vec<DeckDevice> = {
            let mut reopen = self.mics_to_reopen.lock().unwrap();
            let list: Vec<DeckDevice> = a
                .devices
                .into_iter()
                .filter(|d| d.can_control && d.direction == "input" && reopen.contains(&d.id))
                .collect();
            let ids: HashSet<String> = list.iter().map(|m| m.id.clone()).collect();
            reopen.retain(|id| ids.contains(id));
            list
        };
        if mics.is_empty() {
            return DeckResult {
                ok: false,
            error: Some("No microphone muted by HyperDeck to unmute".to_string()),
                lease: None,
                mics: Some("none".to_string()),
                camera: None,
            };
        }
        let mut all = true;
        for mic in &mics {
            self.panic_pending.lock().unwrap().remove(&mic.id);
            let opened = self.set_device(&mic.id, None, Some(false));
            if opened {
                self.mics_to_reopen.lock().unwrap().remove(&mic.id);
                self.ptt.reopened(&mic.id);
            }
            all &= opened;
        }
        self.invalidate();
        DeckResult {
            ok: all,
            error: (!all).then(|| "A microphone could not be unmuted".to_string()),
            lease: None,
            mics: Some(if all { "unmuted" } else { "failed" }.to_string()),
            camera: None,
        }
    }

    async fn apply_profile(&self, id: &str) -> DeckResult {
        let profile = self
            .config
            .get()
            .controls
            .profiles
            .into_iter()
            .find(|p| p.id == id);
        let Some(profile) = profile else {
            return DeckResult::err("No such profile");
        };
        let _g = self.profiles_gate.lock().await;
        let before = self.cached_audio();
        for level in &profile.levels {
            if level.kind == "device"
                && !before
                    .devices
                    .iter()
                    .any(|d| d.id == level.id && d.can_control)
                || !(0..=100).contains(&level.volume)
            {
                return DeckResult::err(
                    "A profile's audio target is unavailable; refresh the profile in desktop settings",
                );
            }
        }
        for level in &profile.levels {
            if level.kind == "device" && !self.set_device(&level.id, Some(level.volume), Some(level.muted)) {
                return DeckResult::err("Profile could not be applied completely");
            }
        }
        if let Some(ref out) = profile.output {
            if !out.is_empty() && !self.set_default_device(out, Some(false)) {
                return DeckResult::err("Profile output is unavailable");
            }
        }
        if let Some(ref inp) = profile.input {
            if !inp.is_empty() && !self.set_default_device(inp, Some(true)) {
                return DeckResult::err("Profile microphone is unavailable");
            }
        }
        let configured_actions = self.config.get().controls.actions;
        for act_id in &profile.actions {
            if !act_id.starts_with("shortcut:")
                && configured_actions
                    .iter()
                    .find(|a| &a.id == act_id)
                    .is_some_and(|a| !a.enabled)
            {
                continue;
            }
            let res = self.run_action(act_id, "", None).await;
            if !res.ok {
                return res;
            }
        }
        self.invalidate();
        DeckResult::ok()
    }

    pub fn stop_disabled_controls(&self) {
        for a in self.config.get().controls.actions {
            if a.enabled {
                continue;
            }
            match a.kind.as_str() {
                "radio" => self.stop_radio(&a.id, true),
                "sound" => self.sound_player.stop(Some(&a.id)),
                "task" | "server" => self.tasks.stop_if_running(&a.id),
                _ => {}
            }
        }
        self.invalidate();
    }

    async fn run_action(&self, id: &str, op: &str, value: Option<i32>) -> DeckResult {
        let c = self.config.get();
        if let Some(sc_id) = id.strip_prefix("shortcut:") {
            let ok = (self.run_shortcut)(&c, sc_id);
            return DeckResult {
                ok: ok.is_ok(),
                error: ok.err(),
                lease: None,
                mics: None,
                camera: None,
            };
        }
        #[cfg(target_os = "macos")]
        if id == "dock:autohide" || id == "dock:magnification" || id.starts_with("dock:app:") {
            let (dock_action, dock_target): (&'static str, Option<String>) = if id == "dock:autohide"
            {
                ("autohide", None)
            } else if id == "dock:magnification" {
                ("magnification", None)
            } else {
                let app_id = id.strip_prefix("dock:app:").unwrap_or("");
                let act = match op {
                    "hide" => "hide",
                    "unhide" => "unhide",
                    "quit" => "quit",
                    _ => "focus",
                };
                (act, Some(app_id.to_string()))
            };
            let cfg_clone = c.clone();
            let apps_clone = self.apps.clone();
            let res = tokio::task::spawn_blocking(move || {
                MacDock::act(
                    &cfg_clone,
                    &apps_clone,
                    dock_action,
                    dock_target.as_deref(),
                    None,
                    None,
                )
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
            return match res {
                Ok(()) => DeckResult::ok(),
                Err(e) => DeckResult::err(e),
            };
        }
        let Some(action) = c.controls.actions.iter().find(|a| a.id == id).cloned() else {
            return DeckResult::err("Choose a configured control in desktop settings");
        };
        if !action.enabled
            && !(op == "stop" && matches!(action.kind.as_str(), "task" | "server" | "sound" | "radio"))
        {
            return DeckResult::err("Control is disabled");
        }
        match action.kind.as_str() {
            "task" | "server" => self.tasks.start(&action, op == "stop"),
            "shortcut" | "macro" | "snippet" | "meeting" | "discord" | "project" | "app"
            | "focus" => {
                let res = (self.run_shortcut)(&c, &action.target);
                DeckResult {
                    ok: res.is_ok(),
                    error: res.err().map(|_| "Configured shortcut failed".to_string()),
                    lease: None,
                    mics: None,
                    camera: None,
                }
            }
            "keys" => {
                let res = (self.send_keys)(&action.target);
                DeckResult {
                    ok: res.is_ok(),
                    error: res.err(),
                    lease: None,
                    mics: None,
                    camera: None,
                }
            }
            "text" => {
                let res = (self.type_text)(&action.target);
                DeckResult {
                    ok: res.is_ok(),
                    error: res.err(),
                    lease: None,
                    mics: None,
                    camera: None,
                }
            }
            "sound" => {
                if op == "stop" {
                    self.sound_player.stop(Some(&action.id));
                    DeckResult::ok()
                } else {
                    match self.sound_player.play(&action.id, &action.target, action.value) {
                        Ok(()) => DeckResult::ok(),
                        Err(e) => DeckResult::err(e),
                    }
                }
            }
            "radio" => {
                let _focus = self.focus_gate.lock().await;
                if op == "stop" || (op == "toggle" && self.is_radio_playing(&action.id)) {
                    self.stop_radio(&action.id, true);
                    return DeckResult::ok();
                }
                let current = self
                    .config
                    .get()
                    .controls
                    .actions
                    .into_iter()
                    .find(|a| a.kind == "radio" && a.id == action.id);
                let Some(cur) = current else {
                    return DeckResult::err("Choose a configured control in desktop settings");
                };
                if !cur.enabled {
                    return DeckResult::err("Control is disabled");
                }
                let started = self.start_radio_and_pause_media(&cur).await;
                DeckResult {
                    ok: started,
                    error: (!started).then(|| "Radio stream is unavailable".to_string()),
                    lease: None,
                    mics: None,
                    camera: None,
                }
            }
            "osc" => {
                let val = value.unwrap_or(action.value);
                match send_osc(action.device.as_deref().unwrap_or(""), &action.target, val).await
                {
                    Ok(()) => DeckResult::ok(),
                    Err(e) => DeckResult::err(e),
                }
            }
            "workflow" => self.run_workflow(&action).await,
            "playlist" => {
                let _focus = self.focus_gate.lock().await;
                let res = self.spotify.act("playlist", Some(&action.id)).await;
                if res.ok {
                    self.stop_all_radios(None, true);
                }
                DeckResult {
                    ok: res.ok,
                    error: res.error,
                    lease: None,
                    mics: None,
                    camera: None,
                }
            }
            "plex-playlist" => {
                let _focus = self.focus_gate.lock().await;
                let res = self.plex.act("playlist", Some(&action.id)).await;
                if res.ok {
                    self.stop_all_radios(None, true);
                }
                DeckResult {
                    ok: res.ok,
                    error: res.error,
                    lease: None,
                    mics: None,
                    camera: None,
                }
            }
            _ => DeckResult::err("Integration is unavailable or requires setup on the computer"),
        }
    }

    async fn run_workflow(&self, action: &DeckAction) -> DeckResult {
        let wf = action.argument.as_deref().unwrap_or("");
        if !GH_REPO_RE.is_match(&action.target) || !GH_WORKFLOW_RE.is_match(wf) {
            return DeckResult::err("Configure a repository and workflow filename");
        }
        let Some(gh) = find_tool("gh") else {
            return DeckResult::err("Install and sign in to GitHub CLI on the computer");
        };
        let mut args = vec!["workflow", "run", wf, "--repo", &action.target];
        if let Some(ref branch) = action.device {
            if !branch.trim().is_empty() {
                args.push("--ref");
                args.push(branch.trim());
            }
        }
        let ok = run_tool(
            &gh.to_string_lossy(),
            &args,
            Duration::from_secs(20),
            None,
            &[],
        )
        .await
        .is_ok_and(|o| o.exit_code == 0);
        self.action_results.lock().unwrap().insert(
            action.id.clone(),
            if ok { "Workflow dispatched" } else { "Dispatch failed" }.to_string(),
        );
        DeckResult {
            ok,
            error: (!ok).then(|| {
                "GitHub refused the workflow; check the computer's GitHub CLI account".to_string()
            }),
            lease: None,
            mics: None,
            camera: None,
        }
    }

    // --- Radio + Media Focus Coordination ---

    fn on_sound_stopped(&self, id: &str) {
        let _g = self.radio_gate.lock().unwrap();
        if self.sound_player.action_state("radio", id) == Some("Playing") {
            return;
        }
        self.on_sound_stopped_core(id);
    }

    fn on_sound_stopped_core(&self, id: &str) {
        let now = now_unix_ms();
        let mut st = self.radio_state.lock().unwrap();
        if st.active_radios.remove(id) && st.last_radio_id.as_deref() == Some(id) && st.started_at > 0
        {
            st.elapsed_ms = (now - st.started_at).max(0);
            st.started_at = 0;
        }
        self.invalidate();
    }

    pub fn is_radio_playing(&self, id: &str) -> bool {
        self.radio_state.lock().unwrap().active_radios.contains(id)
    }

    pub fn stop_all_radios(&self, except_id: Option<&str>, clear_last: bool) {
        let _g = self.radio_gate.lock().unwrap();
        self.stop_all_radios_core(except_id, clear_last);
    }

    fn stop_all_radios_core(&self, except_id: Option<&str>, clear_last: bool) {
        let now = now_unix_ms();
        let tracked: Vec<String> = {
            let mut st = self.radio_state.lock().unwrap();
            let list: Vec<String> = st
                .active_radios
                .iter()
                .filter(|id| Some(id.as_str()) != except_id)
                .cloned()
                .collect();
            if except_id.is_none() {
                st.active_radios.clear();
            } else {
                st.active_radios.retain(|id| Some(id.as_str()) == except_id);
            }
            if clear_last && except_id.is_none() {
                st.last_radio_id = None;
                st.started_at = 0;
                st.elapsed_ms = 0;
            } else if st.last_radio_id.as_deref() != except_id && st.started_at > 0 {
                st.elapsed_ms = (now - st.started_at).max(0);
                st.started_at = 0;
            }
            list
        };
        let mut ids: HashSet<String> = self
            .config
            .get()
            .controls
            .actions
            .into_iter()
            .filter(|a| a.kind == "radio" && Some(a.id.as_str()) != except_id)
            .map(|a| a.id)
            .collect();
        ids.extend(tracked);
        for rid in ids {
            self.sound_player.stop(Some(&rid));
        }
        self.invalidate();
    }

    fn stop_radio(&self, id: &str, clear_last: bool) {
        let _g = self.radio_gate.lock().unwrap();
        let now = now_unix_ms();
        {
            let mut st = self.radio_state.lock().unwrap();
            let was_active = st.active_radios.remove(id);
            if clear_last {
                if st.last_radio_id.as_deref() == Some(id) || was_active {
                    st.last_radio_id = None;
                    st.started_at = 0;
                    st.elapsed_ms = 0;
                }
            } else if st.last_radio_id.as_deref() == Some(id) || was_active {
                st.last_radio_id = Some(id.to_string());
                if st.started_at > 0 {
                    st.elapsed_ms = (now - st.started_at).max(0);
                    st.started_at = 0;
                }
            }
        }
        self.sound_player.stop(Some(id));
        self.invalidate();
    }

    fn start_radio(&self, action: &DeckAction) -> bool {
        let _g = self.radio_gate.lock().unwrap();
        if !self
            .config
            .get()
            .controls
            .actions
            .iter()
            .any(|a| a.kind == "radio" && a.id == action.id && a.enabled)
        {
            return false;
        }
        self.stop_all_radios_core(Some(&action.id), false);
        if self
            .sound_player
            .play(&action.id, &action.target, action.value)
            .is_err()
        {
            self.radio_state.lock().unwrap().active_radios.remove(&action.id);
            self.invalidate();
            return false;
        }
        let now = now_unix_ms();
        let mut st = self.radio_state.lock().unwrap();
        st.active_radios.insert(action.id.clone());
        st.last_radio_id = Some(action.id.clone());
        st.started_at = now;
        st.elapsed_ms = 0;
        self.invalidate();
        true
    }

    async fn start_radio_and_pause_media(&self, action: &DeckAction) -> bool {
        if !self.start_radio(action) {
            return false;
        }
        let _ = tokio::time::timeout(Duration::from_secs(5), self.media.pause()).await;
        true
    }

    fn playing_radio_action(&self) -> Option<DeckAction> {
        let radios: Vec<DeckAction> = self
            .config
            .get()
            .controls
            .actions
            .into_iter()
            .filter(|a| a.kind == "radio")
            .collect();
        if radios.is_empty() {
            return None;
        }
        let now = now_unix_ms();
        let mut st = self.radio_state.lock().unwrap();
        if let Some(ref last) = st.last_radio_id {
            if st.active_radios.contains(last) {
                if let Some(pref) = radios.iter().find(|a| &a.id == last) {
                    return Some(pref.clone());
                }
            }
        }
        for r in radios {
            if st.active_radios.contains(&r.id) {
                st.last_radio_id = Some(r.id.clone());
                if st.started_at <= 0 {
                    st.started_at = now;
                }
                return Some(r);
            }
        }
        None
    }

    pub fn effective_media(&self, system_media: Option<MediaSnapshot>) -> Option<MediaSnapshot> {
        if let Some(playing) = self.playing_radio_action() {
            let now = now_unix_ms();
            let started_at = {
                let mut st = self.radio_state.lock().unwrap();
                if st.started_at <= 0 {
                    st.started_at = now;
                }
                st.started_at
            };
            return Some(MediaSnapshot {
                app: "Internet Radio".to_string(),
                title: if playing.label.trim().is_empty() {
                    playing.id
                } else {
                    playing.label
                },
                artist: "Live stream".to_string(),
                album: String::new(),
                playing: true,
                pos_ms: (now - started_at).max(0),
                dur_ms: 0,
                art_id: 0,
                can_seek: false,
                playback_rate: 1.0,
                sampled_at: Some(std::time::Instant::now()),
            });
        }
        if system_media.as_ref().is_some_and(|s| s.playing) {
            let mut st = self.radio_state.lock().unwrap();
            st.last_radio_id = None;
            st.started_at = 0;
            st.elapsed_ms = 0;
            return system_media;
        }
        let (paused_id, elapsed_ms) = {
            let st = self.radio_state.lock().unwrap();
            (st.last_radio_id.clone(), st.elapsed_ms)
        };
        if let Some(pid) = paused_id {
            if let Some(paused) = self
                .config
                .get()
                .controls
                .actions
                .into_iter()
                .find(|a| a.kind == "radio" && a.id == pid)
            {
                return Some(MediaSnapshot {
                    app: "Internet Radio".to_string(),
                    title: if paused.label.trim().is_empty() {
                        paused.id
                    } else {
                        paused.label
                    },
                    artist: "Paused".to_string(),
                    album: String::new(),
                    playing: false,
                    pos_ms: elapsed_ms,
                    dur_ms: 0,
                    art_id: 0,
                    can_seek: false,
                    playback_rate: 1.0,
                    sampled_at: Some(std::time::Instant::now()),
                });
            }
        }
        system_media
    }

    pub async fn try_control_radio_media(
        &self,
        action: &str,
        system_media: Option<MediaSnapshot>,
    ) -> Option<bool> {
        let _focus = self.focus_gate.lock().await;
        self.try_control_radio_media_locked(action, system_media).await
    }

    pub async fn try_control_radio_media_locked(
        &self,
        action: &str,
        system_media: Option<MediaSnapshot>,
    ) -> Option<bool> {
        let radios: Vec<DeckAction> = self
            .config
            .get()
            .controls
            .actions
            .into_iter()
            .filter(|a| a.kind == "radio")
            .collect();
        if radios.is_empty() {
            return None;
        }
        let playing = self.playing_radio_action();
        let last_id = self.radio_state.lock().unwrap().last_radio_id.clone();
        let current = playing.clone().or_else(|| {
            last_id
                .filter(|_| !system_media.as_ref().is_some_and(|s| s.playing))
                .and_then(|id| radios.iter().find(|a| a.id == id).cloned())
        })?;
        let idx = radios
            .iter()
            .position(|a| a.id == current.id)
            .unwrap_or(0);
        match action {
            "next" => {
                for step in 1..=radios.len() {
                    let next = &radios[(idx + step) % radios.len()];
                    if next.enabled && self.start_radio_and_pause_media(next).await {
                        return Some(true);
                    }
                }
                Some(false)
            }
            "prev" => {
                for step in 1..=radios.len() {
                    let prev = &radios[(idx + radios.len() - (step % radios.len())) % radios.len()];
                    if prev.enabled && self.start_radio_and_pause_media(prev).await {
                        return Some(true);
                    }
                }
                Some(false)
            }
            "playpause" => {
                if let Some(p) = playing {
                    self.stop_radio(&p.id, false);
                    return Some(true);
                }
                Some(current.enabled && self.start_radio_and_pause_media(&current).await)
            }
            _ => Some(false),
        }
    }

    pub async fn with_media_focus<F, Fut, T>(&self, work: F) -> T
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = T>,
    {
        let _focus = self.focus_gate.lock().await;
        work().await
    }

    pub async fn radio_logo(&self, id: &str) -> Option<RadioLogo> {
        if id.trim().is_empty() || id.len() > 128 {
            return None;
        }
        let c = self.config.get().controls;
        let action = c
            .actions
            .into_iter()
            .find(|a| a.id == id && a.kind == "radio")?;
        Some(self.logos.get(&action, c.allow_online_radio_logos).await)
    }

    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                {
                    let _g = self.ptt_gate.lock().unwrap();
                    self.retry_panic_mutes_locked();
                }
                self.ptt.sweep(false, &|dev, m| self.set_device(dev, None, Some(m)));
                self.sound_player.reap();
                self.tick_sleep().await;
                tokio::select! {
                    _ = self.shutdown.notified() => break,
                    _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                }
            }
            self.ptt.sweep(true, &|dev, m| self.set_device(dev, None, Some(m)));
            self.tasks.stop_all();
            self.sound_player.stop(None);
        })
    }

    async fn tick_sleep(&self) {
        let timers: Vec<(String, i64)> = {
            self.sleep
                .lock()
                .unwrap()
                .iter()
                .map(|(k, v)| (k.clone(), *v))
                .collect()
        };
        let now = now_unix_ms();
        for (player, deadline) in timers {
            if now >= deadline {
                let _ = self.media.pause().await;
                let mut sl = self.sleep.lock().unwrap();
                if sl.get(&player).copied() == Some(deadline) {
                    sl.remove(&player);
                }
            }
        }
    }
}

pub fn osc_packet(address: &str, value: f32) -> Result<Vec<u8>, String> {
    if !address.starts_with('/')
        || address.len() > 256
        || address.bytes().any(|b| b < 33 || b > 126)
    {
        return Err("Invalid OSC address".to_string());
    }
    fn pad(s: &str) -> Vec<u8> {
        let raw = s.as_bytes();
        let len = ((raw.len() + 4) / 4) * 4;
        let mut out = vec![0u8; len];
        out[..raw.len()].copy_from_slice(raw);
        out
    }
    let mut data = pad(address);
    data.extend_from_slice(&pad(",f"));
    data.extend_from_slice(&value.to_be_bytes());
    Ok(data)
}

async fn send_osc(endpoint: &str, address: &str, value: i32) -> Result<(), String> {
    let url = Url::parse(&format!("udp://{}", endpoint.trim()))
        .map_err(|_| "Configure an OSC host and port".to_string())?;
    let host = url
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| "Configure an OSC host and port".to_string())?;
    let port = url
        .port()
        .filter(|&p| p > 0)
        .ok_or_else(|| "Configure an OSC host and port".to_string())?;
    let pkt = osc_packet(address, value as f32)?;
    let sock = tokio::net::UdpSocket::bind("0.0.0.0:0")
        .await
        .map_err(|e| e.to_string())?;
    sock.send_to(&pkt, (host, port))
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn parse_direction_hint(direction: Option<&str>) -> Option<bool> {
    match direction.map(str::trim).filter(|s| !s.is_empty()) {
        Some(d) if d.eq_ignore_ascii_case("input") => Some(true),
        Some(d) if d.eq_ignore_ascii_case("output") => Some(false),
        _ => None,
    }
}

#[cfg(target_os = "macos")]
pub fn build_macos_deck_devices(
    list: &[AudioDeviceInfo],
    default_out_snap: Option<(i32, bool, bool)>,
    default_mic_muted: Option<bool>,
) -> (Vec<DeckDevice>, HashMap<String, String>) {
    let output_ids: HashSet<&str> = list
        .iter()
        .filter(|d| !d.is_input)
        .map(|d| d.id.as_str())
        .collect();
    let mut devices = Vec::new();
    let mut defaults = HashMap::new();
    for dev in list {
        if dev.is_input {
            let id = if output_ids.contains(dev.id.as_str()) {
                format!("in:{}", dev.id)
            } else {
                dev.id.clone()
            };
            if dev.is_default {
                for role_idx in ["input:0", "input:1", "input:2"] {
                    defaults.insert(role_idx.to_string(), id.clone());
                }
            }
            devices.push(DeckDevice {
                id,
                name: dev.name.clone(),
                direction: "input".to_string(),
                default: dev.is_default,
                volume: dev.volume,
                muted: if dev.is_default {
                    default_mic_muted.unwrap_or(dev.muted)
                } else {
                    dev.muted
                },
                peak: 0.0,
                channels: 1,
                can_control: dev.can_control,
                channel_volumes: None,
            });
        } else {
            if dev.is_default {
                for role_idx in ["output:0", "output:1", "output:2"] {
                    defaults.insert(role_idx.to_string(), dev.id.clone());
                }
            }
            let (vol, muted, can_ctrl) = if dev.is_default {
                default_out_snap.unwrap_or((dev.volume, dev.muted, dev.can_control))
            } else {
                (dev.volume, dev.muted, dev.can_control)
            };
            devices.push(DeckDevice {
                id: dev.id.clone(),
                name: dev.name.clone(),
                direction: "output".to_string(),
                default: dev.is_default,
                volume: vol,
                muted,
                peak: 0.0,
                channels: 1,
                can_control: can_ctrl,
                channel_volumes: None,
            });
        }
    }
    (devices, defaults)
}

#[cfg(target_os = "macos")]
pub fn dock_snapshot_to_deck_items(snap: &DockSnapshot, show_prefs: bool) -> Vec<DeckItem> {
    let mut out = Vec::new();
    if show_prefs {
        if let Some(ref prefs) = snap.prefs {
            out.push(DeckItem {
                id: "dock:autohide".to_string(),
                name: "Auto-hide Dock".to_string(),
                kind: "app".to_string(),
                state: Some(if prefs.autohide { "On" } else { "Off" }.to_string()),
                available: snap.control,
                rev: None,
            });
            out.push(DeckItem {
                id: "dock:magnification".to_string(),
                name: "Dock zoom".to_string(),
                kind: "app".to_string(),
                state: Some(if prefs.magnification { "On" } else { "Off" }.to_string()),
                available: snap.control,
                rev: None,
            });
        }
    }
    for item in &snap.items {
        let state = if item.active {
            "Active"
        } else if item.running && item.hidden {
            "Hidden"
        } else if item.running {
            "Running"
        } else {
            "Pinned"
        };
        out.push(DeckItem {
            id: format!("dock:app:{}", item.id),
            name: item.name.clone(),
            kind: "app".to_string(),
            state: Some(state.to_string()),
            available: snap.control,
            rev: None,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc_packet_encoding_and_power_confirmations() {
        let pkt = osc_packet("/track/1/vol", 0.5).unwrap();
        assert_eq!(pkt.len() % 4, 0);
        assert!(pkt.starts_with(b"/track/1/vol\0"));

        let pc = PowerConfirmations::default();
        let nonce = pc.arm("sleep").unwrap();
        assert!(!pc.consume(&nonce, "sleep")); // < 1500ms rejected

        assert_eq!(parse_direction_hint(Some("input")), Some(true));
        assert_eq!(parse_direction_hint(Some("OUTPUT")), Some(false));
        assert_eq!(parse_direction_hint(None), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn disambiguates_dual_stream_uids_and_populates_all_role_defaults() {
        let list = vec![
            AudioDeviceInfo {
                id: "usb-headset-uid".into(),
                name: "USB Headset".into(),
                is_default: true,
                is_input: false,
                volume: 60,
                muted: false,
                can_control: true,
            },
            AudioDeviceInfo {
                id: "usb-headset-uid".into(),
                name: "USB Headset".into(),
                is_default: true,
                is_input: true,
                volume: 80,
                muted: false,
                can_control: true,
            },
            AudioDeviceInfo {
                id: "mic-only".into(),
                name: "Desk Mic".into(),
                is_default: false,
                is_input: true,
                volume: 75,
                muted: false,
                can_control: true,
            },
        ];
        let (devs, defs) = build_macos_deck_devices(&list, None, None);
        assert_eq!(devs[0].id, "usb-headset-uid");
        assert_eq!(devs[0].direction, "output");
        assert_eq!(devs[1].id, "in:usb-headset-uid");
        assert_eq!(devs[1].direction, "input");
        assert_eq!(devs[2].id, "mic-only");
        assert_eq!(defs.get("output:0").map(String::as_str), Some("usb-headset-uid"));
        assert_eq!(defs.get("output:1").map(String::as_str), Some("usb-headset-uid"));
        assert_eq!(defs.get("output:2").map(String::as_str), Some("usb-headset-uid"));
        assert_eq!(defs.get("input:0").map(String::as_str), Some("in:usb-headset-uid"));
        assert_eq!(defs.get("input:1").map(String::as_str), Some("in:usb-headset-uid"));
        assert_eq!(defs.get("input:2").map(String::as_str), Some("in:usb-headset-uid"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn converts_dock_snapshot_into_app_dock_deck_items() {
        use hyperdeck_macos::dock::{DockAppItem, DockPrefs};

        let snap = DockSnapshot {
            supported: true,
            control: true,
            prefs: Some(DockPrefs {
                autohide: true,
                magnification: false,
                edge: "bottom".into(),
                tile_size: 48.0,
            }),
            items: vec![
                DockAppItem {
                    id: "abc123".into(),
                    name: "Finder".into(),
                    bundle_id: "com.apple.finder".into(),
                    path: "/System/Library/CoreServices/Finder.app".into(),
                    pid: Some(100),
                    pinned: true,
                    running: true,
                    active: true,
                    hidden: false,
                },
                DockAppItem {
                    id: "def456".into(),
                    name: "Safari".into(),
                    bundle_id: "com.apple.Safari".into(),
                    path: "/Applications/Safari.app".into(),
                    pid: None,
                    pinned: true,
                    running: false,
                    active: false,
                    hidden: false,
                },
            ],
        };
        let items = dock_snapshot_to_deck_items(&snap, true);
        assert_eq!(items.len(), 4);
        assert_eq!(items[0].id, "dock:autohide");
        assert_eq!(items[0].state.as_deref(), Some("On"));
        assert_eq!(items[1].id, "dock:magnification");
        assert_eq!(items[1].state.as_deref(), Some("Off"));
        assert_eq!(items[2].id, "dock:app:abc123");
        assert_eq!(items[2].kind, "app");
        assert_eq!(items[2].state.as_deref(), Some("Active"));
        assert_eq!(items[3].id, "dock:app:def456");
        assert_eq!(items[3].state.as_deref(), Some("Pinned"));
    }
}

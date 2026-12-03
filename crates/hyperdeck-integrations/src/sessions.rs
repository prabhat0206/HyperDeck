use base64::Engine as _;
use chrono::{DateTime, NaiveDateTime};
use hyperdeck_core::config::{
    ClaudeCredentialDir, ConfigStore, GentleShellConfig, PiConfig, WarpConfig, WorkBuddyConfig,
};
use hyperdeck_core::paths::now_unix_ms;
use hyperdeck_core::traits::ProcessSessionLookup;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::Notify;

use crate::claude_transcript::{ClaudeTranscript, WorkBuddyNames};
use crate::tool_process::{find_tool, home_dir, is_pid_alive, pid_start_time_ms, run_tool};

pub const MAX_TITLE_CHARS: usize = 200;
const TITLE_TAIL_BYTES: usize = 512 * 1024;
const MAX_CODEX_META_BYTES: usize = 4 * 1024 * 1024;
const GROK_TAIL_BYTES: usize = 256 * 1024;
const GROK_MAX_JSON_BYTES: u64 = 4 * 1024 * 1024;
const GROK_UNIX_MICROS_FLOOR: i64 = 1_000_000_000_000_000;
const GROK_MAX_SESSIONS: usize = 50;
const PI_MAX_READ_BYTES: usize = 2 * 1024 * 1024;
const PI_HEADER_BYTES: usize = 64 * 1024;
const PI_RECORD_HEAD_BYTES: usize = 4 * 1024;
const PI_RECORD_TAIL_BYTES: usize = 4 * 1024;
const PI_SCAN_CHUNK_BYTES: usize = 64 * 1024;
const PI_ROLE_SCAN_BYTES: usize = 1024;
const PI_STALE_AFTER_MS: i64 = 30 * 60_000;
const AGY_MAX_SESSIONS: usize = 50;
const AGY_MAX_HEADER_BYTES: usize = 1024 * 1024;
const AGY_MAX_ANNOTATION_BYTES: usize = 64 * 1024;
const AGY_MAX_CLI_HISTORY_BYTES: usize = 256 * 1024;
const AGY_MAX_READ_BYTES: usize = 2 * 1024 * 1024;
const AGY_MAX_PROJECT_CHARS: usize = 100;
const AGY_MAX_META_CHARS: usize = 80;
const WARP_OZ_REFRESH_SECS: u64 = 15;
const WARP_ACTIVE_GRACE_MS: i64 = 25_000;
const WARP_MAX_SESSIONS: usize = 25;
const CURSOR_ROLE_INIT_BYTES: usize = 8192;
const CURSOR_ROLE_MAX_BYTES: usize = 1024 * 1024;

static CLAUDE_DIR_SLUG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^A-Za-z0-9]").unwrap());

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentSession {
    pub id: String,
    pub tool: String,
    pub name: String,
    pub project: String,
    pub status: String,
    pub waiting_for: Option<String>,
    pub since: i64,
    pub started_at: i64,
    pub pid: Option<i32>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub total_tokens: Option<i64>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cached_input_tokens: Option<i64>,
    pub reasoning_tokens: Option<i64>,
    pub last_input_tokens: Option<i64>,
    pub context_window: Option<i64>,
    pub turn_started_at: Option<i64>,
    pub outcome: Option<String>,
    pub last_tool: Option<String>,
    pub title: Option<String>,
    pub heartbeat: Option<i64>,
    pub recent: Option<bool>,
}

impl AgentSession {
    pub fn minimal(
        id: impl Into<String>,
        tool: impl Into<String>,
        name: impl Into<String>,
        project: impl Into<String>,
        status: impl Into<String>,
        waiting_for: Option<String>,
        since: i64,
        started_at: i64,
    ) -> Self {
        Self {
            id: id.into(),
            tool: tool.into(),
            name: name.into(),
            project: project.into(),
            status: status.into(),
            waiting_for,
            since,
            started_at,
            pid: None,
            model: None,
            effort: None,
            total_tokens: None,
            input_tokens: None,
            output_tokens: None,
            cached_input_tokens: None,
            reasoning_tokens: None,
            last_input_tokens: None,
            context_window: None,
            turn_started_at: None,
            outcome: None,
            last_tool: None,
            title: None,
            heartbeat: None,
            recent: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenCodeServiceInfo {
    pub url: String,
    pub password: String,
    pub version: String,
}

pub struct OpenCodeServices;

impl OpenCodeServices {
    pub fn service_path(
        home_override: Option<&Path>,
        xdg_state_home: Option<&str>,
    ) -> Option<PathBuf> {
        let home = home_override
            .map(Path::to_path_buf)
            .unwrap_or_else(home_dir);
        let mut candidates = Vec::new();
        let xdg = xdg_state_home
            .map(str::to_string)
            .or_else(|| std::env::var("XDG_STATE_HOME").ok());
        if let Some(x) = xdg.filter(|s| !s.is_empty()) {
            candidates.push(PathBuf::from(x).join("opencode").join("service.json"));
        }
        candidates.push(home.join(".local/state/opencode/service.json"));
        #[cfg(target_os = "macos")]
        candidates.push(home.join("Library/Application Support/opencode/service.json"));
        candidates.into_iter().find(|p| p.is_file())
    }

    pub fn is_loopback_service(url: &str) -> bool {
        let Ok(u) = url::Url::parse(url) else {
            return false;
        };
        if u.scheme() != "http" || u.authority().is_empty() {
            return false;
        }
        matches!(
            u.host_str(),
            Some("127.0.0.1" | "localhost" | "::1" | "[::1]")
        )
    }

    pub fn read_service(path: &Path) -> Option<OpenCodeServiceInfo> {
        let text = std::fs::read_to_string(path).ok()?;
        let val: Value = serde_json::from_str(&text).ok()?;
        let url = val.get("url")?.as_str()?.trim_end_matches('/');
        let password = val.get("password")?.as_str()?;
        if url.is_empty() || password.is_empty() || !Self::is_loopback_service(url) {
            return None;
        }
        let version = val
            .get("version")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        Some(OpenCodeServiceInfo {
            url: url.to_string(),
            password: password.to_string(),
            version,
        })
    }

    pub fn discover() -> Vec<PathBuf> {
        Self::service_path(None, None).into_iter().collect()
    }
}

pub struct OpenCodeSessions;

impl OpenCodeSessions {
    pub fn short_id(id: &str) -> String {
        let n = id.chars().count();
        if n > 6 {
            id.chars().skip(n - 6).collect()
        } else {
            id.to_string()
        }
    }

    pub async fn read_all(
        http: &reqwest::Client,
        titles: bool,
        services_override: Option<&[OpenCodeServiceInfo]>,
    ) -> Vec<AgentSession> {
        let owned: Vec<OpenCodeServiceInfo>;
        let services = match services_override {
            Some(s) => s,
            None => {
                owned = OpenCodeServices::discover()
                    .into_iter()
                    .filter_map(|p| OpenCodeServices::read_service(&p))
                    .collect();
                &owned
            }
        };
        let cutoff = now_unix_ms() - 3 * 3_600_000;
        let mut all = Vec::new();
        for svc in services {
            let mut rows = Self::read_service_async(http, svc, cutoff, titles).await;
            rows.sort_by(|a, b| b.since.cmp(&a.since));
            rows.truncate(50);
            all.extend(rows);
        }
        all.sort_by(|a, b| b.since.cmp(&a.since));
        all.truncate(50);
        all
    }

    pub async fn read_service_async(
        http: &reqwest::Client,
        svc: &OpenCodeServiceInfo,
        cutoff: i64,
        titles: bool,
    ) -> Vec<AgentSession> {
        let auth = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD
                .encode(format!("opencode:{}", svc.password))
        );
        let url = format!("{}/api/session", svc.url);
        let Ok(Ok(res)) = tokio::time::timeout(
            Duration::from_secs(5),
            http.get(&url).header("Authorization", auth).send(),
        )
        .await
        else {
            return Vec::new();
        };
        if !res.status().is_success() {
            return Vec::new();
        }
        let Ok(doc) = res.json::<Value>().await else {
            return Vec::new();
        };
        Self::parse_sessions_json(&doc, cutoff, titles)
    }

    pub fn parse_sessions_json(doc: &Value, cutoff: i64, titles: bool) -> Vec<AgentSession> {
        let Some(arr) = doc.get("data").and_then(|v| v.as_array()) else {
            return Vec::new();
        };
        let mut list = Vec::new();
        for e in arr {
            let Some(obj) = e.as_object() else { continue };
            let Some(id) = obj.get("id").and_then(|v| v.as_str()) else {
                continue;
            };
            let t = obj.get("time").and_then(|v| v.as_object());
            let Some(updated) = t.and_then(|m| m.get("updated")).and_then(|v| v.as_i64()) else {
                continue;
            };
            if updated < cutoff {
                continue;
            }
            let created = t
                .and_then(|m| m.get("created"))
                .and_then(|v| v.as_i64())
                .unwrap_or(updated);
            let busy_at = t.and_then(|m| m.get("busy")).and_then(|v| v.as_i64());
            let idle_at = t.and_then(|m| m.get("idle")).and_then(|v| v.as_i64());
            let compacting_at = t
                .and_then(|m| m.get("compacting"))
                .and_then(|v| v.as_i64());
            let last_work = match (compacting_at, busy_at) {
                (Some(c), Some(b)) if c > b => Some(c),
                (Some(c), None) => Some(c),
                _ => busy_at,
            };
            let busy = matches!((last_work, idle_at), (Some(w), Some(i)) if w > i)
                || (last_work.is_some() && idle_at.is_none());

            let dir = obj
                .get("location")
                .and_then(|l| l.get("directory"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let mut project = basename(dir);
            if project.is_empty() {
                project = "opencode".to_string();
            }
            let outcome = if busy {
                None
            } else {
                match obj.get("outcome").and_then(|v| v.as_str()) {
                    Some("succeeded") => Some("completed".to_string()),
                    Some("interrupted") => Some("aborted".to_string()),
                    Some("failed") => Some("failed".to_string()),
                    _ => None,
                }
            };
            let tokens = obj.get("tokens").and_then(|v| v.as_object());
            let input = tokens
                .and_then(|tk| tk.get("input"))
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let output = tokens
                .and_then(|tk| tk.get("output"))
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let cache_read = tokens
                .and_then(|tk| tk.get("cache"))
                .and_then(|c| c.get("read"))
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let cache_write = tokens
                .and_then(|tk| tk.get("cache"))
                .and_then(|c| c.get("write"))
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let reasoning = tokens
                .and_then(|tk| tk.get("reasoning"))
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let model = obj
                .get("model")
                .and_then(|m| m.get("id"))
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let title = obj
                .get("title")
                .and_then(|v| v.as_str())
                .and_then(|s| clean_title(Some(s)));

            let short = Self::short_id(id);
            let name = if titles {
                title.clone().unwrap_or(short)
            } else {
                short
            };
            list.push(AgentSession {
                id: format!("opencode:{}", id),
                tool: "opencode".to_string(),
                name,
                project,
                status: if busy { "busy" } else { "idle" }.to_string(),
                waiting_for: None,
                since: updated,
                started_at: created,
                pid: None,
                model,
                effort: None,
                total_tokens: Some(input + output + cache_read + cache_write),
                input_tokens: Some(input),
                output_tokens: Some(output),
                cached_input_tokens: Some(cache_read),
                reasoning_tokens: Some(reasoning),
                last_input_tokens: None,
                context_window: None,
                turn_started_at: if busy { busy_at } else { None },
                outcome,
                last_tool: None,
                title: if titles { title } else { None },
                heartbeat: None,
                recent: None,
            });
        }
        list
    }
}

#[derive(Clone, Default)]
struct CodexDetails {
    model: Option<String>,
    effort: Option<String>,
    total_tokens: Option<i64>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cached_input_tokens: Option<i64>,
    reasoning_tokens: Option<i64>,
    last_input_tokens: Option<i64>,
    context_window: Option<i64>,
    last_activity_at: Option<i64>,
    turn_started_at: Option<i64>,
    lifecycle: Option<String>,
    last_tool: Option<String>,
    read_offset: u64,
}

#[derive(Clone)]
struct GrokParsed {
    project: String,
    since: i64,
    started_at: i64,
    model: Option<String>,
    effort: Option<String>,
    total_tokens: Option<i64>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cached_input_tokens: Option<i64>,
    reasoning_tokens: Option<i64>,
    last_input_tokens: Option<i64>,
    context_window: Option<i64>,
}

#[derive(Clone, Default)]
struct PiDetails {
    id: Option<String>,
    cwd: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    has_usage: bool,
    tokens_complete: bool,
    input: i64,
    output: i64,
    cache_read: i64,
    cache_write: i64,
    reasoning: i64,
    last_input_tokens: i64,
    turn_open: bool,
    turn_closed: bool,
    outcome: Option<String>,
    turn_started_at: Option<i64>,
    last_activity_at: Option<i64>,
    last_tool: Option<String>,
    title: Option<String>,
    read_offset: u64,
}

#[derive(Clone)]
struct AgyCandidate {
    transcript_path: PathBuf,
    root_path: PathBuf,
    conv_id: String,
    is_cli: bool,
}

#[derive(Clone)]
struct AgyHeader {
    is_user: bool,
    started_at_ms: Option<i64>,
}

#[derive(Clone)]
struct AgyAnnotation {
    last_write: Option<SystemTime>,
    length: u64,
    titles_enabled: bool,
    archived: bool,
    title: Option<String>,
}

#[derive(Clone, Default)]
struct AgyDetails {
    model: Option<String>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cached_input_tokens: Option<i64>,
    last_activity_at: Option<i64>,
    turn_started_at: Option<i64>,
    in_flight: bool,
    outcome: Option<String>,
    last_tool: Option<String>,
    read_offset: u64,
    tokens_complete: bool,
    has_prior_chunks: bool,
}

#[derive(Clone, Default)]
struct OzRunRecord {
    run_id: String,
    conversation_id: Option<String>,
    state: String,
    execution_location: String,
    source: String,
    title: Option<String>,
    created_at_ms: i64,
    updated_at_ms: i64,
    model: Option<String>,
    total_tokens: Option<i64>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cached_input_tokens: Option<i64>,
}

#[derive(Clone, Default)]
struct PublishedSessions {
    sessions: Vec<AgentSession>,
    extra_dirs: HashMap<String, PathBuf>,
}

struct SessionCaches {
    title_cache: HashMap<PathBuf, (u64, Option<SystemTime>, Option<String>, Option<String>)>,
    codex_discovery: Option<(PathBuf, Instant, Vec<PathBuf>)>,
    codex_cwd: HashMap<PathBuf, String>,
    codex_details: HashMap<PathBuf, (Option<SystemTime>, u64, CodexDetails)>,
    grok_discovery: Option<(PathBuf, Instant, Vec<PathBuf>)>,
    grok_parsed: HashMap<PathBuf, (String, GrokParsed)>,
    cursor_discovery: HashMap<PathBuf, (Instant, Vec<PathBuf>)>,
    cursor_roles: HashMap<PathBuf, (Option<SystemTime>, u64, Option<String>)>,
    cursor_projects: Option<(Instant, HashMap<String, String>)>,
    pi_discovery: HashMap<PathBuf, (Instant, Vec<PathBuf>)>,
    pi_details: HashMap<PathBuf, (Option<SystemTime>, u64, bool, PiDetails)>,
    pi_context_windows: HashMap<PathBuf, (Instant, HashMap<String, HashMap<String, i64>>)>,
    agy_home: Option<PathBuf>,
    agy_discovery: Option<Instant>,
    agy_candidates: Vec<AgyCandidate>,
    agy_headers: HashMap<PathBuf, AgyHeader>,
    agy_truncated: HashMap<PathBuf, bool>,
    agy_annotations: HashMap<PathBuf, AgyAnnotation>,
    agy_details: HashMap<PathBuf, (Option<SystemTime>, u64, AgyDetails)>,
    agy_cli_history: Option<(PathBuf, Option<SystemTime>, u64, Instant, HashMap<String, String>)>,
    warp_oz_cache: Option<(Instant, Vec<OzRunRecord>)>,
    warp_oz_inflight: bool,
    warp_oz_bundle_logged: bool,
}

impl Default for SessionCaches {
    fn default() -> Self {
        Self {
            title_cache: HashMap::new(),
            codex_discovery: None,
            codex_cwd: HashMap::new(),
            codex_details: HashMap::new(),
            grok_discovery: None,
            grok_parsed: HashMap::new(),
            cursor_discovery: HashMap::new(),
            cursor_roles: HashMap::new(),
            cursor_projects: None,
            pi_discovery: HashMap::new(),
            pi_details: HashMap::new(),
            pi_context_windows: HashMap::new(),
            agy_home: None,
            agy_discovery: None,
            agy_candidates: Vec::new(),
            agy_headers: HashMap::new(),
            agy_truncated: HashMap::new(),
            agy_annotations: HashMap::new(),
            agy_details: HashMap::new(),
            agy_cli_history: None,
            warp_oz_cache: None,
            warp_oz_inflight: false,
            warp_oz_bundle_logged: false,
        }
    }
}

pub struct SessionMonitor {
    config: ConfigStore,
    http: reqwest::Client,
    pub_state: RwLock<PublishedSessions>,
    caches: Arc<Mutex<SessionCaches>>,
    openclaw: Mutex<Option<Arc<crate::openclaw::OpenClawClient>>>,
    shutdown: Arc<Notify>,
}

impl SessionMonitor {
    pub fn new(config: ConfigStore) -> Arc<Self> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(5))
            .build()
            .expect("session http client");
        Arc::new(Self {
            config,
            http,
            pub_state: RwLock::new(PublishedSessions::default()),
            caches: Arc::new(Mutex::new(SessionCaches::default())),
            openclaw: Mutex::new(None),
            shutdown: Arc::new(Notify::new()),
        })
    }

    pub fn set_openclaw(&self, client: Arc<crate::openclaw::OpenClawClient>) {
        *self.openclaw.lock().unwrap() = Some(client);
    }

    pub fn stop(&self) {
        self.shutdown.notify_waiters();
    }

    pub fn set_sessions_for_test(&self, sessions: Vec<AgentSession>) {
        let mut p = self.pub_state.write().unwrap();
        p.sessions = sessions;
    }

    pub fn snapshot(&self) -> Vec<AgentSession> {
        let p = self.pub_state.read().unwrap().clone();
        self.shown(p.sessions)
    }

    pub fn conversation_source(&self, session_id: &str) -> (Vec<AgentSession>, Option<PathBuf>) {
        let p = self.pub_state.read().unwrap().clone();
        let dir = p.extra_dirs.get(session_id).cloned();
        (self.shown(p.sessions), dir)
    }

    fn shown(&self, mut all: Vec<AgentSession>) -> Vec<AgentSession> {
        let cfg = self.config.get();
        if !cfg.work_buddy.sessions {
            all.retain(|s| s.tool != "workbuddy");
        }
        if !cfg.warp.sessions {
            all.retain(|s| s.tool != "warp");
        }
        if !cfg.open_claw.enabled || !cfg.open_claw.sessions {
            all.retain(|s| s.tool != "openclaw");
        }
        let claude = cfg.claude.share_session_titles;
        let opencode = cfg.open_code.share_session_titles;
        let antigravity = cfg.antigravity.share_session_titles;
        let pi = cfg.pi.share_session_titles;
        let gentle_shell = cfg.gentle_shell.share_session_titles;
        let warp = cfg.warp.share_session_titles;
        let openclaw = cfg.open_claw.share_session_titles;
        if claude && opencode && antigravity && pi && gentle_shell && warp && openclaw {
            return all;
        }
        for s in &mut all {
            if s.title.is_some() {
                match s.tool.as_str() {
                    "claude" if !claude => s.title = None,
                    "opencode" if !opencode => {
                        s.title = None;
                        if let Some(rest) = s.id.strip_prefix("opencode:") {
                            s.name = OpenCodeSessions::short_id(rest);
                        }
                    }
                    "antigravity" if !antigravity => s.title = None,
                    "pi" if !pi => s.title = None,
                    "gentle-shell" if !gentle_shell => s.title = None,
                    "warp" if !warp => s.title = None,
                    "openclaw" if !openclaw => s.title = None,
                    _ => {}
                }
            }
        }
        all
    }

    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                self.poll_once().await;
                tokio::select! {
                    _ = self.shutdown.notified() => break,
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                }
            }
        })
    }

    pub async fn poll_once(&self) {
        let cfg = self.config.get_arc();
        let share_claude_titles = cfg.claude.share_session_titles;
        let extra_dirs_cfg = cfg.claude.extra_credential_dirs.clone();
        let wb_on = cfg.work_buddy.sessions;
        let oc_on = cfg.open_code.sessions;
        let oc_titles = cfg.open_code.share_session_titles;
        let cursor_on = cfg.cursor.sessions;
        let pi_cfg = cfg.pi.clone();
        let gs_cfg = cfg.gentle_shell.clone();
        let agy_on = cfg.antigravity.sessions;
        let agy_titles = cfg.antigravity.share_session_titles;
        let warp_cfg = cfg.warp.clone();

        let mut list = Vec::new();
        let mut extra_dirs = HashMap::new();

        list.extend(self.read_claude(None, None, share_claude_titles, None));
        let (extra_rows, dirs_map) =
            self.read_extra_claude(&extra_dirs_cfg, share_claude_titles, &list);
        list.extend(extra_rows);
        extra_dirs.extend(dirs_map);

        list.extend(self.read_codex(None));
        list.extend(self.read_grok(None, None));
        if wb_on {
            list.extend(Self::read_workbuddy(None, None, None));
        }
        if oc_on {
            list.extend(OpenCodeSessions::read_all(&self.http, oc_titles, None).await);
        }
        if cursor_on {
            list.extend(self.read_cursor(None, None));
        }
        let pi_sources = Self::pi_sources(&pi_cfg, &gs_cfg, None, None);
        for src in &pi_sources {
            let titles = if src.0 == "pi" {
                pi_cfg.share_session_titles
            } else {
                gs_cfg.share_session_titles
            };
            list.extend(self.read_pi(Some(&src.1), titles, &src.0));
        }
        self.trim_pi_cache(&pi_sources);

        if agy_on {
            list.extend(self.read_antigravity(None, agy_titles));
        } else {
            self.clear_antigravity_cache();
        }
        if warp_cfg.sessions {
            list.extend(self.read_warp(&warp_cfg).await);
        } else {
            self.clear_warp_cache();
        }
        if cfg.open_claw.enabled && cfg.open_claw.sessions {
            let oc_opt = self.openclaw.lock().unwrap().clone();
            if let Some(oc) = oc_opt {
                oc.refresh_offline_fallback().await;
                list.extend(oc.sessions_snapshot());
            }
        }

        let claude_ids: Vec<String> = list
            .iter()
            .filter(|s| s.tool == "claude")
            .filter_map(|s| s.id.strip_prefix("claude:").map(str::to_string))
            .collect();
        let id_refs: Vec<&str> = claude_ids.iter().map(String::as_str).collect();
        ClaudeTranscript::trim(id_refs, cfg.claude.share_conversation);

        *self.pub_state.write().unwrap() = PublishedSessions {
            sessions: list,
            extra_dirs,
        };
    }

    // ---- Claude Code

    pub fn is_codexbar_probe(cwd: &str) -> bool {
        cwd.replace('\\', "/")
            .trim_end_matches('/')
            .to_ascii_lowercase()
            .ends_with("/codexbar/claudeprobe")
    }

    pub fn is_claude_mem_observer(cwd: &str) -> bool {
        let norm = format!("{}/", cwd.replace('\\', "/").trim_end_matches('/'));
        norm.to_ascii_lowercase()
            .contains("/.claude-mem/observer-sessions/")
    }

    pub fn read_claude(
        &self,
        home_override: Option<&Path>,
        config_dir: Option<&Path>,
        titles: bool,
        alive_fn: Option<&dyn Fn(i32) -> bool>,
    ) -> Vec<AgentSession> {
        let claude_dir = config_dir
            .map(Path::to_path_buf)
            .unwrap_or_else(|| match home_override {
                Some(h) => h.join(".claude"),
                None => home_dir().join(".claude"),
            });
        let sessions_dir = claude_dir.join("sessions");
        let Ok(entries) = std::fs::read_dir(&sessions_dir) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(r) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let pid = r.get("pid").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
            if pid <= 0 {
                continue;
            }
            let alive = match alive_fn {
                Some(f) => f(pid),
                None => is_pid_alive(pid),
            };
            if !alive {
                continue;
            }
            let cwd = r.get("cwd").and_then(|v| v.as_str()).unwrap_or("");
            if Self::is_codexbar_probe(cwd) || Self::is_claude_mem_observer(cwd) {
                continue;
            }
            let project = basename(cwd);
            let name = r
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| project.clone());
            let sid = r
                .get("sessionId")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| pid.to_string());
            let title = if titles {
                self.claude_title(&claude_dir, &r, cwd, &name, &project)
            } else {
                None
            };
            let since = r
                .get("statusUpdatedAt")
                .and_then(|v| v.as_i64())
                .or_else(|| r.get("updatedAt").and_then(|v| v.as_i64()))
                .unwrap_or(0);
            let started_at = r.get("startedAt").and_then(|v| v.as_i64()).unwrap_or(0);
            let status = r
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("idle")
                .to_string();
            let waiting_for = r
                .get("waitingFor")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let mut s = AgentSession::minimal(
                format!("claude:{}", sid),
                "claude",
                name,
                project,
                status,
                waiting_for,
                since,
                started_at,
            );
            s.pid = Some(pid);
            s.title = title;
            out.push(s);
        }
        out
    }

    fn read_extra_claude(
        &self,
        extra: &[ClaudeCredentialDir],
        titles: bool,
        existing: &[AgentSession],
    ) -> (Vec<AgentSession>, HashMap<String, PathBuf>) {
        let mut seen: HashSet<String> = existing.iter().map(|s| s.id.clone()).collect();
        let mut rows = Vec::new();
        let mut dirs = HashMap::new();
        for d in extra {
            let dir = PathBuf::from(d.full_path());
            for s in self.read_claude(None, Some(&dir), titles, None) {
                if seen.insert(s.id.clone()) {
                    dirs.insert(s.id.clone(), dir.clone());
                    rows.push(s);
                }
            }
        }
        (rows, dirs)
    }

    fn claude_title(
        &self,
        claude_dir: &Path,
        status: &Value,
        cwd: &str,
        name: &str,
        project: &str,
    ) -> Option<String> {
        let from_name = status.get("nameSource").and_then(|v| v.as_str()) != Some("derived")
            && status.get("name").and_then(|v| v.as_str()).is_some();
        let candidate = if from_name {
            clean_title(Some(name))
        } else {
            let sid = status
                .get("sessionId")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())?;
            clean_title(self.read_claude_title(claude_dir, cwd, sid).as_deref())
        };
        candidate.filter(|t| t != project)
    }

    pub fn read_claude_title(&self, claude_dir: &Path, cwd: &str, session_id: &str) -> Option<String> {
        let folder = CLAUDE_DIR_SLUG_RE.replace_all(cwd, "-").into_owned();
        let path = claude_dir
            .join("projects")
            .join(folder)
            .join(format!("{}.jsonl", session_id));
        let meta = std::fs::metadata(&path).ok()?;
        if !meta.is_file() {
            return None;
        }
        let len = meta.len();
        let written = meta.modified().ok();
        let cached = self.caches.lock().unwrap().title_cache.get(&path).cloned();
        if let Some((clen, cwritten, ref custom, ref ai)) = cached {
            if clen == len && cwritten == written {
                return custom.clone().or_else(|| ai.clone());
            }
        }
        let carry = cached
            .as_ref()
            .is_some_and(|(clen, _, _, _)| len >= *clen && len > TITLE_TAIL_BYTES as u64);
        let (mut custom, mut ai) = if carry {
            let c = cached.unwrap();
            (c.2, c.3)
        } else {
            (None, None)
        };

        let mut f = File::open(&path).ok()?;
        let start = len.saturating_sub(TITLE_TAIL_BYTES as u64);
        f.seek(SeekFrom::Start(start)).ok()?;
        let want = (len - start) as usize;
        let mut buf = Vec::with_capacity(want);
        f.take(want as u64).read_to_end(&mut buf).ok()?;
        let text = String::from_utf8_lossy(&buf);
        let skip = if start > 0 { 1 } else { 0 };
        for line in text.lines().skip(skip) {
            if !line.contains("\"custom-title\"") && !line.contains("\"ai-title\"") {
                continue;
            }
            if let Ok(rec) = serde_json::from_str::<Value>(line) {
                match rec.get("type").and_then(|v| v.as_str()) {
                    Some("custom-title") => {
                        if let Some(t) = clean_title(rec.get("customTitle").and_then(|v| v.as_str())) {
                            custom = Some(t);
                        }
                    }
                    Some("ai-title") => {
                        if let Some(t) = clean_title(rec.get("aiTitle").and_then(|v| v.as_str())) {
                            ai = Some(t);
                        }
                    }
                    _ => {}
                }
            }
        }
        let res = custom.clone().or_else(|| ai.clone());
        self.caches
            .lock()
            .unwrap()
            .title_cache
            .insert(path, (len, written, custom, ai));
        res
    }

    // ---- WorkBuddy

    pub fn read_workbuddy(
        home_override: Option<&Path>,
        alive_fn: Option<&dyn Fn(i32) -> bool>,
        now_ms_override: Option<i64>,
    ) -> Vec<AgentSession> {
        let home = home_override
            .map(Path::to_path_buf)
            .unwrap_or_else(home_dir);
        let now = now_ms_override.unwrap_or_else(now_unix_ms);
        let folder = home.join(".workbuddy").join("sessions");
        let Ok(entries) = std::fs::read_dir(&folder) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(root) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let pid = root.get("pid").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
            if pid <= 0 {
                continue;
            }
            if root.get("kind").and_then(|v| v.as_str()) == Some("prewarm") {
                continue;
            }
            let alive = match alive_fn {
                Some(f) => f(pid),
                None => is_pid_alive(pid),
            };
            if !alive {
                continue;
            }
            let cwd = root.get("cwd").and_then(|v| v.as_str()).unwrap_or("");
            let project = WorkBuddyNames::lookup(Some(cwd), Some(&home)).unwrap_or_else(|| basename(cwd));
            let started = root.get("startedAt").and_then(|v| v.as_i64()).unwrap_or(0);
            let heartbeat = root
                .get("lastHeartbeat")
                .and_then(|v| v.as_i64())
                .or_else(|| root.get("updatedAt").and_then(|v| v.as_i64()))
                .unwrap_or(started);
            let recent = heartbeat > 0 && now >= heartbeat && now - heartbeat < 90_000;
            let raw_outcome = root
                .get("status")
                .and_then(|v| v.as_str())
                .or_else(|| root.get("outcome").and_then(|v| v.as_str()));
            let outcome = match raw_outcome {
                Some("completed" | "stopped" | "failed") => raw_outcome.map(str::to_string),
                _ => None,
            };
            let status = outcome
                .clone()
                .unwrap_or_else(|| if recent { "busy" } else { "unknown" }.to_string());
            let sid = root
                .get("sessionId")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| pid.to_string());
            let since = root
                .get("updatedAt")
                .and_then(|v| v.as_i64())
                .unwrap_or(heartbeat);
            let mut s = AgentSession::minimal(
                format!("workbuddy:{}", sid),
                "workbuddy",
                project.clone(),
                project,
                status,
                None,
                since,
                started,
            );
            s.pid = Some(pid);
            s.model = root
                .get("model")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            s.outcome = outcome;
            s.heartbeat = Some(heartbeat);
            s.recent = Some(recent);
            out.push(s);
        }
        out
    }

    // ---- Codex

    pub fn read_codex(&self, sessions_root: Option<&Path>) -> Vec<AgentSession> {
        let root = sessions_root
            .map(Path::to_path_buf)
            .unwrap_or_else(|| home_dir().join(".codex/sessions"));
        if !root.is_dir() {
            return Vec::new();
        }
        let cutoff = SystemTime::now() - Duration::from_secs(3 * 3600);
        let candidates = {
            let mut c = self.caches.lock().unwrap();
            let stale = c
                .codex_discovery
                .as_ref()
                .is_none_or(|(r, at, _)| r != &root || at.elapsed() >= Duration::from_secs(30));
            if stale {
                let mut found = Vec::new();
                collect_files_matching(&root, &mut found, &|p| {
                    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    name.starts_with("rollout-")
                        && name.ends_with(".jsonl")
                        && file_modified(p).is_some_and(|m| m > cutoff)
                });
                c.codex_discovery = Some((root.clone(), Instant::now(), found.clone()));
                found
            } else {
                c.codex_discovery.as_ref().unwrap().2.clone()
            }
        };

        let mut active = HashSet::new();
        let mut out = Vec::new();
        for path in candidates {
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            let modified = meta.modified().ok();
            if modified.is_none_or(|m| m <= cutoff) {
                continue;
            }
            active.insert(path.clone());
            let len = meta.len();
            let cached_entry = self.caches.lock().unwrap().codex_details.get(&path).cloned();
            let unchanged = cached_entry
                .as_ref()
                .is_some_and(|(mw, ml, _)| *mw == modified && *ml == len);
            let appended = cached_entry.as_ref().is_some_and(|(_, ml, _)| len > *ml);

            let cwd = {
                let known = self.caches.lock().unwrap().codex_cwd.get(&path).cloned();
                if let Some(c) = known.filter(|s| !s.is_empty() && (unchanged || appended)) {
                    c
                } else {
                    let read = Self::read_codex_cwd(&path);
                    let mut c = self.caches.lock().unwrap();
                    if !read.is_empty() {
                        c.codex_cwd.insert(path.clone(), read.clone());
                    } else {
                        c.codex_cwd.remove(&path);
                    }
                    read
                }
            };
            let details = if unchanged {
                cached_entry.unwrap().2
            } else {
                let prev = if appended {
                    cached_entry.as_ref().map(|x| &x.2)
                } else {
                    None
                };
                let d = Self::read_codex_details(&path, prev);
                self.caches
                    .lock()
                    .unwrap()
                    .codex_details
                    .insert(path.clone(), (modified, len, d.clone()));
                d
            };

            let project = {
                let b = basename(&cwd);
                if b.is_empty() {
                    "Codex".to_string()
                } else {
                    b
                }
            };
            let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let id_chars: Vec<char> = fname.chars().collect();
            let short_tail: String = if id_chars.len() > 8 {
                let start = id_chars.len().saturating_sub(14);
                let end = id_chars.len().saturating_sub(6);
                id_chars[start..end].iter().take(4).collect()
            } else {
                id_chars.iter().take(4).collect()
            };
            let age = modified
                .and_then(|m| SystemTime::now().duration_since(m).ok())
                .unwrap_or(Duration::from_secs(999));
            let busy = details.lifecycle.as_deref() == Some("task_started")
                && age < Duration::from_secs(180);
            let write_ms = modified
                .map(system_time_ms)
                .unwrap_or_else(now_unix_ms);
            let created_ms = meta.created().ok().map(system_time_ms).unwrap_or(write_ms);
            let outcome = match details.lifecycle.as_deref() {
                Some("task_complete") => Some("completed".to_string()),
                Some("turn_aborted") => Some("aborted".to_string()),
                _ => None,
            };

            let mut s = AgentSession::minimal(
                format!("codex:{}", fname),
                "codex",
                format!("{}-{}", project.to_lowercase(), short_tail),
                project,
                if busy { "busy" } else { "idle" },
                None,
                details.last_activity_at.unwrap_or(write_ms),
                created_ms,
            );
            s.model = details.model;
            s.effort = details.effort;
            s.total_tokens = details.total_tokens;
            s.input_tokens = details.input_tokens;
            s.output_tokens = details.output_tokens;
            s.cached_input_tokens = details.cached_input_tokens;
            s.reasoning_tokens = details.reasoning_tokens;
            s.last_input_tokens = details.last_input_tokens;
            s.context_window = details.context_window;
            s.turn_started_at = details.turn_started_at;
            s.outcome = outcome;
            s.last_tool = details.last_tool;
            out.push(s);
        }

        let mut c = self.caches.lock().unwrap();
        c.codex_details.retain(|k, _| active.contains(k));
        c.codex_cwd.retain(|k, _| active.contains(k));
        out
    }

    fn read_codex_cwd(path: &Path) -> String {
        let Ok(mut f) = File::open(path) else {
            return String::new();
        };
        let mut buf = Vec::new();
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            let Ok(n) = f.read(&mut chunk) else {
                return String::new();
            };
            if n == 0 {
                return String::new();
            }
            if let Some(nl_rel) = chunk[..n].iter().position(|&b| b == b'\n') {
                buf.extend_from_slice(&chunk[..nl_rel]);
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.len() >= MAX_CODEX_META_BYTES {
                return String::new();
            }
        }
        let slice = buf.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&buf);
        let Ok(doc) = serde_json::from_slice::<Value>(slice) else {
            return String::new();
        };
        doc.get("payload")
            .and_then(|p| p.get("cwd"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    }

    fn read_codex_details(path: &Path, prev: Option<&CodexDetails>) -> CodexDetails {
        let mut d = prev.cloned().unwrap_or_default();
        let Ok(mut f) = File::open(path) else {
            return d;
        };
        let start = prev.map(|p| p.read_offset).unwrap_or(0);
        if f.seek(SeekFrom::Start(start)).is_err() {
            return d;
        }
        let mut buf = Vec::new();
        if f.read_to_end(&mut buf).is_err() {
            return d;
        }
        let Some(last_nl) = buf.iter().rposition(|&b| b == b'\n') else {
            return d;
        };
        let complete = last_nl + 1;
        let text = String::from_utf8_lossy(&buf[..complete]);
        for line in text.lines() {
            if !line.contains("\"event_msg\"")
                && !line.contains("\"turn_context\"")
                && !line.contains("\"custom_tool_call\"")
                && !line.contains("\"function_call\"")
            {
                continue;
            }
            let Ok(root) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let Some(payload) = root.get("payload") else {
                continue;
            };
            let rtype = root.get("type").and_then(|v| v.as_str()).unwrap_or("");
            let etype = payload.get("type").and_then(|v| v.as_str()).unwrap_or("");
            let ts = root
                .get("timestamp")
                .and_then(|v| v.as_str())
                .and_then(iso_ms);
            if rtype == "event_msg" {
                if etype != "token_count" {
                    d.last_activity_at = ts.or(d.last_activity_at);
                }
                if etype == "token_count" {
                    if let Some(info) = payload.get("info").filter(|v| v.is_object()) {
                        let total = info.get("total_token_usage");
                        let last = info.get("last_token_usage");
                        d.total_tokens = total
                            .and_then(|t| t.get("total_tokens"))
                            .and_then(|v| v.as_i64())
                            .or(d.total_tokens);
                        d.input_tokens = total
                            .and_then(|t| t.get("input_tokens"))
                            .and_then(|v| v.as_i64())
                            .or(d.input_tokens);
                        d.output_tokens = total
                            .and_then(|t| t.get("output_tokens"))
                            .and_then(|v| v.as_i64())
                            .or(d.output_tokens);
                        d.cached_input_tokens = total
                            .and_then(|t| t.get("cached_input_tokens"))
                            .and_then(|v| v.as_i64())
                            .or(d.cached_input_tokens);
                        d.reasoning_tokens = total
                            .and_then(|t| t.get("reasoning_output_tokens"))
                            .and_then(|v| v.as_i64())
                            .or(d.reasoning_tokens);
                        d.last_input_tokens = last
                            .and_then(|l| l.get("input_tokens"))
                            .and_then(|v| v.as_i64())
                            .or(d.last_input_tokens);
                        d.context_window = info
                            .get("model_context_window")
                            .and_then(|v| v.as_i64())
                            .or(d.context_window);
                    }
                }
                if matches!(etype, "task_started" | "task_complete" | "turn_aborted") {
                    d.lifecycle = Some(etype.to_string());
                    if etype == "task_started" {
                        d.turn_started_at = ts.or(d.turn_started_at);
                    }
                }
            } else if rtype == "turn_context" {
                d.model = payload
                    .get("model")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .or(d.model);
                d.effort = payload
                    .get("effort")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .or(d.effort);
            } else if rtype == "response_item" && matches!(etype, "function_call" | "custom_tool_call")
            {
                d.last_tool = payload
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .or(d.last_tool);
            }
        }
        d.read_offset = start + complete as u64;
        d
    }

    // ---- Grok

    pub fn grok_home() -> PathBuf {
        std::env::var_os("GROK_HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir().join(".grok"))
    }

    pub fn read_grok(
        &self,
        home_override: Option<&Path>,
        same_process: Option<&dyn Fn(i32, i64) -> bool>,
    ) -> Vec<AgentSession> {
        let home = home_override
            .map(Path::to_path_buf)
            .unwrap_or_else(Self::grok_home);
        let root = home.join("sessions");
        if !root.is_dir() {
            return Vec::new();
        }
        let cutoff = SystemTime::now() - Duration::from_secs(3 * 3600);
        let dirs = {
            let mut c = self.caches.lock().unwrap();
            let stale = c
                .grok_discovery
                .as_ref()
                .is_none_or(|(h, at, _)| h != &home || at.elapsed() >= Duration::from_secs(30));
            if stale {
                let mut found = Vec::new();
                if let Ok(proj_dirs) = std::fs::read_dir(&root) {
                    for p_ent in proj_dirs.flatten() {
                        if let Ok(sess_dirs) = std::fs::read_dir(p_ent.path()) {
                            for s_ent in sess_dirs.flatten() {
                                let sp = s_ent.path();
                                if sp.is_dir() && Self::grok_newest(&sp).is_some_and(|t| t > cutoff)
                                {
                                    found.push(sp);
                                }
                            }
                        }
                    }
                }
                c.grok_discovery = Some((home.clone(), Instant::now(), found.clone()));
                found
            } else {
                c.grok_discovery.as_ref().unwrap().2.clone()
            }
        };

        let live = Self::read_grok_active(&home.join("active_sessions.json"));
        let mut recent = Vec::new();
        for dir in dirs {
            let id = dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string();
            if Self::is_grok_id(&id) {
                if let Some(newest) = Self::grok_newest(&dir) {
                    if newest > cutoff {
                        recent.push((dir, id, newest));
                    }
                }
            }
        }
        recent.sort_by(|a, b| b.2.cmp(&a.2));
        recent.truncate(GROK_MAX_SESSIONS);

        let keep: HashSet<PathBuf> = recent.iter().map(|r| r.0.clone()).collect();
        self.caches.lock().unwrap().grok_parsed.retain(|k, _| keep.contains(k));

        let mut out = Vec::new();
        for (dir, id, newest) in recent {
            let pid = live.get(&id).and_then(|&(p, pstart)| {
                let ok = match same_process {
                    Some(f) => p > 0 && f(p, pstart),
                    None => p > 0 && Self::grok_same_process(p, pstart),
                };
                ok.then_some(p)
            });
            let tail = Self::read_grok_tail(&dir.join("events.jsonl"));
            let parsed = self.parsed_grok(&dir);
            let fresh = SystemTime::now()
                .duration_since(newest)
                .is_ok_and(|d| d < Duration::from_secs(180));
            let waiting = tail.0 && tail.1 && pid.is_some();
            let status = if waiting {
                "waiting"
            } else if tail.0 && fresh {
                "busy"
            } else {
                "idle"
            };
            let newest_ms = system_time_ms(newest);
            let mut s = AgentSession::minimal(
                format!("grok:{}", id),
                "grok",
                format!("{}-{}", parsed.project.to_lowercase(), &id[..4]),
                parsed.project,
                status,
                waiting.then(|| "permission".to_string()),
                if parsed.since > 0 { parsed.since } else { newest_ms },
                parsed.started_at,
            );
            s.pid = pid;
            s.model = parsed.model;
            s.effort = parsed.effort;
            s.total_tokens = parsed.total_tokens;
            s.input_tokens = parsed.input_tokens;
            s.output_tokens = parsed.output_tokens;
            s.cached_input_tokens = parsed.cached_input_tokens;
            s.reasoning_tokens = parsed.reasoning_tokens;
            s.last_input_tokens = parsed.last_input_tokens;
            s.context_window = parsed.context_window;
            s.turn_started_at = if tail.0 { tail.4 } else { None };
            s.outcome = if tail.0 {
                None
            } else {
                Self::grok_outcome(tail.2.as_deref())
            };
            s.last_tool = Self::grok_label(tail.3.as_deref(), 64);
            out.push(s);
        }
        out
    }

    fn parsed_grok(&self, dir: &Path) -> GrokParsed {
        let stamp: String = ["summary.json", "usage.json", "signals.json"]
            .iter()
            .map(|name| {
                let p = dir.join(name);
                match std::fs::metadata(&p) {
                    Ok(m) => {
                        let ticks = hyperdeck_core::paths::file_mtime_dotnet_ticks(&p).unwrap_or(0);
                        format!("{}:{}", ticks, m.len())
                    }
                    Err(_) => "-".to_string(),
                }
            })
            .collect::<Vec<_>>()
            .join("|");
        if let Some((cs, parsed)) = self.caches.lock().unwrap().grok_parsed.get(dir) {
            if cs == &stamp {
                return parsed.clone();
            }
        }
        let (parsed, transient) = Self::parse_grok_session(dir);
        let mut c = self.caches.lock().unwrap();
        if transient {
            c.grok_parsed.remove(dir);
        } else {
            c.grok_parsed.insert(dir.to_path_buf(), (stamp, parsed.clone()));
        }
        parsed
    }

    fn parse_grok_session(dir: &Path) -> (GrokParsed, bool) {
        let mut transient = false;
        let summary = Self::read_shared_json(&dir.join("summary.json"), &mut transient);
        let usage = Self::read_shared_json(&dir.join("usage.json"), &mut transient);
        let signals = Self::read_shared_json(&dir.join("signals.json"), &mut transient);

        let session = usage.as_ref().and_then(|u| u.get("session")).filter(|v| v.is_object());
        let mut cwd = summary
            .as_ref()
            .and_then(|s| s.get("info"))
            .and_then(|i| i.get("cwd"))
            .and_then(|v| v.as_str())
            .map(str::to_string);
        if cwd.as_deref().is_none_or(str::is_empty) {
            if let Some(parent_name) = dir.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()) {
                if let Ok(decoded) = url::form_urlencoded::parse(parent_name.as_bytes())
                    .map(|(k, _)| k.into_owned())
                    .collect::<Vec<_>>()
                    .into_iter()
                    .next()
                    .ok_or(())
                {
                    let _ = decoded;
                }
                cwd = Some(percent_decode_simple(parent_name));
            }
        }
        let last_turn = usage
            .as_ref()
            .and_then(|u| u.get("turns"))
            .and_then(|t| t.as_array())
            .and_then(|arr| arr.last());
        let non_neg = |v: Option<i64>| v.filter(|&n| n >= 0);

        let parsed = GrokParsed {
            project: Self::grok_project(cwd.as_deref()),
            since: summary
                .as_ref()
                .and_then(|s| s.get("last_active_at").and_then(|v| v.as_str()))
                .and_then(iso_ms)
                .or_else(|| {
                    usage
                        .as_ref()
                        .and_then(|u| u.get("updatedAt").and_then(|v| v.as_str()))
                        .and_then(iso_ms)
                })
                .unwrap_or(0),
            started_at: summary
                .as_ref()
                .and_then(|s| s.get("created_at").and_then(|v| v.as_str()))
                .and_then(iso_ms)
                .unwrap_or(0),
            model: Self::grok_label(
                session
                    .and_then(|s| s.get("primaryModelId"))
                    .and_then(|v| v.as_str())
                    .or_else(|| {
                        summary
                            .as_ref()
                            .and_then(|s| s.get("current_model_id"))
                            .and_then(|v| v.as_str())
                    })
                    .or_else(|| {
                        signals
                            .as_ref()
                            .and_then(|s| s.get("primaryModelId"))
                            .and_then(|v| v.as_str())
                    }),
                64,
            ),
            effort: Self::grok_label(
                summary
                    .as_ref()
                    .and_then(|s| s.get("reasoning_effort"))
                    .and_then(|v| v.as_str()),
                16,
            ),
            total_tokens: non_neg(session.and_then(|s| s.get("totalTokens")).and_then(|v| v.as_i64())),
            input_tokens: non_neg(session.and_then(|s| s.get("inputTokens")).and_then(|v| v.as_i64())),
            output_tokens: non_neg(session.and_then(|s| s.get("outputTokens")).and_then(|v| v.as_i64())),
            cached_input_tokens: non_neg(
                session
                    .and_then(|s| s.get("cachedReadTokens"))
                    .and_then(|v| v.as_i64()),
            ),
            reasoning_tokens: non_neg(
                session
                    .and_then(|s| s.get("reasoningTokens"))
                    .and_then(|v| v.as_i64()),
            ),
            last_input_tokens: non_neg(
                last_turn
                    .and_then(|t| t.get("inputTokens"))
                    .and_then(|v| v.as_i64()),
            ),
            context_window: non_neg(
                signals
                    .as_ref()
                    .and_then(|s| s.get("contextWindowTokens"))
                    .and_then(|v| v.as_i64()),
            ),
        };
        (parsed, transient)
    }

    fn read_grok_tail(path: &Path) -> (bool, bool, Option<String>, Option<String>, Option<i64>) {
        let Ok(mut f) = File::open(path) else {
            return (false, false, None, None, None);
        };
        let Ok(len) = f.metadata().map(|m| m.len()) else {
            return (false, false, None, None, None);
        };
        let start = len.saturating_sub(GROK_TAIL_BYTES as u64);
        if f.seek(SeekFrom::Start(start)).is_err() {
            return (false, false, None, None, None);
        }
        let mut buf = Vec::new();
        if f.read_to_end(&mut buf).is_err() {
            return (false, false, None, None, None);
        }
        let Some(end) = buf.iter().rposition(|&b| b == b'\n') else {
            return (false, false, None, None, None);
        };
        let text = String::from_utf8_lossy(&buf[..end]);
        let skip = if start > 0 { 1 } else { 0 };
        let mut seq = 0usize;
        let mut start_seq: Option<usize> = None;
        let mut end_seq: Option<usize> = None;
        let mut phase_seq: Option<usize> = None;
        let mut turn_started_at: Option<i64> = None;
        let mut outcome: Option<String> = None;
        let mut phase: Option<String> = None;
        let mut last_tool: Option<String> = None;

        for line in text.lines().skip(skip) {
            if !line.contains("\"turn_started\"")
                && !line.contains("\"turn_ended\"")
                && !line.contains("\"phase_changed\"")
                && !line.contains("\"tool_started\"")
                && !line.contains("\"tool_completed\"")
            {
                continue;
            }
            let Ok(root) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let rtype = root.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if !matches!(
                rtype,
                "turn_started" | "turn_ended" | "phase_changed" | "tool_started" | "tool_completed"
            ) {
                continue;
            }
            seq += 1;
            let ts = root.get("ts").and_then(|v| v.as_str()).and_then(iso_ms);
            match rtype {
                "turn_started" => {
                    start_seq = Some(seq);
                    turn_started_at = ts.or(turn_started_at);
                }
                "turn_ended" => {
                    end_seq = Some(seq);
                    outcome = root
                        .get("outcome")
                        .and_then(|v| v.as_str())
                        .map(str::to_string);
                }
                "phase_changed" => {
                    phase_seq = Some(seq);
                    phase = root
                        .get("phase")
                        .and_then(|v| v.as_str())
                        .map(str::to_string);
                }
                _ => {
                    last_tool = root
                        .get("tool_name")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                        .or(last_tool);
                }
            }
        }
        let open = start_seq.is_some_and(|s| end_seq.is_none_or(|e| s > e))
            || phase_seq.is_some_and(|p| end_seq.is_none_or(|e| p > e))
            || (seq > 0 && end_seq.is_none() && start_seq.is_none());
        let waiting = open
            && phase.as_deref() == Some("permission_prompt")
            && phase_seq == Some(seq);
        (open, waiting, outcome, last_tool, turn_started_at)
    }

    fn read_grok_active(path: &Path) -> HashMap<String, (i32, i64)> {
        let mut map = HashMap::new();
        let mut transient = false;
        let Some(doc) = Self::read_shared_json(path, &mut transient) else {
            return map;
        };
        let Some(arr) = doc.as_array() else {
            return map;
        };
        for row in arr {
            let Some(id) = row.get("session_id").and_then(|v| v.as_str()) else {
                continue;
            };
            if !Self::is_grok_id(id) {
                continue;
            }
            let pid = row.get("pid").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
            let pstart = row.get("pid_start").and_then(|v| v.as_i64()).unwrap_or(0);
            map.insert(id.to_string(), (pid, pstart));
        }
        map
    }

    fn grok_newest(dir: &Path) -> Option<SystemTime> {
        let mut newest: Option<SystemTime> = None;
        for name in ["signals.json", "usage.json", "summary.json", "events.jsonl"] {
            if let Some(m) = file_modified(&dir.join(name)) {
                if newest.is_none_or(|n| m > n) {
                    newest = Some(m);
                }
            }
        }
        newest
    }

    pub fn grok_same_process(pid: i32, pid_start_micros: i64) -> bool {
        if !is_pid_alive(pid) {
            return false;
        }
        if pid_start_micros < GROK_UNIX_MICROS_FLOOR {
            return true;
        }
        if let Some(actual_ms) = pid_start_time_ms(pid) {
            let expected_ms = pid_start_micros / 1000;
            return (actual_ms - expected_ms).abs() < 2000;
        }
        true
    }

    fn read_shared_json(path: &Path, transient: &mut bool) -> Option<Value> {
        let meta = match std::fs::metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(_) => {
                *transient = true;
                return None;
            }
        };
        if meta.len() > GROK_MAX_JSON_BYTES {
            return None;
        }
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(_) => {
                *transient = true;
                return None;
            }
        };
        serde_json::from_str(&text).ok()
    }

    fn is_grok_id(id: &str) -> bool {
        (8..=64).contains(&id.len())
            && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
    }

    fn grok_project(cwd: Option<&str>) -> String {
        let Some(cwd) = cwd.filter(|s| !s.trim().is_empty()) else {
            return "grok".to_string();
        };
        let mut name = basename(cwd);
        if name.is_empty() || name == "." || name == ".." {
            return "grok".to_string();
        }
        name = name.chars().filter(|c| !c.is_control()).take(100).collect();
        if name.is_empty() {
            "grok".to_string()
        } else {
            name
        }
    }

    fn grok_label(val: Option<&str>, max: usize) -> Option<String> {
        let v = val?;
        if v.is_empty() || v.len() > max {
            return None;
        }
        if v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
        {
            Some(v.to_string())
        } else {
            None
        }
    }

    fn grok_outcome(o: Option<&str>) -> Option<String> {
        match o {
            Some("completed") => Some("completed".to_string()),
            Some("cancelled" | "canceled" | "aborted") => Some("aborted".to_string()),
            Some("failed" | "error") => Some("failed".to_string()),
            _ => None,
        }
    }

    // ---- Cursor

    pub fn read_cursor(
        &self,
        projects_root: Option<&Path>,
        workspace_storage_root: Option<&Path>,
    ) -> Vec<AgentSession> {
        let root = projects_root
            .map(Path::to_path_buf)
            .unwrap_or_else(|| home_dir().join(".cursor/projects"));
        if !root.is_dir() {
            return Vec::new();
        }
        let cutoff = SystemTime::now() - Duration::from_secs(3 * 3600);
        let files = {
            let mut c = self.caches.lock().unwrap();
            let stale = c
                .cursor_discovery
                .get(&root)
                .is_none_or(|(at, _)| at.elapsed() >= Duration::from_secs(30));
            if stale {
                let mut found = Vec::new();
                collect_files_matching(&root, &mut found, &|p| {
                    if p.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                        return false;
                    }
                    let parent_is_transcripts = p
                        .parent()
                        .and_then(|d| d.parent())
                        .and_then(|n| n.file_name())
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.eq_ignore_ascii_case("agent-transcripts"));
                    let s = p.to_string_lossy().replace('\\', "/");
                    parent_is_transcripts
                        && !s.to_ascii_lowercase().contains("/.agent-data-cleanup-")
                        && file_modified(p).is_some_and(|m| m > cutoff)
                });
                c.cursor_discovery
                    .insert(root.clone(), (Instant::now(), found.clone()));
                found
            } else {
                c.cursor_discovery.get(&root).unwrap().1.clone()
            }
        };

        let names = self.cursor_project_names(workspace_storage_root);
        let mut active = HashSet::new();
        let mut out = Vec::new();
        for path in files {
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            let modified = meta.modified().ok();
            if modified.is_none_or(|m| m <= cutoff) {
                continue;
            }
            active.insert(path.clone());
            let id = path
                .parent()
                .and_then(|d| d.file_name())
                .and_then(|n| n.to_str())
                .or_else(|| path.file_stem().and_then(|n| n.to_str()))
                .unwrap_or("")
                .trim()
                .to_string();
            if id.is_empty() {
                continue;
            }
            let slug = path
                .parent()
                .and_then(|d| d.parent())
                .and_then(|d| d.parent())
                .and_then(|d| d.file_name())
                .and_then(|n| n.to_str())
                .unwrap_or("");
            let project = names
                .get(slug)
                .filter(|s| !s.is_empty())
                .cloned()
                .unwrap_or_else(|| Self::cursor_project_fallback(slug));

            let len = meta.len();
            let last_role = {
                let cached = self.caches.lock().unwrap().cursor_roles.get(&path).cloned();
                if let Some((_cw, _cl, r)) = cached.filter(|(cw, cl, _)| *cw == modified && *cl == len) {
                    r
                } else {
                    let r = Self::read_cursor_last_role(&path);
                    self.caches
                        .lock()
                        .unwrap()
                        .cursor_roles
                        .insert(path.clone(), (modified, len, r.clone()));
                    r
                }
            };
            let age = modified
                .and_then(|m| SystemTime::now().duration_since(m).ok())
                .unwrap_or(Duration::from_secs(999));
            let status = if age < Duration::from_secs(180) && last_role.as_deref() != Some("assistant") {
                "busy"
            } else {
                "idle"
            };
            let short_id: String = id.chars().take(4).collect();
            let since = modified.map(system_time_ms).unwrap_or_else(now_unix_ms);
            let started = meta.created().ok().map(system_time_ms).unwrap_or(since);
            out.push(AgentSession::minimal(
                format!("cursor:{}", id),
                "cursor",
                format!("{}-{}", project.to_lowercase(), short_id),
                project,
                status,
                None,
                since,
                started,
            ));
        }

        let mut c = self.caches.lock().unwrap();
        c.cursor_roles
            .retain(|p, _| !p.starts_with(&root) || active.contains(p));
        out
    }

    fn cursor_project_names(&self, workspace_storage_root: Option<&Path>) -> HashMap<String, String> {
        {
            let c = self.caches.lock().unwrap();
            if let Some((at, ref map)) = c.cursor_projects {
                if at.elapsed() < Duration::from_secs(60) {
                    return map.clone();
                }
            }
        }
        let root = workspace_storage_root
            .map(Path::to_path_buf)
            .unwrap_or_else(|| home_dir().join("Library/Application Support/Cursor/User/workspaceStorage"));
        let mut map = HashMap::new();
        if let Ok(entries) = std::fs::read_dir(&root) {
            for ent in entries.flatten() {
                let wf = ent.path().join("workspace.json");
                let Ok(text) = std::fs::read_to_string(&wf) else {
                    continue;
                };
                let Ok(doc) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                let Some(folder) = doc
                    .get("folder")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let local = if let Some(r) = Self::remote_path(folder) {
                    r
                } else if let Ok(u) = url::Url::parse(folder) {
                    if u.scheme() == "file" {
                        u.to_file_path()
                            .map(|p| p.to_string_lossy().into_owned())
                            .unwrap_or_else(|_| folder.to_string())
                    } else {
                        folder.to_string()
                    }
                } else {
                    continue;
                };
                if local.is_empty() {
                    continue;
                }
                let trimmed = local.replace('\\', "/");
                let trimmed = trimmed.trim_end_matches('/');
                let slug = Self::cursor_project_slug(trimmed);
                if !slug.is_empty() {
                    let b = basename(trimmed);
                    map.insert(slug, b);
                }
            }
        }
        self.caches.lock().unwrap().cursor_projects = Some((Instant::now(), map.clone()));
        map
    }

    pub fn remote_path(folder: &str) -> Option<String> {
        let lower = folder.to_ascii_lowercase();
        let prefix = "vscode-remote://";
        if !lower.starts_with(prefix) {
            return None;
        }
        let slash = folder[prefix.len()..].find('/')? + prefix.len();
        Some(percent_decode_simple(&folder[slash..]))
    }

    pub fn cursor_project_slug(local_path: &str) -> String {
        local_path
            .replace('\\', "/")
            .trim_end_matches('/')
            .trim_start_matches('/')
            .replace('/', "-")
            .replace(':', "")
    }

    pub fn cursor_project_fallback(slug: &str) -> String {
        if slug.trim().is_empty() || slug.bytes().all(|b| b.is_ascii_digit()) {
            return "Cursor".to_string();
        }
        slug.split('-')
            .filter(|s| !s.is_empty())
            .last()
            .unwrap_or("Cursor")
            .to_string()
    }

    pub fn read_cursor_last_role(path: &Path) -> Option<String> {
        let mut f = File::open(path).ok()?;
        let len = f.metadata().ok()?.len() as usize;
        if len == 0 {
            return None;
        }
        let mut take = len.min(CURSOR_ROLE_INIT_BYTES);
        loop {
            f.seek(SeekFrom::Start((len - take) as u64)).ok()?;
            let mut buf = vec![0u8; take];
            let read = f.read(&mut buf).ok()?;
            if read == 0 {
                return None;
            }
            let buf = &buf[..read];
            let covers_start = take >= len;
            let start = if covers_start {
                0
            } else if let Some(nl) = buf.iter().position(|&b| b == b'\n') {
                nl + 1
            } else {
                if take >= len || take >= CURSOR_ROLE_MAX_BYTES {
                    return None;
                }
                take = len.min(CURSOR_ROLE_MAX_BYTES.min(take * 2));
                continue;
            };
            let mut last_role = None;
            for line in String::from_utf8_lossy(&buf[start..]).lines() {
                let t = line.trim();
                if t.is_empty() {
                    continue;
                }
                if let Ok(doc) = serde_json::from_str::<Value>(t) {
                    if let Some(r) = doc.get("role").and_then(|v| v.as_str()) {
                        last_role = Some(r.to_string());
                    }
                }
            }
            if last_role.is_some() || take >= len || take >= CURSOR_ROLE_MAX_BYTES {
                return last_role;
            }
            take = len.min(CURSOR_ROLE_MAX_BYTES.min(take * 2));
        }
    }

    // ---- Pi & Gentle Shell

    pub fn pi_agent_dir(configured: Option<&str>) -> PathBuf {
        let Some(cfg) = configured.map(str::trim).filter(|s| !s.is_empty()) else {
            return home_dir().join(".pi/agent");
        };
        if let Some(rest) = cfg.strip_prefix('~') {
            let trimmed = rest.trim_start_matches(['/', '\\']);
            if trimmed.is_empty() {
                home_dir()
            } else {
                home_dir().join(trimmed)
            }
        } else {
            PathBuf::from(cfg)
        }
    }

    pub fn pi_sources(
        pi: &PiConfig,
        shell: &GentleShellConfig,
        pi_agent_override: Option<&Path>,
        shell_agent_override: Option<&Path>,
    ) -> Vec<(String, PathBuf)> {
        let mut sources = Vec::new();
        let shell_root = shell_agent_override
            .map(Path::to_path_buf)
            .unwrap_or_else(|| home_dir().join(".gentle-shell/agent"))
            .join("sessions");
        if shell.sessions && shell_root.is_dir() {
            sources.push(("gentle-shell".to_string(), shell_root));
        }
        if pi.sessions {
            let pi_dir = pi_agent_override
                .map(Path::to_path_buf)
                .unwrap_or_else(|| {
                    let env = std::env::var("PI_CODING_AGENT_DIR").ok();
                    Self::pi_agent_dir(env.as_deref())
                });
            let pi_root = pi_dir.join("sessions");
            let dup = sources.iter().any(|(_, p)| {
                p.to_string_lossy()
                    .eq_ignore_ascii_case(&pi_root.to_string_lossy())
            });
            if !dup {
                sources.push(("pi".to_string(), pi_root));
            }
        }
        sources
    }

    fn trim_pi_cache(&self, keep: &[(String, PathBuf)]) {
        let keep_set: HashSet<String> = keep
            .iter()
            .map(|(_, p)| p.to_string_lossy().to_ascii_lowercase())
            .collect();
        let mut c = self.caches.lock().unwrap();
        let gone_roots: Vec<PathBuf> = c
            .pi_discovery
            .keys()
            .filter(|r| !keep_set.contains(&r.to_string_lossy().to_ascii_lowercase()))
            .cloned()
            .collect();
        for root in gone_roots {
            if let Some((_, files)) = c.pi_discovery.remove(&root) {
                for f in files {
                    c.pi_details.remove(&f);
                }
            }
        }
    }

    pub fn read_pi(
        &self,
        sessions_root: Option<&Path>,
        titles: bool,
        tool: &str,
    ) -> Vec<AgentSession> {
        let root = sessions_root
            .map(Path::to_path_buf)
            .unwrap_or_else(|| {
                let env = std::env::var("PI_CODING_AGENT_DIR").ok();
                Self::pi_agent_dir(env.as_deref()).join("sessions")
            });
        if !root.is_dir() {
            return Vec::new();
        }
        let cutoff = SystemTime::now() - Duration::from_secs(3 * 3600);
        let candidates = {
            let mut c = self.caches.lock().unwrap();
            let stale = c
                .pi_discovery
                .get(&root)
                .is_none_or(|(at, _)| at.elapsed() >= Duration::from_secs(30));
            if stale {
                let mut found = Vec::new();
                collect_files_matching(&root, &mut found, &|p| {
                    p.extension().and_then(|e| e.to_str()) == Some("jsonl")
                        && file_modified(p).is_some_and(|m| m > cutoff)
                });
                let active: HashSet<&PathBuf> = found.iter().collect();
                if let Some((_, prev)) = c.pi_discovery.get(&root) {
                    let drop_keys: Vec<PathBuf> = prev
                        .iter()
                        .filter(|p| !active.contains(*p))
                        .cloned()
                        .collect();
                    for k in drop_keys {
                        c.pi_details.remove(&k);
                    }
                }
                c.pi_discovery
                    .insert(root.clone(), (Instant::now(), found.clone()));
                found
            } else {
                c.pi_discovery.get(&root).unwrap().1.clone()
            }
        };

        let store_path = root
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("models-store.json");
        let windows = self.pi_context_windows(&store_path);

        let mut out = Vec::new();
        for path in candidates {
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            let modified = meta.modified().ok();
            if modified.is_none_or(|m| m <= cutoff) {
                continue;
            }
            let len = meta.len();
            let cached = self.caches.lock().unwrap().pi_details.get(&path).cloned();
            let unchanged = cached
                .as_ref()
                .is_some_and(|(mw, ml, mt, _)| *mw == modified && *ml == len && *mt == titles);
            let appended = cached.as_ref().is_some_and(|(_, ml, _, _)| len > *ml);
            let details = if unchanged {
                Some(cached.unwrap().3)
            } else {
                let prev = if appended {
                    cached.as_ref().map(|x| (&x.3, x.3.read_offset))
                } else {
                    None
                };
                let d = Self::read_pi_details(&path, prev, titles);
                if let Some(ref det) = d {
                    self.caches
                        .lock()
                        .unwrap()
                        .pi_details
                        .insert(path.clone(), (modified, len, titles, det.clone()));
                }
                d
            };
            let Some(d) = details else { continue };
            let Some(ref cwd) = d.cwd.as_deref().filter(|s| !s.is_empty()) else {
                continue;
            };
            let mut project = sanitize_label(&basename(cwd), AGY_MAX_PROJECT_CHARS)
                .unwrap_or_else(|| tool.to_string());
            if project.is_empty() {
                project = tool.to_string();
            }
            let id = sanitize_label(d.id.as_deref().unwrap_or(""), AGY_MAX_META_CHARS)
                .or_else(|| {
                    path.file_stem()
                        .and_then(|s| s.to_str())
                        .and_then(|s| sanitize_label(s, AGY_MAX_META_CHARS))
                })
                .unwrap_or_else(|| tool.to_string());
            let id_chars: Vec<char> = id.chars().collect();
            let short_id: String = if id_chars.len() <= 4 {
                id.clone()
            } else {
                id_chars[id_chars.len() - 4..].iter().collect()
            };
            let write_ms = modified.map(system_time_ms).unwrap_or_else(now_unix_ms);
            let last_write = d.last_activity_at.unwrap_or(write_ms);
            let fresh = now_unix_ms() - last_write <= PI_STALE_AFTER_MS;
            let open = d.turn_open && fresh;
            let ctx_win = d
                .provider
                .as_deref()
                .and_then(|p| windows.get(&p.to_ascii_lowercase()))
                .and_then(|m| d.model.as_deref().and_then(|mid| m.get(&mid.to_ascii_lowercase())))
                .copied();
            let has_usage = d.has_usage && d.tokens_complete;
            let has_input = has_usage && (d.input > 0 || d.cache_read > 0 || d.cache_write > 0);
            let created_ms = meta.created().ok().map(system_time_ms).unwrap_or(write_ms);

            let mut s = AgentSession::minimal(
                format!("{}:{}", tool, id),
                tool,
                format!("{}-{}", project.to_lowercase(), short_id),
                project,
                if open { "busy" } else { "idle" },
                None,
                last_write,
                created_ms,
            );
            s.model = d.model;
            s.effort = d.effort;
            s.total_tokens = has_usage.then_some(d.input + d.cache_read + d.cache_write + d.output);
            s.input_tokens = has_input.then_some(d.input + d.cache_write);
            s.output_tokens = has_usage.then_some(d.output);
            s.cached_input_tokens = has_usage.then_some(d.cache_read);
            s.reasoning_tokens = (has_usage && d.reasoning > 0).then_some(d.reasoning);
            s.last_input_tokens = (d.last_input_tokens > 0).then_some(d.last_input_tokens);
            s.context_window = ctx_win;
            s.turn_started_at = if open { d.turn_started_at } else { None };
            s.outcome = if open || !d.turn_closed {
                None
            } else {
                d.outcome
            };
            s.last_tool = d.last_tool;
            s.title = if titles {
                clean_title(d.title.as_deref())
            } else {
                None
            };
            out.push(s);
        }
        out
    }

    pub fn pi_context_windows(&self, store_path: &Path) -> HashMap<String, HashMap<String, i64>> {
        {
            let c = self.caches.lock().unwrap();
            if let Some((at, map)) = c.pi_context_windows.get(store_path) {
                if at.elapsed() < Duration::from_secs(60) {
                    return map.clone();
                }
            }
        }
        let mut map: HashMap<String, HashMap<String, i64>> = HashMap::new();
        if let Ok(text) = std::fs::read_to_string(store_path) {
            if let Ok(Value::Object(root)) = serde_json::from_str::<Value>(&text) {
                for (prov, pval) in root {
                    if let Some(arr) = pval.get("models").and_then(|v| v.as_array()) {
                        let mut models = HashMap::new();
                        for m in arr {
                            let id = m.get("id").and_then(|v| v.as_str()).filter(|s| !s.is_empty());
                            let w = m.get("contextWindow").and_then(|v| v.as_i64()).filter(|&n| n > 0);
                            if let (Some(id), Some(w)) = (id, w) {
                                models.insert(id.to_ascii_lowercase(), w);
                            }
                        }
                        if !models.is_empty() {
                            map.insert(prov.to_ascii_lowercase(), models);
                        }
                    }
                }
            }
        }
        self.caches
            .lock()
            .unwrap()
            .pi_context_windows
            .insert(store_path.to_path_buf(), (Instant::now(), map.clone()));
        map
    }

    fn read_pi_details(
        path: &Path,
        prev_with_offset: Option<(&PiDetails, u64)>,
        titles: bool,
    ) -> Option<PiDetails> {
        let mut f = File::open(path).ok()?;
        let len = f.metadata().ok()?.len();
        let (previous, prev_len) = match prev_with_offset {
            Some((p, off)) => (Some(p), off),
            None => (None, 0),
        };
        let resume = if previous.is_some() {
            prev_len.min(len)
        } else {
            0
        };
        let jumped = len - resume > PI_MAX_READ_BYTES as u64;
        let start = if jumped {
            len.saturating_sub(PI_MAX_READ_BYTES as u64)
        } else {
            resume
        };
        f.seek(SeekFrom::Start(start)).ok()?;
        let want = (len - start) as usize;
        let mut bytes = vec![0u8; want];
        let mut read = 0;
        while read < want {
            let n = f.read(&mut bytes[read..]).ok()?;
            if n == 0 {
                break;
            }
            read += n;
        }
        bytes.truncate(read);
        let last_nl = bytes.iter().rposition(|&b| b == b'\n')?;
        let complete = last_nl + 1;
        let mut parse_from = 0usize;
        let mut skipped: Option<(Option<String>, Option<String>, Option<i64>)> = None;

        if jumped && start > 0 {
            f.seek(SeekFrom::Start(start - 1)).ok()?;
            let mut one = [0u8; 1];
            if f.read(&mut one).ok()? == 1 && one[0] != b'\n' {
                skipped = Self::read_pi_record_head(&mut f, start, resume);
                if let Some(first_nl) = bytes[..complete].iter().position(|&b| b == b'\n') {
                    parse_from = first_nl + 1;
                } else {
                    parse_from = complete;
                }
            }
        }

        let header = if previous.is_none() && start > 0 {
            Self::read_pi_header(path)
        } else {
            None
        };
        let mut d = previous.cloned().unwrap_or_default();
        if let Some((hid, hcwd)) = header {
            d.id = hid.or(d.id);
            d.cwd = hcwd.or(d.cwd);
        }
        d.tokens_complete = previous.is_none_or(|p| p.tokens_complete) && !jumped;
        if !titles {
            d.title = None;
        }

        if let Some((stype, srole, sts)) = skipped {
            if stype.as_deref() == Some("message") {
                if let Some(role) = srole.as_deref() {
                    d.last_activity_at = sts.or(d.last_activity_at);
                    if role == "user" || role == "toolResult" {
                        d.turn_open = true;
                        d.turn_closed = false;
                        d.outcome = None;
                        if role == "user" {
                            d.turn_started_at = sts.or(d.turn_started_at);
                        }
                    } else if role == "assistant" {
                        let stop = Self::pi_tail_stop_reason(&bytes[..parse_from.saturating_sub(1)]);
                        if matches!(stop.as_deref(), Some("stop" | "length" | "aborted" | "error")) {
                            d.turn_open = false;
                            d.turn_closed = true;
                            d.outcome = Some(match stop.as_deref().unwrap() {
                                "stop" => "completed".to_string(),
                                "aborted" => "aborted".to_string(),
                                _ => "failed".to_string(),
                            });
                        } else {
                            d.turn_open = true;
                            d.outcome = None;
                        }
                    }
                }
            }
        }

        let text = String::from_utf8_lossy(&bytes[parse_from..complete]);
        for l in text.lines() {
            if l.is_empty() {
                continue;
            }
            let line_role = Self::pi_line_role(l);
            if line_role.as_deref() == Some("toolResult") {
                d.turn_open = true;
                d.turn_closed = false;
                d.outcome = None;
                continue;
            }
            if line_role.as_deref() == Some("system") {
                continue;
            }
            if d.turn_closed
                && d.outcome.as_deref() == Some("failed")
                && matches!(
                    Self::pi_line_type(l).as_deref(),
                    Some("context_edit" | "compaction")
                )
            {
                d.turn_open = true;
                d.turn_closed = false;
                d.outcome = None;
                continue;
            }
            if !l.contains("\"message\"")
                && !l.contains("\"session\"")
                && !l.contains("\"model_change\"")
                && !l.contains("\"thinking_level_change\"")
                && !l.contains("\"session_info\"")
            {
                continue;
            }
            let Ok(root) = serde_json::from_str::<Value>(l) else {
                continue;
            };
            match root.get("type").and_then(|v| v.as_str()) {
                Some("session") => {
                    d.id = root
                        .get("id")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                        .or(d.id);
                    d.cwd = root
                        .get("cwd")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                        .or(d.cwd);
                }
                Some("model_change") => {
                    d.provider = root
                        .get("provider")
                        .and_then(|v| v.as_str())
                        .and_then(|s| sanitize_label(s, AGY_MAX_META_CHARS))
                        .or(d.provider);
                    d.model = root
                        .get("modelId")
                        .and_then(|v| v.as_str())
                        .and_then(|s| sanitize_label(s, AGY_MAX_META_CHARS))
                        .or(d.model);
                }
                Some("thinking_level_change") => {
                    d.effort = root
                        .get("thinkingLevel")
                        .and_then(|v| v.as_str())
                        .and_then(|s| sanitize_label(s, AGY_MAX_META_CHARS))
                        .or(d.effort);
                }
                Some("session_info") if titles => {
                    d.title = root
                        .get("name")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                        .or(d.title);
                }
                Some("message") => {
                    let m = root.get("message");
                    let role = m.and_then(|x| x.get("role")).and_then(|v| v.as_str());
                    let ts = root
                        .get("timestamp")
                        .and_then(|v| v.as_str())
                        .and_then(iso_ms)
                        .or_else(|| {
                            m.and_then(|x| x.get("timestamp"))
                                .and_then(|v| v.as_str())
                                .and_then(iso_ms)
                        });
                    if role == Some("assistant") {
                        let m = m.unwrap();
                        d.model = m
                            .get("model")
                            .and_then(|v| v.as_str())
                            .and_then(|s| sanitize_label(s, AGY_MAX_META_CHARS))
                            .or(d.model);
                        d.provider = m
                            .get("provider")
                            .and_then(|v| v.as_str())
                            .and_then(|s| sanitize_label(s, AGY_MAX_META_CHARS))
                            .or(d.provider);
                        d.effort = m
                            .get("thinkingLevel")
                            .and_then(|v| v.as_str())
                            .and_then(|s| sanitize_label(s, AGY_MAX_META_CHARS))
                            .or(d.effort);
                        if let Some(u) = m.get("usage").filter(|v| v.is_object()) {
                            d.has_usage = true;
                            let ui = u.get("input").and_then(|v| v.as_i64()).unwrap_or(0);
                            let uo = u.get("output").and_then(|v| v.as_i64()).unwrap_or(0);
                            let ucr = u.get("cacheRead").and_then(|v| v.as_i64()).unwrap_or(0);
                            let ucw = u.get("cacheWrite").and_then(|v| v.as_i64()).unwrap_or(0);
                            let ur = u.get("reasoning").and_then(|v| v.as_i64()).unwrap_or(0);
                            d.input += ui;
                            d.output += uo;
                            d.cache_read += ucr;
                            d.cache_write += ucw;
                            d.reasoning += ur;
                            let req_in = ui + ucr + ucw;
                            if req_in > 0 {
                                d.last_input_tokens = req_in;
                            }
                        }
                        let stop = m.get("stopReason").and_then(|v| v.as_str());
                        if matches!(stop, Some("stop" | "length" | "aborted" | "error")) {
                            d.turn_open = false;
                            d.turn_closed = true;
                            d.outcome = Some(match stop.unwrap() {
                                "stop" => "completed".to_string(),
                                "aborted" => "aborted".to_string(),
                                _ => "failed".to_string(),
                            });
                        } else {
                            d.turn_open = true;
                            d.outcome = None;
                        }
                        if let Some(arr) = m.get("content").and_then(|v| v.as_array()) {
                            for block in arr {
                                if block.get("type").and_then(|v| v.as_str()) == Some("toolCall") {
                                    if let Some(tname) = block
                                        .get("name")
                                        .and_then(|v| v.as_str())
                                        .and_then(|s| sanitize_label(s, AGY_MAX_META_CHARS))
                                    {
                                        d.last_tool = Some(tname);
                                    }
                                }
                            }
                        }
                    } else if matches!(role, Some("user" | "toolResult")) {
                        d.turn_open = true;
                        d.turn_closed = false;
                        d.outcome = None;
                        if role == Some("user") {
                            d.turn_started_at = ts.or(d.turn_started_at);
                        }
                    }
                    d.last_activity_at = ts.or(d.last_activity_at);
                }
                _ => {}
            }
        }
        d.read_offset = start + complete as u64;
        Some(d)
    }

    fn pi_line_role(line: &str) -> Option<String> {
        let limit = line.len().min(PI_ROLE_SCAN_BYTES);
        let head_slice = utf8_floor(line, limit);
        let role_idx = head_slice.find("\"role\":\"")?;
        let head = head_slice[..role_idx].trim_end_matches([' ', '\t']);
        if head.ends_with("\"message\":{") {
            Self::pi_json_string(line, role_idx + 7)
        } else {
            None
        }
    }

    fn pi_line_type(line: &str) -> Option<String> {
        const KEY: &str = "{\"type\":\"";
        if line.starts_with(KEY) {
            Self::pi_json_string(line, KEY.len() - 1)
        } else {
            None
        }
    }

    fn read_pi_record_head(
        f: &mut File,
        window_start: u64,
        floor: u64,
    ) -> Option<(Option<String>, Option<String>, Option<i64>)> {
        let mut start = floor;
        let mut chunk = vec![0u8; PI_SCAN_CHUNK_BYTES];
        let mut pos = window_start;
        while pos > floor {
            let n = ((pos - floor) as usize).min(chunk.len());
            let at = pos - n as u64;
            f.seek(SeekFrom::Start(at)).ok()?;
            let mut got = 0;
            while got < n {
                let r = f.read(&mut chunk[got..n]).ok()?;
                if r == 0 {
                    break;
                }
                got += r;
            }
            if got == 0 {
                return None;
            }
            if let Some(nl) = chunk[..got].iter().rposition(|&b| b == b'\n') {
                start = at + nl as u64 + 1;
                break;
            }
            pos = at;
        }
        f.seek(SeekFrom::Start(start)).ok()?;
        let mut head = vec![0u8; PI_RECORD_HEAD_BYTES];
        let mut got = 0;
        while got < head.len() {
            let r = f.read(&mut head[got..]).ok()?;
            if r == 0 {
                break;
            }
            got += r;
        }
        if got == 0 {
            return None;
        }
        let text = String::from_utf8_lossy(&head[..got]);
        let rtype = Self::pi_head_string(&text, "\"type\":");
        let ts = Self::pi_head_string(&text, "\"timestamp\":").and_then(|s| iso_ms(&s));
        let role = Self::pi_line_role(&text);
        Some((rtype, role, ts))
    }

    fn pi_head_string(head: &str, key: &str) -> Option<String> {
        let at = head.find(key)?;
        let rest = head[at + key.len()..].trim_start_matches([' ', '\t']);
        Self::pi_json_string(rest, 0)
    }

    fn pi_tail_stop_reason(bytes: &[u8]) -> Option<String> {
        if bytes.is_empty() {
            return None;
        }
        let from = bytes.len().saturating_sub(PI_RECORD_TAIL_BYTES);
        let text = String::from_utf8_lossy(&bytes[from..]);
        let at = text.rfind("\"stopReason\":\"")?;
        Self::pi_json_string(&text, at + 13)
    }

    fn pi_json_string(text: &str, quote: usize) -> Option<String> {
        let bytes = text.as_bytes();
        if quote >= bytes.len() || bytes[quote] != b'"' {
            return None;
        }
        let mut i = quote + 1;
        while i < bytes.len() {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == b'"' {
                return serde_json::from_str::<String>(&text[quote..=i]).ok();
            }
            i += 1;
        }
        None
    }

    fn read_pi_header(path: &Path) -> Option<(Option<String>, Option<String>)> {
        let mut f = File::open(path).ok()?;
        let len = f.metadata().ok()?.len() as usize;
        let want = len.min(PI_HEADER_BYTES);
        let mut buf = vec![0u8; want];
        let mut read = 0;
        while read < want {
            let n = f.read(&mut buf[read..]).ok()?;
            if n == 0 {
                break;
            }
            read += n;
        }
        let end = buf[..read].iter().rposition(|&b| b == b'\n')?;
        for line in String::from_utf8_lossy(&buf[..end]).lines() {
            if let Ok(root) = serde_json::from_str::<Value>(line) {
                if root.get("type").and_then(|v| v.as_str()) == Some("session") {
                    return Some((
                        root.get("id").and_then(|v| v.as_str()).map(str::to_string),
                        root.get("cwd").and_then(|v| v.as_str()).map(str::to_string),
                    ));
                }
            }
        }
        None
    }

    // ---- Antigravity

    pub fn clear_antigravity_cache(&self) {
        let mut c = self.caches.lock().unwrap();
        c.agy_home = None;
        c.agy_discovery = None;
        c.agy_candidates.clear();
        c.agy_headers.clear();
        c.agy_truncated.clear();
        c.agy_annotations.clear();
        c.agy_details.clear();
        c.agy_cli_history = None;
    }

    pub fn read_antigravity(&self, home_override: Option<&Path>, titles: bool) -> Vec<AgentSession> {
        let home = home_override
            .map(Path::to_path_buf)
            .unwrap_or_else(home_dir);
        {
            let c = self.caches.lock().unwrap();
            if c.agy_home.as_ref() != Some(&home) {
                drop(c);
                self.clear_antigravity_cache();
                self.caches.lock().unwrap().agy_home = Some(home.clone());
            }
        }
        let app_root = home.join(".gemini/antigravity");
        let cli_root = home.join(".gemini/antigravity-cli");
        if !app_root.is_dir() && !cli_root.is_dir() {
            return Vec::new();
        }
        let cutoff = SystemTime::now() - Duration::from_secs(3 * 3600);
        let candidates = {
            let mut c = self.caches.lock().unwrap();
            let stale = c
                .agy_discovery
                .is_none_or(|at| at.elapsed() >= Duration::from_secs(30));
            if stale {
                let mut found: Vec<(SystemTime, AgyCandidate)> = Vec::new();
                Self::collect_agy_candidates(&app_root, false, cutoff, &mut found);
                Self::collect_agy_candidates(&cli_root, true, cutoff, &mut found);
                found.sort_by(|a, b| b.0.cmp(&a.0));
                let list: Vec<AgyCandidate> = found.into_iter().map(|x| x.1).collect();
                c.agy_candidates = list.clone();
                c.agy_discovery = Some(Instant::now());
                list
            } else {
                c.agy_candidates.clone()
            }
        };

        let mut cli_projects: Option<HashMap<String, String>> = None;
        let mut active_paths = HashSet::new();
        let mut active_anns = HashSet::new();
        let mut seen_ids = HashSet::new();
        let mut emitted = Vec::new();

        for cand in candidates {
            let Ok(meta) = std::fs::metadata(&cand.transcript_path) else {
                continue;
            };
            let modified = meta.modified().ok();
            if modified.is_none_or(|m| m <= cutoff) {
                continue;
            }
            active_paths.insert(cand.transcript_path.clone());

            let chunk0 = cand
                .transcript_path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join("chunks/transcript/00000000.jsonl");
            let has_prior_chunks =
                chunk0.is_file() && self.transcript_starts_later(&cand.transcript_path, &chunk0);
            let header_path = if has_prior_chunks {
                &chunk0
            } else {
                &cand.transcript_path
            };
            let Some(header) = self.read_agy_header_cached(&cand.transcript_path, header_path)
            else {
                continue;
            };
            if !header.is_user {
                continue;
            }

            let ann_path = cand
                .root_path
                .join("annotations")
                .join(format!("{}.pbtxt", cand.conv_id));
            if ann_path.is_file() {
                active_anns.insert(ann_path.clone());
            }
            let ann = self.read_agy_annotation_cached(&ann_path, titles);
            if ann.archived {
                continue;
            }
            let details = self.read_agy_details_cached(
                &cand.transcript_path,
                modified,
                meta.len(),
                has_prior_chunks,
            );

            let mut project = "Antigravity".to_string();
            if cand.is_cli {
                let map = cli_projects.get_or_insert_with(|| self.read_agy_cli_projects(&cli_root));
                if let Some(mapped) = map.get(&cand.conv_id).filter(|s| !s.is_empty()) {
                    project = mapped.clone();
                }
            }
            let title = if titles {
                ann.title.filter(|t| !t.is_empty() && t != &project)
            } else {
                None
            };
            let write_ms = modified.map(system_time_ms).unwrap_or_else(now_unix_ms);
            let created_ms = meta.created().ok().map(system_time_ms).unwrap_or(write_ms);
            let started_at = header.started_at_ms.unwrap_or(created_ms);
            let since = started_at.max(details.last_activity_at.unwrap_or(write_ms));
            let age = modified
                .and_then(|m| SystemTime::now().duration_since(m).ok())
                .unwrap_or(Duration::from_secs(999));
            let busy = details.in_flight && age < Duration::from_secs(180);
            let short_id: String = cand.conv_id.chars().take(4).collect();

            let has_tokens = details.tokens_complete
                && (details.input_tokens.is_some()
                    || details.output_tokens.is_some()
                    || details.cached_input_tokens.is_some());
            let input = has_tokens.then(|| details.input_tokens.unwrap_or(0));
            let output = has_tokens.then(|| details.output_tokens.unwrap_or(0));
            let cached = has_tokens.then(|| details.cached_input_tokens.unwrap_or(0));
            let total = if has_tokens {
                Some(input.unwrap() + output.unwrap() + cached.unwrap())
            } else {
                None
            };

            if seen_ids.insert(cand.conv_id.clone()) {
                let mut s = AgentSession::minimal(
                    format!("antigravity:{}", cand.conv_id),
                    "antigravity",
                    format!("{}-{}", project.to_lowercase(), short_id),
                    project,
                    if busy { "busy" } else { "idle" },
                    None,
                    since,
                    started_at,
                );
                s.model = details.model;
                s.total_tokens = total;
                s.input_tokens = input;
                s.output_tokens = output;
                s.cached_input_tokens = cached;
                s.turn_started_at = if busy { details.turn_started_at } else { None };
                s.outcome = if busy { None } else { details.outcome };
                s.last_tool = details.last_tool;
                s.title = title;
                emitted.push(s);
            }
        }

        let mut c = self.caches.lock().unwrap();
        c.agy_details.retain(|p, _| active_paths.contains(p));
        c.agy_headers.retain(|p, _| active_paths.contains(p));
        c.agy_truncated.retain(|p, _| active_paths.contains(p));
        c.agy_annotations.retain(|p, _| active_anns.contains(p));

        emitted.sort_by(|a, b| b.since.cmp(&a.since));
        emitted.truncate(AGY_MAX_SESSIONS);
        emitted
    }

    fn collect_agy_candidates(
        root: &Path,
        is_cli: bool,
        cutoff: SystemTime,
        dest: &mut Vec<(SystemTime, AgyCandidate)>,
    ) {
        let brain = root.join("brain");
        let Ok(entries) = std::fs::read_dir(&brain) else {
            return;
        };
        for ent in entries.flatten() {
            let conv_dir = ent.path();
            let conv_id = conv_dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string();
            if conv_id.trim().is_empty() || conv_id.starts_with('.') {
                continue;
            }
            let tp = conv_dir.join(".system_generated/logs/transcript.jsonl");
            if let Some(m) = file_modified(&tp).filter(|&t| t > cutoff) {
                dest.push((
                    m,
                    AgyCandidate {
                        transcript_path: tp,
                        root_path: root.to_path_buf(),
                        conv_id,
                        is_cli,
                    },
                ));
            }
        }
    }

    fn transcript_starts_later(&self, transcript_path: &Path, chunk0_path: &Path) -> bool {
        if let Some(&known) = self.caches.lock().unwrap().agy_truncated.get(transcript_path) {
            return known;
        }
        let Some(a) = Self::read_first_line(transcript_path) else {
            return true;
        };
        let Some(b) = Self::read_first_line(chunk0_path) else {
            return true;
        };
        let later = a != b;
        self.caches
            .lock()
            .unwrap()
            .agy_truncated
            .insert(transcript_path.to_path_buf(), later);
        later
    }

    fn read_first_line(path: &Path) -> Option<Vec<u8>> {
        let mut f = File::open(path).ok()?;
        let mut buf = Vec::new();
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            let n = f.read(&mut chunk).ok()?;
            if n == 0 {
                return None;
            }
            if let Some(nl) = chunk[..n].iter().position(|&b| b == b'\n') {
                buf.extend_from_slice(&chunk[..nl]);
                return Some(buf);
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.len() >= AGY_MAX_HEADER_BYTES {
                return None;
            }
        }
    }

    fn read_agy_header_cached(&self, cache_key: &Path, header_path: &Path) -> Option<AgyHeader> {
        if let Some(cached) = self.caches.lock().unwrap().agy_headers.get(cache_key).cloned() {
            return Some(cached);
        }
        let parsed = Self::read_agy_header(header_path)?;
        self.caches
            .lock()
            .unwrap()
            .agy_headers
            .insert(cache_key.to_path_buf(), parsed.clone());
        Some(parsed)
    }

    fn read_agy_header(path: &Path) -> Option<AgyHeader> {
        let line = Self::read_first_line(path)?;
        let slice = line.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&line);
        if slice.is_empty() {
            return None;
        }
        let root: Value = serde_json::from_slice(slice).ok()?;
        let is_user = root.get("type").and_then(|v| v.as_str()) == Some("USER_INPUT")
            || root.get("source").and_then(|v| v.as_str()) == Some("USER_EXPLICIT");
        let started_at_ms = root
            .get("created_at")
            .and_then(|v| v.as_str())
            .and_then(iso_ms);
        Some(AgyHeader {
            is_user,
            started_at_ms,
        })
    }

    fn read_agy_annotation_cached(&self, ann_path: &Path, titles: bool) -> AgyAnnotation {
        let Ok(meta) = std::fs::metadata(ann_path) else {
            return AgyAnnotation {
                last_write: None,
                length: 0,
                titles_enabled: titles,
                archived: false,
                title: None,
            };
        };
        let modified = meta.modified().ok();
        let len = meta.len();
        if let Some(cached) = self.caches.lock().unwrap().agy_annotations.get(ann_path).cloned() {
            if cached.last_write == modified
                && cached.length == len
                && (cached.titles_enabled || !titles)
            {
                return if titles {
                    cached
                } else {
                    AgyAnnotation { title: None, ..cached }
                };
            }
        }
        let (archived, title) = Self::read_agy_annotation(ann_path, titles);
        let entry = AgyAnnotation {
            last_write: modified,
            length: len,
            titles_enabled: titles,
            archived,
            title: if titles { title } else { None },
        };
        self.caches
            .lock()
            .unwrap()
            .agy_annotations
            .insert(ann_path.to_path_buf(), entry.clone());
        entry
    }

    pub fn read_agy_annotation(path: &Path, read_title: bool) -> (bool, Option<String>) {
        let Ok(f) = File::open(path) else {
            return (false, None);
        };
        let mut buf = Vec::new();
        if f.take(AGY_MAX_ANNOTATION_BYTES as u64)
            .read_to_end(&mut buf)
            .is_err()
        {
            return (false, None);
        }
        Self::parse_pbtxt_annotation(&String::from_utf8_lossy(&buf), read_title)
    }

    pub fn parse_pbtxt_annotation(text: &str, read_title: bool) -> (bool, Option<String>) {
        let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
        let chars: Vec<char> = text.chars().collect();
        let mut archived = false;
        let mut title: Option<String> = None;
        let mut depth: usize = 0;
        let mut i = 0usize;

        let skip_space_comments = |s: &[char], idx: &mut usize| {
            while *idx < s.len() {
                if s[*idx].is_whitespace() {
                    *idx += 1;
                } else if s[*idx] == '#' {
                    while *idx < s.len() && s[*idx] != '\n' {
                        *idx += 1;
                    }
                } else {
                    break;
                }
            }
        };

        let read_quoted = |s: &[char], idx: &mut usize, decode: bool| -> Option<String> {
            let quote = s[*idx];
            *idx += 1;
            let mut out = if decode { Some(Vec::new()) } else { None };
            while *idx < s.len() {
                let ch = s[*idx];
                *idx += 1;
                if ch == quote {
                    return out.map(|b| String::from_utf8_lossy(&b).into_owned());
                }
                if ch == '\\' && *idx < s.len() {
                    let esc = s[*idx];
                    *idx += 1;
                    if let Some(ref mut buf) = out {
                        match esc {
                            'a' => buf.push(0x07),
                            'b' => buf.push(0x08),
                            'f' => buf.push(0x0C),
                            'n' => buf.push(b'\n'),
                            'r' => buf.push(b'\r'),
                            't' => buf.push(b'\t'),
                            'v' => buf.push(0x0B),
                            '\\' => buf.push(b'\\'),
                            '\'' => buf.push(b'\''),
                            '"' => buf.push(b'"'),
                            'x' | 'X' => {
                                let mut val = 0u8;
                                for _ in 0..2 {
                                    if *idx < s.len() && s[*idx].is_ascii_hexdigit() {
                                        val = (val << 4) | s[*idx].to_digit(16).unwrap() as u8;
                                        *idx += 1;
                                    } else {
                                        break;
                                    }
                                }
                                buf.push(val);
                            }
                            '0'..='7' => {
                                let mut val = (esc as u8) - b'0';
                                for _ in 0..2 {
                                    if *idx < s.len() && ('0'..='7').contains(&s[*idx]) {
                                        val = (val << 3) | ((s[*idx] as u8) - b'0');
                                        *idx += 1;
                                    } else {
                                        break;
                                    }
                                }
                                buf.push(val);
                            }
                            'u' | 'U' => {
                                let max_d = if esc == 'u' { 4 } else { 8 };
                                let mut val = 0u32;
                                let mut cnt = 0;
                                while cnt < max_d && *idx < s.len() && s[*idx].is_ascii_hexdigit() {
                                    val = (val << 4) | s[*idx].to_digit(16).unwrap();
                                    *idx += 1;
                                    cnt += 1;
                                }
                                if cnt > 0 {
                                    if let Some(c) = char::from_u32(val) {
                                        let mut tmp = [0u8; 4];
                                        buf.extend_from_slice(c.encode_utf8(&mut tmp).as_bytes());
                                    }
                                }
                            }
                            other => {
                                let mut tmp = [0u8; 4];
                                buf.extend_from_slice(other.encode_utf8(&mut tmp).as_bytes());
                            }
                        }
                    } else {
                        match esc {
                            'x' | 'X' => {
                                for _ in 0..2 {
                                    if *idx < s.len() && s[*idx].is_ascii_hexdigit() {
                                        *idx += 1;
                                    } else {
                                        break;
                                    }
                                }
                            }
                            '0'..='7' => {
                                for _ in 0..2 {
                                    if *idx < s.len() && ('0'..='7').contains(&s[*idx]) {
                                        *idx += 1;
                                    } else {
                                        break;
                                    }
                                }
                            }
                            'u' | 'U' => {
                                let max_d = if esc == 'u' { 4 } else { 8 };
                                for _ in 0..max_d {
                                    if *idx < s.len() && s[*idx].is_ascii_hexdigit() {
                                        *idx += 1;
                                    } else {
                                        break;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    continue;
                }
                if let Some(ref mut buf) = out {
                    let mut tmp = [0u8; 4];
                    buf.extend_from_slice(ch.encode_utf8(&mut tmp).as_bytes());
                }
            }
            out.map(|b| String::from_utf8_lossy(&b).into_owned())
        };

        while i < chars.len() {
            skip_space_comments(&chars, &mut i);
            if i >= chars.len() {
                break;
            }
            let c = chars[i];
            if c == '{' {
                depth += 1;
                i += 1;
                continue;
            }
            if c == '}' {
                depth = depth.saturating_sub(1);
                i += 1;
                continue;
            }
            if c == '"' || c == '\'' {
                read_quoted(&chars, &mut i, false);
                continue;
            }
            if depth == 0 && (c.is_alphabetic() || c == '_') {
                let start = i;
                while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                    i += 1;
                }
                let key: String = chars[start..i].iter().collect();
                skip_space_comments(&chars, &mut i);
                if i < chars.len() && chars[i] == ':' {
                    i += 1;
                    skip_space_comments(&chars, &mut i);
                    if i < chars.len() && chars[i] == '{' {
                        depth += 1;
                        i += 1;
                    } else if key == "archived" && i < chars.len() {
                        let vs = i;
                        while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                            i += 1;
                        }
                        let val: String = chars[vs..i].iter().collect();
                        if val.eq_ignore_ascii_case("true") || val == "1" {
                            archived = true;
                        } else if val.eq_ignore_ascii_case("false") || val == "0" {
                            archived = false;
                        }
                    } else if key == "title" && i < chars.len() && (chars[i] == '"' || chars[i] == '\'')
                    {
                        let mut combined = String::new();
                        while i < chars.len() && (chars[i] == '"' || chars[i] == '\'') {
                            if let Some(part) = read_quoted(&chars, &mut i, read_title) {
                                if read_title {
                                    combined.push_str(&part);
                                }
                            }
                            skip_space_comments(&chars, &mut i);
                        }
                        if read_title {
                            if let Some(clean) = sanitize_title(&combined) {
                                title = Some(clean);
                            }
                        }
                    }
                }
                continue;
            }
            i += 1;
        }
        (archived, title)
    }

    fn read_agy_cli_projects(&self, cli_root: &Path) -> HashMap<String, String> {
        let history = cli_root.join("history.jsonl");
        let Ok(meta) = std::fs::metadata(&history) else {
            return HashMap::new();
        };
        let modified = meta.modified().ok();
        let len = meta.len();
        {
            let c = self.caches.lock().unwrap();
            if let Some((ref p, mw, ml, at, ref map)) = c.agy_cli_history {
                if p == &history
                    && mw == modified
                    && ml == len
                    && at.elapsed() < Duration::from_secs(60)
                {
                    return map.clone();
                }
            }
        }
        let mut map = HashMap::new();
        if let Ok(mut f) = File::open(&history) {
            let start = len.saturating_sub(AGY_MAX_CLI_HISTORY_BYTES as u64);
            if f.seek(SeekFrom::Start(start)).is_ok() {
                let mut buf = Vec::new();
                if f.take(AGY_MAX_CLI_HISTORY_BYTES as u64)
                    .read_to_end(&mut buf)
                    .is_ok()
                {
                    let skip = if start > 0 { 1 } else { 0 };
                    for line in String::from_utf8_lossy(&buf).lines().skip(skip) {
                        let clean = line.strip_prefix('\u{FEFF}').unwrap_or(line);
                        if let Ok(root) = serde_json::from_str::<Value>(clean) {
                            let conv = root.get("conversationId").and_then(|v| v.as_str());
                            let ws = root.get("workspace").and_then(|v| v.as_str());
                            if let (Some(c), Some(w)) = (conv, ws) {
                                if !c.trim().is_empty() && !w.trim().is_empty() {
                                    if let Some(proj) =
                                        sanitize_label(&basename(w), AGY_MAX_PROJECT_CHARS)
                                    {
                                        map.insert(c.to_string(), proj);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        self.caches.lock().unwrap().agy_cli_history =
            Some((history, modified, len, Instant::now(), map.clone()));
        map
    }

    fn read_agy_details_cached(
        &self,
        path: &Path,
        modified: Option<SystemTime>,
        len: u64,
        has_prior_chunks: bool,
    ) -> AgyDetails {
        let cached = self.caches.lock().unwrap().agy_details.get(path).cloned();
        if let Some((mw, ml, ref det)) = cached {
            if mw == modified && ml == len && det.has_prior_chunks == has_prior_chunks {
                return det.clone();
            }
        }
        let appended = cached
            .as_ref()
            .is_some_and(|(_, ml, det)| len > *ml && det.has_prior_chunks == has_prior_chunks);
        let prev = if appended {
            cached.as_ref().map(|x| &x.2)
        } else {
            None
        };
        let details = Self::read_agy_details(path, prev, has_prior_chunks);
        self.caches
            .lock()
            .unwrap()
            .agy_details
            .insert(path.to_path_buf(), (modified, len, details.clone()));
        details
    }

    fn read_agy_details(
        path: &Path,
        prev: Option<&AgyDetails>,
        has_prior_chunks: bool,
    ) -> AgyDetails {
        let Ok(mut f) = File::open(path) else {
            return prev.cloned().unwrap_or_default();
        };
        let Ok(len) = f.metadata().map(|m| m.len()) else {
            return prev.cloned().unwrap_or_default();
        };
        let mut start = prev.map(|p| p.read_offset.min(len)).unwrap_or(0);
        let jumped = len - start > AGY_MAX_READ_BYTES as u64;
        if jumped {
            start = len - AGY_MAX_READ_BYTES as u64;
        }
        if f.seek(SeekFrom::Start(start)).is_err() {
            return prev.cloned().unwrap_or_default();
        }
        let want = (len - start) as usize;
        let mut buf = vec![0u8; want];
        let mut read = 0;
        while read < want {
            let Ok(n) = f.read(&mut buf[read..]) else {
                break;
            };
            if n == 0 {
                break;
            }
            read += n;
        }
        buf.truncate(read);

        let mut d = prev.cloned().unwrap_or_default();
        d.has_prior_chunks = has_prior_chunks;
        d.tokens_complete =
            !has_prior_chunks && !jumped && prev.map(|p| p.tokens_complete).unwrap_or(start == 0);
        if !d.tokens_complete {
            d.input_tokens = None;
            d.output_tokens = None;
            d.cached_input_tokens = None;
        }
        if read == 0 {
            d.read_offset = start;
            return d;
        }
        let Some(last_nl) = buf.iter().rposition(|&b| b == b'\n') else {
            d.in_flight = true;
            d.outcome = None;
            d.read_offset = start;
            return d;
        };
        let mut parse_from = 0usize;
        if jumped && start > 0 {
            if let Some(first_nl) = buf[..=last_nl].iter().position(|&b| b == b'\n') {
                parse_from = first_nl + 1;
            }
        }
        let has_trailing_partial = last_nl < read - 1;
        let mut parsed_any = false;

        let slice_str = String::from_utf8_lossy(&buf[parse_from..=last_nl]);
        for raw_line in slice_str.lines() {
            let line = raw_line.strip_prefix('\u{FEFF}').unwrap_or(raw_line).trim();
            if line.is_empty() {
                continue;
            }
            let Ok(rec) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            parsed_any = true;
            let rtype = rec.get("type").and_then(|v| v.as_str()).unwrap_or("");
            let ts = rec
                .get("created_at")
                .and_then(|v| v.as_str())
                .and_then(iso_ms);
            match rtype {
                "USER_INPUT" => {
                    d.in_flight = true;
                    d.outcome = None;
                    d.turn_started_at = ts.or(d.turn_started_at);
                    d.last_activity_at = ts.or(d.last_activity_at);
                }
                "PLANNER_RESPONSE" => {
                    d.model = rec
                        .get("model")
                        .and_then(|v| v.as_str())
                        .and_then(|s| sanitize_label(s, AGY_MAX_META_CHARS))
                        .or(d.model);
                    let mut has_tcs = false;
                    if let Some(tcs) = rec.get("tool_calls").and_then(|v| v.as_array()) {
                        if !tcs.is_empty() {
                            has_tcs = true;
                            for tc in tcs {
                                if let Some(tn) = tc
                                    .get("name")
                                    .and_then(|v| v.as_str())
                                    .and_then(|s| sanitize_label(s, AGY_MAX_META_CHARS))
                                {
                                    d.last_tool = Some(tn);
                                }
                            }
                        }
                    }
                    if d.tokens_complete {
                        let inp = rec.get("input_tokens").and_then(|v| v.as_i64());
                        let outp = rec.get("output_tokens").and_then(|v| v.as_i64());
                        let cache = rec.get("cache_read_tokens").and_then(|v| v.as_i64());
                        if inp.is_some() || outp.is_some() || cache.is_some() {
                            d.input_tokens = Some(d.input_tokens.unwrap_or(0) + inp.unwrap_or(0));
                            d.output_tokens =
                                Some(d.output_tokens.unwrap_or(0) + outp.unwrap_or(0));
                            d.cached_input_tokens =
                                Some(d.cached_input_tokens.unwrap_or(0) + cache.unwrap_or(0));
                        }
                    }
                    let st = rec.get("status").and_then(|v| v.as_str()).unwrap_or("");
                    if st == "ERROR" {
                        d.in_flight = false;
                        d.outcome = Some("failed".to_string());
                    } else if st == "RUNNING" || has_tcs {
                        d.in_flight = true;
                        d.outcome = None;
                    } else {
                        d.in_flight = false;
                        d.outcome = Some("completed".to_string());
                    }
                    d.last_activity_at = ts.or(d.last_activity_at);
                }
                "ERROR_MESSAGE" => {
                    d.in_flight = false;
                    d.outcome = Some("failed".to_string());
                    d.last_activity_at = ts.or(d.last_activity_at);
                }
                _ => {
                    d.last_activity_at = ts.or(d.last_activity_at);
                }
            }
        }
        if has_trailing_partial || (jumped && !parsed_any) {
            d.in_flight = true;
            d.outcome = None;
        }
        d.read_offset = start + last_nl as u64 + 1;
        d
    }

    // ---- Warp / Oz

    pub fn warp_db_path(home_override: Option<&Path>) -> PathBuf {
        let home = home_override
            .map(Path::to_path_buf)
            .unwrap_or_else(home_dir);
        home.join("Library/Group Containers/2BBY89MBSN.dev.warp/Library/Application Support/dev.warp.Warp-Stable/warp.sqlite")
    }

    fn clear_warp_cache(&self) {
        let mut c = self.caches.lock().unwrap();
        c.warp_oz_cache = None;
        c.warp_oz_bundle_logged = false;
    }

    fn path_in_macos_app_bundle(path: &Path) -> bool {
        let mut prev_is_app = false;
        for comp in path.components() {
            let s = comp.as_os_str().to_string_lossy();
            if prev_is_app && s.eq_ignore_ascii_case("Contents") {
                return true;
            }
            prev_is_app = s.to_ascii_lowercase().ends_with(".app");
        }
        false
    }

    fn is_macos_gui_app_wrapper(path: &Path) -> bool {
        if Self::path_in_macos_app_bundle(path) {
            return true;
        }
        if let Ok(canon) = std::fs::canonicalize(path) {
            if Self::path_in_macos_app_bundle(&canon) {
                return true;
            }
        }
        // Also detect thin shell wrappers (e.g. symlinked or copied scripts) that exec into a .app GUI binary.
        if let Ok(meta) = std::fs::metadata(path) {
            if meta.len() > 0 && meta.len() <= 4096 {
                if let Ok(bytes) = std::fs::read(path) {
                    if !bytes.starts_with(b"\xcf\xfa\xed\xfe")
                        && !bytes.starts_with(b"\xfe\xed\xfa\xcf")
                        && !bytes.starts_with(b"\xca\xfe\xba\xbe")
                        && !bytes.starts_with(b"\x7fELF")
                    {
                        let text = String::from_utf8_lossy(&bytes).to_ascii_lowercase();
                        if text.contains(".app/contents/")
                            || text.contains("/contents/macos/")
                            || text.contains("/../../macos/")
                        {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    async fn read_warp(&self, cfg: &WarpConfig) -> Vec<AgentSession> {
        let db_path = Self::warp_db_path(None);
        let sqlite_rows = if db_path.is_file() {
            let sqlite_bin = find_tool("sqlite3")
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|| "/usr/bin/sqlite3".to_string());
            let summary_col = if cfg.share_session_titles {
                "ac.summary"
            } else {
                "NULL"
            };
            let query = format!(
                "SELECT ac.conversation_id AS conversation_id, \
                 ac.last_modified_at AS last_modified_at, \
                 {summary_col} AS summary, \
                 json_extract(ac.conversation_data, '$.run_id') AS run_id, \
                 CAST(json_extract(ac.conversation_data, '$.conversation_usage_metadata.total_charged_usage.input_tokens') AS INTEGER) AS input_tokens, \
                 CAST(json_extract(ac.conversation_data, '$.conversation_usage_metadata.total_charged_usage.output_tokens') AS INTEGER) AS output_tokens, \
                 CAST(json_extract(ac.conversation_data, '$.conversation_usage_metadata.total_charged_usage.input_cache_read_tokens') AS INTEGER) AS cached_input_tokens, \
                 q.working_directory AS working_directory, \
                 q.output_status AS output_status, \
                 q.model_id AS model_id, \
                 q.coding_model_id AS coding_model_id, \
                 q.start_ts AS start_ts \
                 FROM agent_conversations ac \
                 LEFT JOIN ai_queries q ON q.id = (\
                   SELECT q2.id FROM ai_queries q2 \
                   WHERE q2.conversation_id = ac.conversation_id \
                   ORDER BY q2.id DESC LIMIT 1\
                 ) \
                 WHERE ac.last_modified_at >= datetime('now', '-7 days') \
                 ORDER BY ac.last_modified_at DESC LIMIT {WARP_MAX_SESSIONS};"
            );
            let db_str = db_path.to_string_lossy().into_owned();
            run_tool(
                &sqlite_bin,
                &["-readonly", "-json", &db_str, &query],
                Duration::from_secs(3),
                None,
                &[],
            )
            .await
            .ok()
            .filter(|r| r.exit_code == 0)
            .map(|r| r.output)
            .unwrap_or_default()
        } else {
            String::new()
        };

        let oz_runs = if cfg.include_cloud_runs {
            self.read_oz_runs_cached().await
        } else {
            Vec::new()
        };
        Self::merge_warp_sessions(
            &sqlite_rows,
            &oz_runs,
            cfg.share_session_titles,
            cfg.include_cloud_runs,
            now_unix_ms(),
        )
    }

    async fn read_oz_runs_cached(&self) -> Vec<OzRunRecord> {
        let (cached_rows, should_spawn) = {
            let mut c = self.caches.lock().unwrap();
            let stale = c
                .warp_oz_cache
                .as_ref()
                .is_none_or(|(at, _)| at.elapsed() >= Duration::from_secs(WARP_OZ_REFRESH_SECS));
            let spawn = stale && !c.warp_oz_inflight;
            if spawn {
                c.warp_oz_inflight = true;
            }
            (
                c.warp_oz_cache
                    .as_ref()
                    .map(|(_, rows)| rows.clone())
                    .unwrap_or_default(),
                spawn,
            )
        };
        if should_spawn {
            let caches = self.caches.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let oz_candidate = find_tool("oz");
                    #[cfg(target_os = "macos")]
                    let skipped_bundle = oz_candidate
                        .as_ref()
                        .filter(|p| Self::is_macos_gui_app_wrapper(p))
                        .cloned();
                    #[cfg(not(target_os = "macos"))]
                    let skipped_bundle: Option<PathBuf> = None;

                    let next = if let Some(ref bundle_oz) = skipped_bundle {
                        let mut c = caches.lock().unwrap();
                        if !c.warp_oz_bundle_logged {
                            c.warp_oz_bundle_logged = true;
                            tracing::info!(
                                "warp oz polling skipped: {} executes inside a macOS .app GUI bundle and would flash the Dock",
                                bundle_oz.display()
                            );
                        }
                        drop(c);
                        Some(Vec::new())
                    } else {
                        match oz_candidate {
                            Some(oz_bin) => {
                                let oz_str = oz_bin.to_string_lossy().into_owned();
                                match run_tool(
                                    &oz_str,
                                    &["run", "list", "--limit", "15", "--output-format", "json"],
                                    Duration::from_secs(10),
                                    None,
                                    &[],
                                )
                                .await
                                {
                                    Ok(out) if out.exit_code == 0 => {
                                        Some(Self::parse_oz_runs_json(&out.output))
                                    }
                                    _ => None,
                                }
                            }
                            None => Some(Vec::new()),
                        }
                    };
                    let mut c = caches.lock().unwrap();
                    c.warp_oz_inflight = false;
                    if let Some(rows) = next {
                        c.warp_oz_cache = Some((Instant::now(), rows));
                    } else if let Some((_, existing)) = c.warp_oz_cache.take() {
                        // Back off failed refreshes by bumping timestamp while preserving stale rows.
                        c.warp_oz_cache = Some((Instant::now(), existing));
                    } else {
                        c.warp_oz_cache = Some((Instant::now(), Vec::new()));
                    }
                });
            } else {
                self.caches.lock().unwrap().warp_oz_inflight = false;
            }
        }
        cached_rows
    }

    fn parse_oz_runs_json(raw: &str) -> Vec<OzRunRecord> {
        let Ok(doc) = serde_json::from_str::<Value>(raw) else {
            return Vec::new();
        };
        let Some(runs) = doc.get("runs").and_then(|v| v.as_array()) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for run in runs {
            let Some(obj) = run.as_object() else {
                continue;
            };
            let Some(run_id) = obj
                .get("run_id")
                .or_else(|| obj.get("agent_id"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let conversation_id = obj
                .get("conversation_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let state = obj
                .get("state")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_ascii_uppercase();
            let execution_location = obj
                .get("execution_location")
                .and_then(|v| v.as_str())
                .unwrap_or("LOCAL")
                .trim()
                .to_ascii_uppercase();
            let source = obj
                .get("source")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_ascii_uppercase();
            let title = obj
                .get("title")
                .and_then(|v| v.as_str())
                .and_then(sanitize_title);
            let created_at_ms = obj
                .get("created_at")
                .and_then(|v| v.as_str())
                .and_then(warp_ts_ms)
                .unwrap_or(0);
            let updated_at_ms = obj
                .get("updated_at")
                .and_then(|v| v.as_str())
                .and_then(warp_ts_ms)
                .unwrap_or(created_at_ms);

            let usage = obj.get("request_usage").and_then(|v| v.as_object());
            let total_tokens = usage
                .and_then(|u| u.get("total_tokens"))
                .and_then(|v| v.as_i64())
                .filter(|&n| n > 0);
            let mut input_sum = 0i64;
            let mut cache_sum = 0i64;
            let mut output_sum = 0i64;
            let mut saw_usage_breakdown = false;
            if let Some(by_cat) = usage
                .and_then(|u| u.get("usage_by_category"))
                .and_then(|v| v.as_object())
            {
                for cat_val in by_cat.values() {
                    let Some(cat_obj) = cat_val.as_object() else {
                        continue;
                    };
                    for bucket_key in ["byok_inference_usage", "warp_inference_usage", "inference_usage"] {
                        if let Some(models_map) =
                            cat_obj.get(bucket_key).and_then(|v| v.as_object())
                        {
                            for model_val in models_map.values() {
                                if let Some(tc) =
                                    model_val.get("token_count").and_then(|v| v.as_object())
                                {
                                    saw_usage_breakdown = true;
                                    input_sum +=
                                        tc.get("input").and_then(|v| v.as_i64()).unwrap_or(0);
                                    cache_sum += tc
                                        .get("input_cache_read")
                                        .and_then(|v| v.as_i64())
                                        .unwrap_or(0);
                                    output_sum +=
                                        tc.get("output").and_then(|v| v.as_i64()).unwrap_or(0);
                                }
                            }
                        }
                    }
                }
            }
            let primary_model = obj
                .get("model_id")
                .and_then(|v| v.as_str())
                .and_then(|s| sanitize_label(s, AGY_MAX_META_CHARS))
                .or_else(|| {
                    usage
                        .and_then(|u| u.get("model_token_usage"))
                        .and_then(|v| v.as_array())
                        .and_then(|arr| {
                            arr.iter()
                                .filter(|m| {
                                    m.get("tokens_by_category")
                                        .and_then(|c| c.get("primary_agent"))
                                        .is_some()
                                })
                                .max_by_key(|m| {
                                    m.get("total_tokens").and_then(|v| v.as_i64()).unwrap_or(0)
                                })
                                .or_else(|| arr.first())
                        })
                        .and_then(|m| m.get("model_id"))
                        .and_then(|v| v.as_str())
                        .and_then(|s| sanitize_label(s, AGY_MAX_META_CHARS))
                });

            out.push(OzRunRecord {
                run_id: run_id.to_string(),
                conversation_id,
                state,
                execution_location,
                source,
                title,
                created_at_ms,
                updated_at_ms,
                model: primary_model,
                total_tokens,
                input_tokens: saw_usage_breakdown.then_some(input_sum),
                output_tokens: saw_usage_breakdown.then_some(output_sum),
                cached_input_tokens: saw_usage_breakdown.then_some(cache_sum),
            });
        }
        out
    }

    fn merge_warp_sessions(
        sqlite_json: &str,
        oz_runs: &[OzRunRecord],
        share_titles: bool,
        include_cloud_runs: bool,
        now_ms: i64,
    ) -> Vec<AgentSession> {
        let mut by_conv: HashMap<String, &OzRunRecord> = HashMap::new();
        let mut by_run: HashMap<String, &OzRunRecord> = HashMap::new();
        for run in oz_runs {
            if let Some(ref cid) = run.conversation_id {
                by_conv
                    .entry(cid.clone())
                    .and_modify(|cur| {
                        if run.updated_at_ms > cur.updated_at_ms {
                            *cur = run;
                        }
                    })
                    .or_insert(run);
            }
            by_run.insert(run.run_id.clone(), run);
        }

        let mut out = Vec::new();
        let mut seen_runs: HashSet<String> = HashSet::new();
        let mut seen_convs: HashSet<String> = HashSet::new();

        if let Ok(Value::Array(rows)) = serde_json::from_str::<Value>(sqlite_json) {
            for row in rows {
                let Some(obj) = row.as_object() else {
                    continue;
                };
                let Some(conv_id) = obj
                    .get("conversation_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                if !seen_convs.insert(conv_id.to_string()) {
                    continue;
                }
                let run_id = obj
                    .get("run_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let oz = run_id
                    .and_then(|rid| by_run.get(rid).copied())
                    .or_else(|| by_conv.get(conv_id).copied());
                if let Some(r) = oz {
                    seen_runs.insert(r.run_id.clone());
                }

                let modified_ms = obj
                    .get("last_modified_at")
                    .and_then(|v| v.as_str())
                    .and_then(warp_ts_ms)
                    .unwrap_or(0);
                let start_ms = obj
                    .get("start_ts")
                    .and_then(|v| v.as_str())
                    .and_then(warp_ts_ms)
                    .unwrap_or(modified_ms);
                let since = oz
                    .map(|r| r.updated_at_ms.max(modified_ms))
                    .unwrap_or(modified_ms)
                    .max(start_ms);
                let started_at = oz
                    .filter(|r| r.created_at_ms > 0)
                    .map(|r| r.created_at_ms)
                    .unwrap_or(start_ms);

                let (raw_summary, summary_cwd) =
                    Self::parse_warp_summary(obj.get("summary").and_then(|v| v.as_str()));

                let cwd = obj
                    .get("working_directory")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .or(summary_cwd.as_deref())
                    .unwrap_or("");
                let project = if cwd.is_empty() {
                    "Warp".to_string()
                } else {
                    let b = basename(cwd);
                    if b.is_empty() { "Warp".to_string() } else { b }
                };

                let raw_status = obj
                    .get("output_status")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().trim_matches('"').to_ascii_lowercase())
                    .unwrap_or_default();

                let (status, waiting_for, outcome) = if let Some(r) = oz {
                    let sqlite_newer_than_oz = modified_ms > r.updated_at_ms + 3_000;
                    let recently_modified =
                        now_ms - modified_ms >= 0 && now_ms - modified_ms <= WARP_ACTIVE_GRACE_MS;
                    match r.state.as_str() {
                        "IN_PROGRESS" => ("busy".to_string(), None, None),
                        "BLOCKED" => ("waiting".to_string(), Some("input".to_string()), None),
                        _ if matches!(
                            raw_status.as_str(),
                            "pending" | "inprogress" | "in_progress" | "running"
                        ) =>
                        {
                            ("busy".to_string(), None, None)
                        }
                        _ if recently_modified => ("busy".to_string(), None, None),
                        _ if sqlite_newer_than_oz => {
                            ("idle".to_string(), None, Some("completed".to_string()))
                        }
                        "FAILED" | "ERRORED" => {
                            ("failed".to_string(), None, Some("failed".to_string()))
                        }
                        "SUCCEEDED" => ("idle".to_string(), None, Some("completed".to_string())),
                        "CANCELLED" => ("stopped".to_string(), None, Some("aborted".to_string())),
                        _ => ("idle".to_string(), None, None),
                    }
                } else {
                    match raw_status.as_str() {
                        "pending" | "inprogress" | "in_progress" | "running" => {
                            ("busy".to_string(), None, None)
                        }
                        "failed" => ("failed".to_string(), None, Some("failed".to_string())),
                        "cancelled" => ("stopped".to_string(), None, Some("aborted".to_string())),
                        _ if now_ms - modified_ms >= 0
                            && now_ms - modified_ms <= WARP_ACTIVE_GRACE_MS
                            && modified_ms > start_ms =>
                        {
                            ("busy".to_string(), None, None)
                        }
                        "completed" => ("idle".to_string(), None, Some("completed".to_string())),
                        _ => ("idle".to_string(), None, None),
                    }
                };

                let sql_model = obj
                    .get("coding_model_id")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        obj.get("model_id")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.trim().is_empty())
                    })
                    .and_then(|s| sanitize_label(s, AGY_MAX_META_CHARS));
                let model = oz.and_then(|r| r.model.clone()).or(sql_model);

                let oz_title = oz.and_then(|r| r.title.clone());
                let title = if share_titles {
                    oz_title.or(raw_summary)
                } else {
                    None
                };

                let short = OpenCodeSessions::short_id(conv_id);
                let name = title.clone().unwrap_or_else(|| {
                    if project != "Warp" {
                        project.clone()
                    } else {
                        format!("Warp {}", short)
                    }
                });

                let mut s = AgentSession::minimal(
                    format!("warp:{}", conv_id),
                    "warp",
                    name,
                    project,
                    status,
                    waiting_for,
                    since,
                    started_at,
                );
                s.model = model;
                s.outcome = outcome;
                s.title = title;
                if let Some(r) = oz {
                    s.total_tokens = r.total_tokens;
                    s.input_tokens = r.input_tokens;
                    s.output_tokens = r.output_tokens;
                    s.cached_input_tokens = r.cached_input_tokens;
                } else {
                    let sql_in = obj.get("input_tokens").and_then(|v| v.as_i64());
                    let sql_out = obj.get("output_tokens").and_then(|v| v.as_i64());
                    let sql_cache = obj.get("cached_input_tokens").and_then(|v| v.as_i64());
                    if sql_in.is_some() || sql_out.is_some() || sql_cache.is_some() {
                        let total = sql_in.unwrap_or(0)
                            + sql_out.unwrap_or(0)
                            + sql_cache.unwrap_or(0);
                        s.total_tokens = (total > 0).then_some(total);
                        s.input_tokens = sql_in;
                        s.output_tokens = sql_out;
                        s.cached_input_tokens = sql_cache;
                    }
                }
                if s.status == "busy" {
                    s.turn_started_at = Some(since);
                }
                out.push(s);
            }
        }

        if include_cloud_runs {
            for run in oz_runs {
                if seen_runs.contains(&run.run_id) {
                    continue;
                }
                if let Some(ref cid) = run.conversation_id {
                    if seen_convs.contains(cid) {
                        continue;
                    }
                }
                let is_remote = run.execution_location == "REMOTE" || run.source != "LOCAL";
                if !is_remote {
                    continue;
                }
                let (status, waiting_for, outcome) = match run.state.as_str() {
                    "IN_PROGRESS" => ("busy".to_string(), None, None),
                    "BLOCKED" => ("waiting".to_string(), Some("input".to_string()), None),
                    "FAILED" | "ERRORED" => {
                        ("failed".to_string(), None, Some("failed".to_string()))
                    }
                    "CANCELLED" => ("stopped".to_string(), None, Some("aborted".to_string())),
                    "SUCCEEDED" => ("idle".to_string(), None, Some("completed".to_string())),
                    _ => ("idle".to_string(), None, None),
                };
                let short = OpenCodeSessions::short_id(&run.run_id);
                let title = if share_titles {
                    run.title.clone()
                } else {
                    None
                };
                let project = if run.execution_location == "REMOTE" {
                    "Oz Cloud".to_string()
                } else {
                    format!("Oz {}", run.source.to_ascii_lowercase())
                };
                let name = title.clone().unwrap_or_else(|| format!("Oz {}", short));
                let mut s = AgentSession::minimal(
                    format!("warp:run:{}", run.run_id),
                    "warp",
                    name,
                    project,
                    status,
                    waiting_for,
                    run.updated_at_ms,
                    run.created_at_ms,
                );
                s.model = run.model.clone();
                s.outcome = outcome;
                s.title = title;
                s.total_tokens = run.total_tokens;
                s.input_tokens = run.input_tokens;
                s.output_tokens = run.output_tokens;
                s.cached_input_tokens = run.cached_input_tokens;
                if s.status == "busy" {
                    s.turn_started_at = Some(run.updated_at_ms);
                }
                out.push(s);
            }
        }

        out.sort_by(|a, b| b.since.cmp(&a.since));
        out.truncate(WARP_MAX_SESSIONS);
        out
    }

    fn parse_warp_summary(raw: Option<&str>) -> (Option<String>, Option<String>) {
        let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
            return (None, None);
        };
        if raw.starts_with('{') {
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw) {
                let title = ["title", "summary", "initial_query"]
                    .iter()
                    .filter_map(|k| map.get(*k).and_then(|v| v.as_str()))
                    .find_map(sanitize_title);
                let cwd = map
                    .get("initial_working_directory")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                return (title, cwd);
            }
        }
        (sanitize_title(raw), None)
    }
}

impl ProcessSessionLookup for SessionMonitor {
    fn session_name_for_pid(&self, pid: i32) -> Option<String> {
        let sessions = self.snapshot();
        sessions
            .into_iter()
            .filter(|s| s.pid == Some(pid))
            .max_by_key(|s| s.since)
            .map(|s| s.name)
    }
}

pub struct WorkFeed;

impl WorkFeed {
    pub fn build(
        sessions: &SessionMonitor,
        github: Option<&crate::github::GhSnapshot>,
        workbuddy: Option<&WorkBuddyConfig>,
        hook_installed: bool,
    ) -> Value {
        let wb = workbuddy.map(|w| {
            json!({
                "installed": hook_installed,
                "approvals": w.phone_approvals,
                "sessions": w.sessions,
            })
        });
        json!({
            "sessions": sessions.snapshot(),
            "github": github,
            "workbuddy": wb,
        })
    }
}

// ---- Helpers

pub fn basename(path: &str) -> String {
    let t = path.trim_end_matches(['\\', '/']);
    if t.is_empty() {
        return String::new();
    }
    let last_sep = t.rfind(['/', '\\']);
    match last_sep {
        Some(idx) => t[idx + 1..].to_string(),
        None => t.to_string(),
    }
}

pub fn clean_title(title: Option<&str>) -> Option<String> {
    let t = title?.trim();
    if t.is_empty() {
        return None;
    }
    if t.chars().count() > MAX_TITLE_CHARS {
        Some(t.chars().take(MAX_TITLE_CHARS).collect())
    } else {
        Some(t.to_string())
    }
}

fn sanitize_label(raw: &str, max_chars: usize) -> Option<String> {
    if raw.trim().is_empty() {
        return None;
    }
    if raw.chars().any(|c| c.is_control() || c == '\u{200B}' || c == '\u{FEFF}') {
        return None;
    }
    let t = raw.trim();
    if t.chars().count() > max_chars {
        Some(t.chars().take(max_chars).collect())
    } else {
        Some(t.to_string())
    }
}

fn sanitize_title(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|&c| !c.is_control() && c != '\u{200B}' && c != '\u{FEFF}')
        .take(MAX_TITLE_CHARS + 32)
        .collect();
    clean_title(Some(&cleaned))
}

fn iso_ms(s: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.timestamp_millis())
}

fn warp_ts_ms(s: &str) -> Option<i64> {
    let trimmed = s.trim();
    if let Some(ms) = iso_ms(trimmed) {
        return Some(ms);
    }
    NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S%.f")
        .or_else(|_| NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S"))
        .ok()
        .map(|dt| dt.and_utc().timestamp_millis())
}

fn system_time_ms(t: SystemTime) -> i64 {
    t.duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn file_modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

fn collect_files_matching(dir: &Path, out: &mut Vec<PathBuf>, pred: &dyn Fn(&Path) -> bool) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for ent in entries.flatten() {
        let p = ent.path();
        if p.is_dir() {
            collect_files_matching(&p, out, pred);
        } else if p.is_file() && pred(&p) {
            out.push(p);
        }
    }
}

fn utf8_floor(s: &str, max: usize) -> &str {
    let mut end = max.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn percent_decode_simple(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(val) =
                u8::from_str_radix(&String::from_utf8_lossy(&bytes[i + 1..i + 3]), 16)
            {
                out.push(val);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_store(dir: &Path, cfg_json: &str) -> ConfigStore {
        let cfg = dir.join("config.json");
        std::fs::write(&cfg, cfg_json).unwrap();
        ConfigStore::new(cfg)
    }

    #[test]
    fn claude_sessions_and_title_privacy_gate() {
        let dir = std::env::temp_dir().join(format!("pb_sess_cl_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join(".claude/sessions")).unwrap();
        std::fs::create_dir_all(dir.join(".claude/projects/-tmp-myproj")).unwrap();
        std::fs::write(
            dir.join(".claude/sessions/123.json"),
            r#"{"pid":123,"sessionId":"sess-uuid-1","cwd":"/tmp/myproj","status":"busy","nameSource":"derived","name":"derived-slug","startedAt":1000,"statusUpdatedAt":2000}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join(".claude/projects/-tmp-myproj/sess-uuid-1.jsonl"),
            "{\"type\":\"ai-title\",\"aiTitle\":\"Fix Bug\"}\n",
        )
        .unwrap();

        let store = test_store(&dir, r#"{"claude":{"shareSessionTitles":false}}"#);
        let mon = SessionMonitor::new(store.clone());
        let rows = mon.read_claude(Some(&dir), None, true, Some(&|pid| pid == 123));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title.as_deref(), Some("Fix Bug"));
        mon.set_sessions_for_test(rows);
        assert_eq!(mon.snapshot()[0].title, None);

        store.save(r#"{"claude":{"shareSessionTitles":true}}"#, None).unwrap();
        assert_eq!(mon.snapshot()[0].title.as_deref(), Some("Fix Bug"));

        assert!(SessionMonitor::is_codexbar_probe("/Users/a/Library/Application Support/CodexBar/ClaudeProbe"));
        assert!(SessionMonitor::is_claude_mem_observer("/Users/a/.claude-mem/observer-sessions/1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn codex_and_grok_and_workbuddy_parsers() {
        let dir = std::env::temp_dir().join(format!("pb_sess_cgw_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("codex")).unwrap();
        let rollout = dir.join("codex/rollout-2026-01-01-abcd1234.jsonl");
        std::fs::write(
            &rollout,
            concat!(
                r#"{"type":"session_meta","payload":{"cwd":"/tmp/my-app"}}"#,
                "\n",
                r#"{"type":"turn_context","payload":{"model":"gpt-5.4","effort":"high"}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-01-01T00:00:05Z","payload":{"type":"task_started"}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-01-01T00:00:06Z","payload":{"type":"token_count","info":{"model_context_window":272000,"total_token_usage":{"input_tokens":100,"cached_input_tokens":40,"output_tokens":50,"reasoning_output_tokens":10,"total_tokens":190},"last_token_usage":{"input_tokens":80}}}}"#,
                "\n",
                r#"{"type":"response_item","payload":{"type":"function_call","name":"exec_command"}}"#,
                "\n"
            ),
        )
        .unwrap();

        let store = test_store(&dir, "{}");
        let mon = SessionMonitor::new(store);
        let codex = mon.read_codex(Some(&dir.join("codex")));
        assert_eq!(codex.len(), 1);
        assert_eq!(codex[0].project, "my-app");
        assert_eq!(codex[0].status, "busy");
        assert_eq!(codex[0].model.as_deref(), Some("gpt-5.4"));
        assert_eq!(codex[0].total_tokens, Some(190));
        assert_eq!(codex[0].last_tool.as_deref(), Some("exec_command"));

        // Grok
        let gdir = dir.join("grok/sessions/proj1/deadbeef0011");
        std::fs::create_dir_all(&gdir).unwrap();
        std::fs::write(
            dir.join("grok/active_sessions.json"),
            r#"[{"session_id":"deadbeef0011","pid":4242,"pid_start":100}]"#,
        )
        .unwrap();
        std::fs::write(
            gdir.join("summary.json"),
            r#"{"info":{"cwd":"/tmp/grokproj"},"current_model_id":"grok-4","reasoning_effort":"medium"}"#,
        )
        .unwrap();
        std::fs::write(
            gdir.join("usage.json"),
            r#"{"session":{"totalTokens":500,"inputTokens":300,"outputTokens":200,"cachedReadTokens":50,"reasoningTokens":20},"turns":[{"inputTokens":120}]}"#,
        )
        .unwrap();
        std::fs::write(
            gdir.join("events.jsonl"),
            "{\"type\":\"turn_started\",\"ts\":\"2026-01-01T00:00:00Z\"}\n{\"type\":\"phase_changed\",\"phase\":\"permission_prompt\"}\n",
        )
        .unwrap();
        let grok = mon.read_grok(Some(&dir.join("grok")), Some(&|p, _| p == 4242));
        assert_eq!(grok.len(), 1);
        assert_eq!(grok[0].status, "waiting");
        assert_eq!(grok[0].waiting_for.as_deref(), Some("permission"));
        assert_eq!(grok[0].total_tokens, Some(500));

        // WorkBuddy
        let wb_dir = dir.join("wb/.workbuddy/sessions");
        std::fs::create_dir_all(&wb_dir).unwrap();
        let now = 2_000_000_000_000i64;
        std::fs::write(
            wb_dir.join("s1.json"),
            format!(
                r#"{{"pid":777,"sessionId":"wb1","cwd":"/tmp/ws1","startedAt":1000,"lastHeartbeat":{}}}"#,
                now - 10_000
            ),
        )
        .unwrap();
        let wb = SessionMonitor::read_workbuddy(
            Some(&dir.join("wb")),
            Some(&|p| p == 777),
            Some(now),
        );
        assert_eq!(wb.len(), 1);
        assert_eq!(wb[0].status, "busy");
        assert_eq!(wb[0].recent, Some(true));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pi_cursor_opencode_and_antigravity_pbtxt_parsers() {
        let dir = std::env::temp_dir().join(format!("pb_sess_more_{}", uuid::Uuid::new_v4()));
        // Pi
        let pi_sess = dir.join("pi/sessions/proj");
        std::fs::create_dir_all(&pi_sess).unwrap();
        std::fs::write(
            dir.join("pi/models-store.json"),
            r#"{"anthropic":{"models":[{"id":"claude-opus-4-6","contextWindow":1000000}]}}"#,
        )
        .unwrap();
        std::fs::write(
            pi_sess.join("2026-01-01_12345678.jsonl"),
            concat!(
                r#"{"type":"session","id":"12345678","cwd":"/tmp/pi-app"}"#,
                "\n",
                r#"{"type":"session_info","name":"Build Agent"}"#,
                "\n",
                r#"{"type":"message","timestamp":"2099-01-01T00:00:00Z","message":{"role":"assistant","provider":"anthropic","model":"claude-opus-4-6","stopReason":"stop","usage":{"input":100,"output":50,"cacheRead":20,"cacheWrite":10,"reasoning":5},"content":[{"type":"toolCall","name":"bash"}]}}"#,
                "\n"
            ),
        )
        .unwrap();
        let store = test_store(&dir, "{}");
        let mon = SessionMonitor::new(store);
        let pi = mon.read_pi(Some(&dir.join("pi/sessions")), true, "pi");
        assert_eq!(pi.len(), 1);
        assert_eq!(pi[0].title.as_deref(), Some("Build Agent"));
        assert_eq!(pi[0].context_window, Some(1_000_000));
        assert_eq!(pi[0].outcome.as_deref(), Some("completed"));

        // Cursor last role & remote path
        let cur = dir.join("cursor/projects/tmp-foo/agent-transcripts/abcd1234");
        std::fs::create_dir_all(&cur).unwrap();
        std::fs::write(
            cur.join("chat.jsonl"),
            "{\"role\":\"user\"}\n{\"role\":\"assistant\"}\n",
        )
        .unwrap();
        assert_eq!(
            SessionMonitor::read_cursor_last_role(&cur.join("chat.jsonl")).as_deref(),
            Some("assistant")
        );
        assert_eq!(
            SessionMonitor::remote_path("vscode-remote://wsl%2BUbuntu/home/user/proj").as_deref(),
            Some("/home/user/proj")
        );

        // Antigravity pbtxt parser ignores archived:true inside quoted title
        let (archived, title) = SessionMonitor::parse_pbtxt_annotation(
            r#"title: "Fix \"archived: true\" bug" archived: false"#,
            true,
        );
        assert!(!archived);
        assert_eq!(title.as_deref(), Some("Fix \"archived: true\" bug"));

        // OpenCode parser
        let oc_doc = json!({
            "data": [{
                "id": "ses_abcdef123456",
                "title": "Refactor UI",
                "location": { "directory": "/tmp/web" },
                "time": { "created": 1000, "updated": 5000, "busy": 4000, "idle": 2000 },
                "tokens": { "input": 10, "output": 20, "cache": { "read": 5, "write": 2 }, "reasoning": 1 },
                "model": { "id": "gpt-5" }
            }]
        });
        let oc_off = OpenCodeSessions::parse_sessions_json(&oc_doc, 0, false);
        assert_eq!(oc_off[0].name, "123456");
        assert_eq!(oc_off[0].title, None);
        assert_eq!(oc_off[0].status, "busy");
        let oc_on = OpenCodeSessions::parse_sessions_json(&oc_doc, 0, true);
        assert_eq!(oc_on[0].name, "Refactor UI");
        assert_eq!(oc_on[0].title.as_deref(), Some("Refactor UI"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn warp_sqlite_and_oz_runs_parser_and_privacy_gate() {
        let sql_json = r#"[
            {
                "conversation_id": "conv-123456",
                "last_modified_at": "2026-12-02 08:20:00",
                "summary": "Build HyperDeck Warp monitor",
                "run_id": "run-abc",
                "input_tokens": 500,
                "output_tokens": 80,
                "cached_input_tokens": 200,
                "working_directory": "/Volumes/Drive/Codes/hyperdeck",
                "output_status": "\"Completed\"",
                "model_id": "gemini-4-hydrogen-xhigh",
                "coding_model_id": "",
                "start_ts": "2026-12-02 08:10:00.123456"
            }
        ]"#;
        let oz_json = r#"{
            "runs": [
                {
                    "run_id": "run-abc",
                    "conversation_id": "conv-123456",
                    "state": "IN_PROGRESS",
                    "source": "LOCAL",
                    "execution_location": "LOCAL",
                    "title": "Oz Title",
                    "created_at": "2026-12-02T08:10:00Z",
                    "updated_at": "2026-12-02T08:21:00Z",
                    "request_usage": {
                        "total_tokens": 1200,
                        "model_token_usage": [
                            { "model_id": "gemini-4-hydrogen-xhigh", "total_tokens": 1200, "tokens_by_category": { "primary_agent": 1200 } }
                        ],
                        "usage_by_category": {
                            "primary_agent": {
                                "byok_inference_usage": {
                                    "gemini-4": { "token_count": { "input": 800, "input_cache_read": 300, "output": 100 } }
                                }
                            }
                        }
                    }
                },
                {
                    "run_id": "run-cloud-1",
                    "state": "BLOCKED",
                    "source": "SLACK",
                    "execution_location": "REMOTE",
                    "title": "Fix CI on Slack",
                    "created_at": "2026-12-02T08:15:00Z",
                    "updated_at": "2026-12-02T08:22:00Z"
                }
            ]
        }"#;
        let oz_runs = SessionMonitor::parse_oz_runs_json(oz_json);
        assert_eq!(oz_runs.len(), 2);

        // SQLite-only fallback (no oz CLI needed) still reads token usage cleanly
        let sqlite_only = SessionMonitor::merge_warp_sessions(sql_json, &[], false, false, 0);
        assert_eq!(sqlite_only.len(), 1);
        assert_eq!(sqlite_only[0].total_tokens, Some(780));
        assert_eq!(sqlite_only[0].input_tokens, Some(500));
        assert_eq!(sqlite_only[0].output_tokens, Some(80));
        assert_eq!(sqlite_only[0].cached_input_tokens, Some(200));

        // Local + title off + cloud off
        let local_only = SessionMonitor::merge_warp_sessions(sql_json, &oz_runs, false, false, 0);
        assert_eq!(local_only.len(), 1);
        assert_eq!(local_only[0].tool, "warp");
        assert_eq!(local_only[0].project, "hyperdeck");
        assert_eq!(local_only[0].status, "busy");
        assert_eq!(local_only[0].title, None);
        assert_eq!(local_only[0].total_tokens, Some(1200));
        assert_eq!(local_only[0].input_tokens, Some(800));
        assert_eq!(local_only[0].cached_input_tokens, Some(300));
        assert_eq!(local_only[0].output_tokens, Some(100));

        // Title on + cloud on
        let with_cloud = SessionMonitor::merge_warp_sessions(sql_json, &oz_runs, true, true, 0);
        assert_eq!(with_cloud.len(), 2);
        assert_eq!(with_cloud[0].status, "waiting");
        assert_eq!(with_cloud[0].waiting_for.as_deref(), Some("input"));
        assert_eq!(with_cloud[0].title.as_deref(), Some("Fix CI on Slack"));
        assert_eq!(with_cloud[1].title.as_deref(), Some("Oz Title"));

        // Dynamic shown() gate
        let dir = std::env::temp_dir().join(format!("pb_warp_gate_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = test_store(&dir, r#"{"warp":{"sessions":true,"shareSessionTitles":false}}"#);
        let mon = SessionMonitor::new(store.clone());
        mon.set_sessions_for_test(with_cloud);
        let masked = mon.snapshot();
        assert_eq!(masked.len(), 2);
        assert!(masked.iter().all(|s| s.title.is_none()));
        store.save(r#"{"warp":{"sessions":false}}"#, None).unwrap();
        assert!(mon.snapshot().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detects_macos_app_bundle_oz_wrappers() {
        assert!(SessionMonitor::path_in_macos_app_bundle(Path::new(
            "/Applications/Warp.app/Contents/Resources/bin/oz"
        )));
        assert!(SessionMonitor::path_in_macos_app_bundle(Path::new(
            "/Applications/Warp.app/Contents/MacOS/stable"
        )));
        assert!(!SessionMonitor::path_in_macos_app_bundle(Path::new(
            "/opt/homebrew/bin/oz"
        )));

        let dir = std::env::temp_dir().join(format!("pb_oz_wrap_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let wrapper = dir.join("oz");
        std::fs::write(
            &wrapper,
            "#!/bin/bash\nexec -a \"$0\" \"/Applications/Warp.app/Contents/Resources/bin/../../MacOS/stable\" \"$@\"\n",
        )
        .unwrap();
        assert!(SessionMonitor::is_macos_gui_app_wrapper(&wrapper));

        let standalone = dir.join("oz-standalone");
        std::fs::write(&standalone, "#!/bin/sh\necho '{\"runs\":[]}'\n").unwrap();
        assert!(!SessionMonitor::is_macos_gui_app_wrapper(&standalone));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_warp_json_and_plain_summary_titles() {
        let sql_json = r#"[
            {
                "conversation_id": "conv-json-title",
                "last_modified_at": "2026-12-03 04:00:00",
                "summary": "{\"initial_query\":\"first analyze repo\",\"title\":\"Analyze Phonebox Repo and ADB Devices\",\"initial_working_directory\":\"/Volumes/Drive/Codes/phonebox-agent\",\"is_restorable\":true}",
                "run_id": null,
                "working_directory": null,
                "output_status": "\"Completed\"",
                "model_id": "gemini-4-hydrogen-xhigh",
                "coding_model_id": "",
                "start_ts": "2026-12-03 03:55:00"
            },
            {
                "conversation_id": "conv-json-fallback",
                "last_modified_at": "2026-12-03 03:50:00",
                "summary": "{\"initial_query\":\"create curl for this api\",\"title\":\"\",\"initial_working_directory\":\"/tmp/api\"}",
                "run_id": null,
                "working_directory": null,
                "output_status": "\"Completed\"",
                "model_id": "gemini-4-hydrogen-xhigh",
                "coding_model_id": "",
                "start_ts": "2026-12-03 03:49:00"
            },
            {
                "conversation_id": "conv-plain",
                "last_modified_at": "2026-12-03 03:40:00",
                "summary": "Plain Legacy Title",
                "run_id": null,
                "working_directory": "/tmp/legacy",
                "output_status": "\"Completed\"",
                "model_id": "gemini-4-hydrogen-xhigh",
                "coding_model_id": "",
                "start_ts": "2026-12-03 03:39:00"
            }
        ]"#;
        let out = SessionMonitor::merge_warp_sessions(sql_json, &[], true, false, 0);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].title.as_deref(), Some("Analyze Phonebox Repo and ADB Devices"));
        assert_eq!(out[0].name, "Analyze Phonebox Repo and ADB Devices");
        assert_eq!(out[0].project, "phonebox-agent");
        assert_eq!(out[1].title.as_deref(), Some("create curl for this api"));
        assert_eq!(out[1].project, "api");
        assert_eq!(out[2].title.as_deref(), Some("Plain Legacy Title"));

        let masked = SessionMonitor::merge_warp_sessions(sql_json, &[], false, false, 0);
        assert_eq!(masked[0].title, None);
    }
}

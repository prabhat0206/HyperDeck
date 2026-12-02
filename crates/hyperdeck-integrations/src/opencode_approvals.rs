use base64::Engine;
use hyperdeck_core::config::ConfigStore;
use hyperdeck_core::paths::now_unix_ms;
use hyperdeck_core::traits::IdleSecondsProvider;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::Notify;
use tokio::task::{JoinHandle, JoinSet};
use url::Url;

use crate::approvals::{Approval, ApprovalOption, ApprovalStore, CancelToken};
use crate::tool_process::home_dir;

const MAX_OFFERED: usize = 8;
const POLL_MS: u64 = 1000;
const DIRECTORY_REFRESH_MS: i64 = 30_000;
const PATH_SCAN_MS: i64 = 15_000;
const MAX_DIRECTORIES: usize = 12;
const HTTP_TIMEOUT_SECS: u64 = 4;

#[derive(Debug, Clone)]
pub struct OpenCodeServiceInfo {
    pub url: String,
    pub password: String,
    pub version: String,
}

#[derive(Debug, Clone)]
pub struct OpenCodePermission {
    pub id: String,
    pub session_id: String,
    pub action: String,
    pub resources: Vec<String>,
    pub message: Option<String>,
    pub directory: Option<String>,
    pub save: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct OpenCodeFormField {
    pub key: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub custom: bool,
    pub options: Vec<(String, String, Option<String>)>,
}

#[derive(Debug, Clone)]
pub struct OpenCodeForm {
    pub id: String,
    pub session_id: String,
    pub title: Option<String>,
    pub fields: Vec<OpenCodeFormField>,
    pub directory: Option<String>,
}

struct ServiceState {
    info: OpenCodeServiceInfo,
    path: String,
    reauth: bool,
    directories: Vec<Option<String>>,
    next_directory_refresh: i64,
}

struct OfferEntry {
    handle: JoinHandle<()>,
    cancel: CancelToken,
    expires_at: i64,
}

#[derive(Default)]
struct OpenCodeInner {
    offered: HashMap<String, OfferEntry>,
    form_offers: HashMap<String, OfferEntry>,
    expired: HashSet<String>,
    services: HashMap<String, ServiceState>,
    stamps: HashMap<String, (u64, Option<SystemTime>)>,
    paths: Vec<String>,
    next_path_scan: i64,
}

pub struct OpenCodeApprovals {
    approvals: Arc<ApprovalStore>,
    config: Option<ConfigStore>,
    idle: Arc<dyn IdleSecondsProvider>,
    http: reqwest::Client,
    clock_override_ms: Option<Arc<AtomicI64>>,
    service_paths_override: Option<Vec<String>>,
    inner: Mutex<OpenCodeInner>,
    dismissed: Arc<Mutex<HashSet<String>>>,
    shutdown: Arc<Notify>,
}

impl OpenCodeApprovals {
    pub fn new(
        approvals: Arc<ApprovalStore>,
        config: Option<ConfigStore>,
        idle: Arc<dyn IdleSecondsProvider>,
    ) -> Arc<Self> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(HTTP_TIMEOUT_SECS))
            .user_agent(format!("HyperDeck/{}", hyperdeck_core::paths::VERSION))
            .build()
            .expect("opencode approvals http client");
        Arc::new(Self {
            approvals,
            config,
            idle,
            http,
            clock_override_ms: None,
            service_paths_override: None,
            inner: Mutex::new(OpenCodeInner::default()),
            dismissed: Arc::new(Mutex::new(HashSet::new())),
            shutdown: Arc::new(Notify::new()),
        })
    }

    pub fn with_overrides(
        approvals: Arc<ApprovalStore>,
        config: Option<ConfigStore>,
        idle: Arc<dyn IdleSecondsProvider>,
        clock_ms: Option<Arc<AtomicI64>>,
        service_paths: Option<Vec<String>>,
    ) -> Arc<Self> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(HTTP_TIMEOUT_SECS))
            .user_agent(format!("HyperDeck/{}", hyperdeck_core::paths::VERSION))
            .build()
            .expect("opencode approvals http client");
        Arc::new(Self {
            approvals,
            config,
            idle,
            http,
            clock_override_ms: clock_ms,
            service_paths_override: service_paths,
            inner: Mutex::new(OpenCodeInner::default()),
            dismissed: Arc::new(Mutex::new(HashSet::new())),
            shutdown: Arc::new(Notify::new()),
        })
    }

    pub fn stop(&self) {
        self.shutdown.notify_waiters();
    }

    fn now_ms(&self) -> i64 {
        match &self.clock_override_ms {
            Some(c) => c.load(Ordering::Acquire),
            None => now_unix_ms(),
        }
    }

    fn settings(&self) -> (bool, bool, i32, bool, i32) {
        match &self.config {
            Some(cfg) => {
                let c = cfg.get().open_code;
                (
                    c.phone_approvals,
                    c.only_when_away,
                    c.timeout_sec,
                    c.watch_wsl,
                    c.always_countdown_sec,
                )
            }
            None => (false, false, 90, false, 10),
        }
    }

    pub fn spawn(self: Arc<Self>) -> JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                self.poll_once().await;
                tokio::select! {
                    _ = self.shutdown.notified() => break,
                    _ = tokio::time::sleep(Duration::from_millis(POLL_MS)) => {}
                }
            }
            self.withdraw_all();
        })
    }

    pub async fn poll_once(&self) {
        let (enabled, only_when_away, timeout_sec, _watch_wsl, countdown_sec) = self.settings();
        if !enabled {
            self.withdraw_all();
            return;
        }
        self.free_ended_offers();
        if !self.approvals.is_phone_connected() {
            return;
        }
        let mut services = self.current_services();
        if services.is_empty() {
            self.withdraw_all();
            return;
        }

        let mut live: HashSet<String> = HashSet::new();
        let mut live_forms: HashSet<String> = HashSet::new();
        let mut queues: HashMap<String, (OpenCodeServiceInfo, OpenCodePermission)> = HashMap::new();
        let mut form_queues: HashMap<String, (OpenCodeServiceInfo, OpenCodeForm)> = HashMap::new();
        let mut unread_requests: Vec<String> = Vec::new();
        let mut unread_forms: Vec<String> = Vec::new();

        for svc in &mut services {
            let key = format!("{}|", svc.path);
            let dirs = self.directories(svc).await;
            let mut set = JoinSet::new();
            for d in dirs {
                let info = svc.info.clone();
                let spath = svc.path.clone();
                let http = self.http.clone();
                set.spawn(async move {
                    let (reqs, reauth1) = Self::requests_async(&http, &info, d.as_deref()).await;
                    let (forms, reauth2) = Self::forms_async(&http, &info, d.as_deref()).await;
                    (spath, reqs, forms, reauth1 || reauth2)
                });
            }
            let mut any_reauth = false;
            let mut any_req_none = false;
            let mut any_form_none = false;
            while let Some(Ok((_sp, reqs, forms, reauth))) = set.join_next().await {
                if reauth {
                    any_reauth = true;
                }
                match reqs {
                    None => any_req_none = true,
                    Some(rs) => {
                        for r in rs {
                            let id = format!("{}{}", key, r.id);
                            live.insert(id.clone());
                            let replace = queues
                                .get(&id)
                                .is_none_or(|(_, k)| k.directory.is_none() && r.directory.is_some());
                            if replace {
                                queues.insert(id, (svc.info.clone(), r));
                            }
                        }
                    }
                }
                match forms {
                    None => any_form_none = true,
                    Some(fs) => {
                        for f in fs {
                            let id = format!("{}{}", key, f.id);
                            live_forms.insert(id.clone());
                            let replace = form_queues
                                .get(&id)
                                .is_none_or(|(_, k)| k.directory.is_none() && f.directory.is_some());
                            if replace {
                                form_queues.insert(id, (svc.info.clone(), f));
                            }
                        }
                    }
                }
            }
            if any_reauth {
                let mut inner = self.inner.lock().unwrap();
                inner.stamps.remove(&svc.path);
                if let Some(st) = inner.services.get_mut(&svc.path) {
                    st.reauth = true;
                }
            }
            {
                let mut inner = self.inner.lock().unwrap();
                if let Some(st) = inner.services.get_mut(&svc.path) {
                    st.directories = svc.directories.clone();
                    st.next_directory_refresh = svc.next_directory_refresh;
                }
            }
            if any_req_none {
                unread_requests.push(key.clone());
            }
            if any_form_none {
                unread_forms.push(key);
            }
        }

        let req_unread = |id: &str| unread_requests.iter().any(|p| id.starts_with(p));
        let form_unread = |id: &str| unread_forms.iter().any(|p| id.starts_with(p));

        {
            let mut inner = self.inner.lock().unwrap();
            let drop_offers: Vec<String> = inner
                .offered
                .keys()
                .filter(|id| !live.contains(*id) && !req_unread(id))
                .cloned()
                .collect();
            for id in drop_offers {
                if let Some(o) = inner.offered.remove(&id) {
                    o.cancel.cancel();
                }
            }
            let drop_forms: Vec<String> = inner
                .form_offers
                .keys()
                .filter(|id| !live_forms.contains(*id) && !form_unread(id))
                .cloned()
                .collect();
            for id in drop_forms {
                if let Some(o) = inner.form_offers.remove(&id) {
                    o.cancel.cancel();
                }
            }
            inner.expired.retain(|id| {
                live.contains(id)
                    || live_forms.contains(id)
                    || req_unread(id)
                    || form_unread(id)
            });
        }
        {
            let mut dis = self.dismissed.lock().unwrap();
            dis.retain(|k| live_forms.contains(k) || form_unread(k));
        }

        if only_when_away && self.idle.idle_seconds() < 60.0 {
            return;
        }

        let now = self.now_ms();
        let expires_at = now + (timeout_sec.clamp(10, 3600) as i64) * 1000;

        for (id, (svc, req)) in queues {
            {
                let inner = self.inner.lock().unwrap();
                if inner.offered.len() >= MAX_OFFERED {
                    break;
                }
                if inner.offered.contains_key(&id) || inner.expired.contains(&id) {
                    continue;
                }
            }
            if let Some(entry) = self.spawn_offer(req, svc, now, expires_at, countdown_sec) {
                self.inner.lock().unwrap().offered.insert(id, entry);
            }
        }

        for (id, (svc, form)) in form_queues {
            {
                let inner = self.inner.lock().unwrap();
                if inner.form_offers.len() >= MAX_OFFERED {
                    break;
                }
                let dismissed = self.dismissed.lock().unwrap().contains(&id);
                if inner.form_offers.contains_key(&id)
                    || dismissed
                    || inner.expired.contains(&id)
                {
                    continue;
                }
            }
            if let Some(entry) = self.spawn_form_offer(id.clone(), form, svc, now, expires_at) {
                self.inner.lock().unwrap().form_offers.insert(id, entry);
            }
        }
    }

    fn free_ended_offers(&self) {
        let now = self.now_ms();
        let mut inner = self.inner.lock().unwrap();

        let expired_perm: Vec<String> = inner
            .offered
            .iter()
            .filter(|(_, e)| e.expires_at <= now)
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired_perm {
            if let Some(e) = inner.offered.remove(&id) {
                e.cancel.cancel();
            }
            inner.expired.insert(id);
        }
        inner
            .offered
            .retain(|_, e| !e.handle.is_finished());

        let expired_form: Vec<String> = inner
            .form_offers
            .iter()
            .filter(|(_, e)| e.expires_at <= now)
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired_form {
            if let Some(e) = inner.form_offers.remove(&id) {
                e.cancel.cancel();
            }
            inner.expired.insert(id);
        }
        inner
            .form_offers
            .retain(|_, e| !e.handle.is_finished());
    }

    fn spawn_offer(
        &self,
        req: OpenCodePermission,
        svc: OpenCodeServiceInfo,
        now: i64,
        expires_at: i64,
        countdown_sec: i32,
    ) -> Option<OfferEntry> {
        let saves = !req.save.is_empty();
        let mut approval = Approval::permission(
            req.id.clone(),
            "OpenCode".to_string(),
            req.session_id.clone(),
            Self::project_of(req.directory.as_deref()),
            req.directory.clone().unwrap_or_default(),
            Self::tool_title(&req.action),
            Self::detail(&req),
            None,
            now,
            expires_at,
            Self::is_high_risk(&req.action),
        );
        approval.always = saves;
        approval.always_not_before = if saves {
            now + (countdown_sec.clamp(0, 60) as i64) * 1000
        } else {
            0
        };
        approval.always_pattern = saves.then(|| req.save.join(", "));

        let guard = self.approvals.begin_ask(approval)?;
        let cancel = CancelToken::new();
        let c2 = cancel.clone();
        let http = self.http.clone();
        let handle = tokio::spawn(async move {
            let decision = guard.wait(c2).await;
            if let Some(dec) = decision {
                if matches!(dec.as_str(), "allow" | "always" | "deny") {
                    Self::reply_async(&http, &req, &svc, &dec).await;
                }
            }
        });
        Some(OfferEntry {
            handle,
            cancel,
            expires_at,
        })
    }

    fn spawn_form_offer(
        &self,
        key: String,
        form: OpenCodeForm,
        svc: OpenCodeServiceInfo,
        now: i64,
        expires_at: i64,
    ) -> Option<OfferEntry> {
        let single = (form.fields.len() == 1).then(|| form.fields[0].clone());
        let tool = single
            .as_ref()
            .and_then(|f| f.title.as_deref().filter(|t| !t.is_empty()))
            .unwrap_or("OpenCode has a question")
            .to_string();
        let mut approval = Approval::permission(
            form.id.clone(),
            "OpenCode".to_string(),
            form.session_id.clone(),
            Self::project_of(form.directory.as_deref()),
            form.directory.clone().unwrap_or_default(),
            tool,
            Self::form_detail(&form),
            None,
            now,
            expires_at,
            false,
        );
        approval.kind = "question".to_string();
        approval.options = single
            .as_ref()
            .filter(|f| !f.options.is_empty())
            .map(|f| {
                f.options
                    .iter()
                    .map(|(v, l, d)| ApprovalOption {
                        value: v.clone(),
                        label: l.clone(),
                        description: d.clone(),
                    })
                    .collect()
            });
        approval.custom = single.as_ref().is_some_and(|f| f.custom);

        let guard = self.approvals.begin_ask(approval)?;
        let cancel = CancelToken::new();
        let c2 = cancel.clone();
        let http = self.http.clone();
        let dismissed = self.dismissed.clone();
        let handle = tokio::spawn(async move {
            let answer = guard.wait(c2).await;
            let answerable = single
                .as_ref()
                .is_some_and(|f| !f.options.is_empty() || f.custom);
            if !answerable {
                if answer.as_deref() == Some("skip") {
                    dismissed.lock().unwrap().insert(key);
                    tracing::debug!(
                        "opencode question {}: dismissed on the phone; the PC answers",
                        form.id
                    );
                }
                return;
            }
            if let (Some(val), Some(field)) = (answer, single) {
                Self::reply_form_async(&http, &form, &svc, &field, &val).await;
            }
        });
        Some(OfferEntry {
            handle,
            cancel,
            expires_at,
        })
    }

    pub async fn reply_async(
        http: &reqwest::Client,
        req: &OpenCodePermission,
        svc: &OpenCodeServiceInfo,
        decision: &str,
    ) {
        let reply = match decision {
            "allow" => "once",
            "always" => "always",
            _ => "reject",
        };
        let url = format!(
            "{}/api/session/{}/permission/{}/reply",
            svc.url,
            urlencoding_seg(&req.session_id),
            urlencoding_seg(&req.id)
        );
        match http
            .post(&url)
            .header("Authorization", Self::auth_header(svc))
            .json(&json!({ "decision": reply }))
            .send()
            .await
        {
            Ok(res) if res.status().is_success() => {
                tracing::info!("opencode approval {}: {} from the phone", req.id, decision);
            }
            Ok(res) if res.status() == reqwest::StatusCode::NOT_FOUND => {
                tracing::debug!("opencode approval {}: already answered on the desktop", req.id);
            }
            Ok(res) => {
                tracing::debug!(
                    "opencode approval {}: reply failed with {}",
                    req.id,
                    res.status().as_u16()
                );
            }
            Err(e) => {
                tracing::debug!("opencode approval {}: reply failed: {}", req.id, e);
            }
        }
    }

    pub async fn reply_form_async(
        http: &reqwest::Client,
        form: &OpenCodeForm,
        svc: &OpenCodeServiceInfo,
        field: &OpenCodeFormField,
        answer: &str,
    ) {
        let url = format!(
            "{}/api/session/{}/form/{}/reply",
            svc.url,
            urlencoding_seg(&form.session_id),
            urlencoding_seg(&form.id)
        );
        let mut ans_map = serde_json::Map::new();
        ans_map.insert(field.key.clone(), Value::String(answer.to_string()));
        match http
            .post(&url)
            .header("Authorization", Self::auth_header(svc))
            .json(&json!({ "answer": Value::Object(ans_map) }))
            .send()
            .await
        {
            Ok(res) if res.status().is_success() => {
                tracing::info!("opencode question {}: answered from the phone", form.id);
            }
            Ok(res)
                if res.status() == reqwest::StatusCode::NOT_FOUND
                    || res.status() == reqwest::StatusCode::CONFLICT =>
            {
                tracing::debug!("opencode question {}: already answered on the desktop", form.id);
            }
            Ok(res) => {
                tracing::debug!(
                    "opencode question {}: reply failed with {}",
                    form.id,
                    res.status().as_u16()
                );
            }
            Err(e) => {
                tracing::debug!("opencode question {}: reply failed: {}", form.id, e);
            }
        }
    }

    pub fn form_detail(form: &OpenCodeForm) -> String {
        if form.fields.len() == 1 {
            let f = &form.fields[0];
            if let Some(ref d) = f.description {
                if !d.is_empty() {
                    return d.clone();
                }
            }
            if let Some(ref t) = f.title {
                if !t.is_empty() {
                    return t.clone();
                }
            }
            return "OpenCode is asking something; answer it on the PC if the phone shows no answers."
                .to_string();
        }
        let mut out = String::new();
        for f in &form.fields {
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            if let Some(ref t) = f.title {
                if !t.is_empty() {
                    out.push_str(t);
                    out.push_str(": ");
                }
            }
            if let Some(ref d) = f.description {
                out.push_str(d);
            }
            for (_, label, desc) in &f.options {
                out.push_str("\n  • ");
                out.push_str(label);
                if let Some(d) = desc {
                    if !d.is_empty() {
                        out.push_str(" — ");
                        out.push_str(d);
                    }
                }
            }
            if f.custom {
                out.push_str("\n  (you can also type your own answer)");
            }
        }
        if out.is_empty() {
            return "OpenCode is asking something; answer it on the PC if the phone shows no answers."
                .to_string();
        }
        match out.char_indices().nth(3000) {
            Some((idx, _)) => format!("{}…", &out[..idx]),
            None => out,
        }
    }

    fn withdraw_all(&self) {
        let mut inner = self.inner.lock().unwrap();
        for (_, e) in inner.offered.drain() {
            e.cancel.cancel();
        }
        for (_, e) in inner.form_offers.drain() {
            e.cancel.cancel();
        }
    }

    fn current_services(&self) -> Vec<ServiceState> {
        let now_mono = mono_ms();
        let mut inner = self.inner.lock().unwrap();
        if now_mono >= inner.next_path_scan {
            inner.next_path_scan = now_mono + PATH_SCAN_MS;
            if let Some(ref fixed) = self.service_paths_override {
                inner.paths = fixed.clone();
            } else if let Some(p) = Self::service_path(None, None) {
                inner.paths = vec![p.to_string_lossy().into_owned()];
            } else {
                inner.paths.clear();
            }
        }
        let paths = inner.paths.clone();
        let mut seen: HashSet<String> = HashSet::new();
        for path_str in paths {
            let p = Path::new(&path_str);
            let Ok(meta) = std::fs::metadata(p) else {
                inner.stamps.remove(&path_str);
                continue;
            };
            let stamp = (meta.len(), meta.modified().ok());
            if inner.stamps.get(&path_str) == Some(&stamp) && inner.services.contains_key(&path_str)
            {
                seen.insert(path_str);
                continue;
            }
            let Some(read) = Self::read_service(p) else {
                inner.stamps.remove(&path_str);
                continue;
            };
            inner.stamps.insert(path_str.clone(), stamp);
            seen.insert(path_str.clone());
            match inner.services.get_mut(&path_str) {
                None => {
                    tracing::info!("opencode service at {} (v{})", read.url, read.version);
                    inner.services.insert(
                        path_str.clone(),
                        ServiceState {
                            info: read,
                            path: path_str,
                            reauth: false,
                            directories: vec![None],
                            next_directory_refresh: 0,
                        },
                    );
                }
                Some(st) => {
                    if st.info.password != read.password || st.info.version != read.version {
                        tracing::info!(
                            "opencode service at {} re-read (v{})",
                            read.url,
                            read.version
                        );
                    }
                    st.info = read;
                    st.reauth = false;
                }
            }
        }
        inner.services.retain(|k, _| seen.contains(k));
        inner
            .services
            .values()
            .map(|s| ServiceState {
                info: s.info.clone(),
                path: s.path.clone(),
                reauth: s.reauth,
                directories: s.directories.clone(),
                next_directory_refresh: s.next_directory_refresh,
            })
            .collect()
    }

    pub fn service_path(home_override: Option<&Path>, xdg_override: Option<&str>) -> Option<PathBuf> {
        let home = home_override
            .map(Path::to_path_buf)
            .unwrap_or_else(home_dir);
        let mut candidates = Vec::new();
        let xdg = xdg_override
            .map(str::to_string)
            .or_else(|| std::env::var("XDG_STATE_HOME").ok().filter(|s| !s.is_empty()));
        if let Some(x) = xdg {
            candidates.push(PathBuf::from(x).join("opencode/service.json"));
        }
        candidates.push(home.join(".local/state/opencode/service.json"));
        if cfg!(target_os = "macos") {
            candidates.push(home.join("Library/Application Support/opencode/service.json"));
        }
        candidates.into_iter().find(|p| p.is_file())
    }

    pub fn read_service(path: &Path) -> Option<OpenCodeServiceInfo> {
        let text = std::fs::read_to_string(path).ok()?;
        let doc: Value = serde_json::from_str(&text).ok()?;
        let url = doc.get("url").and_then(|v| v.as_str())?;
        let password = doc.get("password").and_then(|v| v.as_str())?;
        if url.is_empty() || password.is_empty() {
            return None;
        }
        let addr = url.trim_end_matches('/').to_string();
        if !Self::is_loopback_service(&addr) {
            return None;
        }
        let version = doc
            .get("version")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        Some(OpenCodeServiceInfo {
            url: addr,
            password: password.to_string(),
            version,
        })
    }

    pub fn is_loopback_service(url: &str) -> bool {
        let Ok(u) = Url::parse(url) else {
            return false;
        };
        if u.scheme() != "http" || !u.has_authority() {
            return false;
        }
        matches!(
            u.host_str(),
            Some("127.0.0.1" | "localhost" | "::1" | "[::1]")
        )
    }

    async fn directories(&self, svc: &mut ServiceState) -> Vec<Option<String>> {
        let now_mono = mono_ms();
        if now_mono >= svc.next_directory_refresh {
            svc.next_directory_refresh = now_mono + DIRECTORY_REFRESH_MS;
            let url = format!("{}/api/session", svc.info.url);
            if let Ok(res) = self
                .http
                .get(&url)
                .header("Authorization", Self::auth_header(&svc.info))
                .send()
                .await
            {
                if res.status().is_success() {
                    if let Ok(doc) = res.json::<Value>().await {
                        if let Some(arr) = doc.get("data").and_then(|v| v.as_array()) {
                            let mut dirs: Vec<Option<String>> = Vec::new();
                            for e in arr {
                                let dir = e
                                    .get("location")
                                    .and_then(|l| l.get("directory"))
                                    .and_then(|v| v.as_str())
                                    .filter(|s| !s.is_empty());
                                if let Some(d) = dir {
                                    let opt = Some(d.to_string());
                                    if !dirs.contains(&opt) {
                                        dirs.push(opt);
                                    }
                                    if dirs.len() >= MAX_DIRECTORIES {
                                        break;
                                    }
                                }
                            }
                            if !dirs.is_empty() {
                                let mut full = vec![None];
                                full.extend(dirs);
                                svc.directories = full;
                            }
                        }
                    }
                }
            }
        }
        svc.directories.clone()
    }

    async fn requests_async(
        http: &reqwest::Client,
        info: &OpenCodeServiceInfo,
        directory: Option<&str>,
    ) -> (Option<Vec<OpenCodePermission>>, bool) {
        let query = match directory {
            Some(d) => format!("?location%5Bdirectory%5D={}", urlencoding_seg(d)),
            None => String::new(),
        };
        let url = format!("{}/api/permission/request{}", info.url, query);
        let res = match http
            .get(&url)
            .header("Authorization", Self::auth_header(info))
            .send()
            .await
        {
            Ok(r) => r,
            Err(_) => return (None, false),
        };
        let reauth = res.status() == reqwest::StatusCode::UNAUTHORIZED;
        if res.status() == reqwest::StatusCode::NOT_FOUND {
            return (Some(Vec::new()), reauth);
        }
        if !res.status().is_success() {
            return (None, reauth);
        }
        let Ok(doc) = res.json::<Value>().await else {
            return (None, reauth);
        };
        let Some(arr) = doc.get("data").and_then(|v| v.as_array()) else {
            return (None, reauth);
        };
        let mut out = Vec::new();
        for e in arr {
            let Some(obj) = e.as_object() else {
                continue;
            };
            let Some(id) = obj.get("id").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(session_id) = obj.get("sessionID").and_then(|v| v.as_str()) else {
                continue;
            };
            let action = obj
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let resources = obj
                .get("resources")
                .and_then(|v| v.as_array())
                .map(|rs| {
                    rs.iter()
                        .filter_map(|x| x.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let save = obj
                .get("save")
                .and_then(|v| v.as_array())
                .map(|sv| {
                    sv.iter()
                        .filter_map(|x| x.as_str().filter(|s| !s.is_empty()).map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let message = obj
                .get("message")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            out.push(OpenCodePermission {
                id: id.to_string(),
                session_id: session_id.to_string(),
                action,
                resources,
                message,
                directory: directory.map(str::to_string),
                save,
            });
        }
        (Some(out), reauth)
    }

    async fn forms_async(
        http: &reqwest::Client,
        info: &OpenCodeServiceInfo,
        directory: Option<&str>,
    ) -> (Option<Vec<OpenCodeForm>>, bool) {
        let query = match directory {
            Some(d) => format!("?location%5Bdirectory%5D={}", urlencoding_seg(d)),
            None => String::new(),
        };
        let url = format!("{}/api/form{}", info.url, query);
        let res = match http
            .get(&url)
            .header("Authorization", Self::auth_header(info))
            .send()
            .await
        {
            Ok(r) => r,
            Err(_) => return (None, false),
        };
        let reauth = res.status() == reqwest::StatusCode::UNAUTHORIZED;
        if res.status() == reqwest::StatusCode::NOT_FOUND {
            return (Some(Vec::new()), reauth);
        }
        if !res.status().is_success() {
            return (None, reauth);
        }
        let Ok(doc) = res.json::<Value>().await else {
            return (None, reauth);
        };
        let Some(arr) = doc.get("data").and_then(|v| v.as_array()) else {
            return (None, reauth);
        };
        let mut out = Vec::new();
        for e in arr {
            let Some(obj) = e.as_object() else {
                continue;
            };
            let Some(id) = obj.get("id").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(session_id) = obj.get("sessionID").and_then(|v| v.as_str()) else {
                continue;
            };
            let mut fields = Vec::new();
            if let Some(fs) = obj.get("fields").and_then(|v| v.as_array()) {
                for fe in fs {
                    let Some(fo) = fe.as_object() else {
                        continue;
                    };
                    let Some(key) = fo.get("key").and_then(|v| v.as_str()) else {
                        continue;
                    };
                    let options = fo
                        .get("options")
                        .and_then(|v| v.as_array())
                        .map(|os| {
                            os.iter()
                                .filter_map(|o| {
                                    let oo = o.as_object()?;
                                    let val = oo.get("value").and_then(|v| v.as_str())?;
                                    if val.is_empty() {
                                        return None;
                                    }
                                    let label = oo
                                        .get("label")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or(val)
                                        .to_string();
                                    let desc = oo
                                        .get("description")
                                        .and_then(|v| v.as_str())
                                        .map(str::to_string);
                                    Some((val.to_string(), label, desc))
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    fields.push(OpenCodeFormField {
                        key: key.to_string(),
                        title: fo.get("title").and_then(|v| v.as_str()).map(str::to_string),
                        description: fo
                            .get("description")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                        custom: fo.get("custom") == Some(&Value::Bool(true)),
                        options,
                    });
                }
            }
            out.push(OpenCodeForm {
                id: id.to_string(),
                session_id: session_id.to_string(),
                title: obj.get("title").and_then(|v| v.as_str()).map(str::to_string),
                fields,
                directory: directory.map(str::to_string),
            });
        }
        (Some(out), reauth)
    }

    fn auth_header(svc: &OpenCodeServiceInfo) -> String {
        let creds = format!("opencode:{}", svc.password);
        let b64 = base64::engine::general_purpose::STANDARD.encode(creds.as_bytes());
        format!("Basic {}", b64)
    }

    pub fn project_of(dir: Option<&str>) -> String {
        let trimmed = dir.unwrap_or("").trim_end_matches(['\\', '/']);
        let name = Path::new(trimmed)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if name.is_empty() {
            "opencode".to_string()
        } else {
            name.to_string()
        }
    }

    pub fn is_high_risk(action: &str) -> bool {
        !matches!(
            action,
            "read" | "glob" | "grep" | "webfetch" | "websearch" | "skill" | "question"
        )
    }

    pub fn tool_title(action: &str) -> String {
        match action {
            "shell" => "Run a command".to_string(),
            "edit" => "Edit a file".to_string(),
            "read" => "Read a file".to_string(),
            "glob" => "Search for files".to_string(),
            "grep" => "Search file contents".to_string(),
            "webfetch" => "Fetch a web page".to_string(),
            "websearch" => "Search the web".to_string(),
            "subagent" => "Run a subagent".to_string(),
            "skill" => "Use a skill".to_string(),
            "question" => "OpenCode has a question".to_string(),
            "external_directory" => "Open a folder outside the project".to_string(),
            "execute" => "Use Code Mode".to_string(),
            a if a.contains('_') => format!("Use {}", a.replace('_', " › ")),
            a => format!("Use {}", a),
        }
    }

    pub fn detail(req: &OpenCodePermission) -> String {
        let mut s = String::new();
        if let Some(ref m) = req.message {
            if !m.is_empty() {
                s.push_str(m);
                s.push_str("\n\n");
            }
        }
        s.push_str(&req.resources.join("\n"));
        let trimmed = s.trim_end();
        match trimmed.char_indices().nth(3000) {
            Some((idx, _)) => format!("{}…", &trimmed[..idx]),
            None => trimmed.to_string(),
        }
    }
}

fn mono_ms() -> i64 {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    START.elapsed().as_millis() as i64
}

fn urlencoding_seg(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_validation_and_risk_and_titles() {
        assert!(OpenCodeApprovals::is_loopback_service("http://127.0.0.1:4096"));
        assert!(OpenCodeApprovals::is_loopback_service("http://localhost:4096"));
        assert!(!OpenCodeApprovals::is_loopback_service("https://127.0.0.1:4096"));
        assert!(!OpenCodeApprovals::is_loopback_service("http://192.168.1.10:4096"));

        assert!(!OpenCodeApprovals::is_high_risk("read"));
        assert!(OpenCodeApprovals::is_high_risk("shell"));
        assert!(OpenCodeApprovals::is_high_risk("github_create_issue"));
        assert_eq!(
            OpenCodeApprovals::tool_title("github_create_issue"),
            "Use github › create › issue"
        );
    }

    #[test]
    fn read_service_rejects_non_loopback_url() {
        let dir = std::env::temp_dir().join(format!("pb_oc_svc_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let bad = dir.join("bad.json");
        std::fs::write(&bad, r#"{"url":"http://10.0.0.5:4096","password":"secret"}"#).unwrap();
        assert!(OpenCodeApprovals::read_service(&bad).is_none());

        let good = dir.join("good.json");
        std::fs::write(
            &good,
            r#"{"url":"http://127.0.0.1:4096/","password":"secret","version":"2.1.0"}"#,
        )
        .unwrap();
        let info = OpenCodeApprovals::read_service(&good).unwrap();
        assert_eq!(info.url, "http://127.0.0.1:4096");
        assert_eq!(info.version, "2.1.0");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

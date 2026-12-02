use chrono::{DateTime, Local, TimeZone, Utc};
use hyperdeck_core::config::ConfigStore;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::{Mutex as AsyncMutex, Notify};
use url::Url;

const ACTIVITY_WINDOW: usize = 999;
const MAX_BODY_BYTES: usize = 1024 * 1024;
const MAX_LINE_BYTES: usize = 64 * 1024;
const MAX_ACTIVITY_PAGES: usize = 20;
const MAX_INFLIGHT_AGE_SECS: i64 = 3600;
const STREAM_LIFETIME_SECS: u64 = 600;
const HEADER_WAIT_SECS: u64 = 15;
const REST_TIMEOUT_SECS: u64 = 15;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LlamaSwapInflight {
    pub id: String,
    pub model: String,
    pub path: String,
    pub elapsed_ms: i32,
    pub resp_bytes: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LlamaSwapInflightView {
    pub id: String,
    pub model: String,
    pub elapsed_ms: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LlamaSwapSnapshot {
    pub connected: bool,
    pub error: Option<String>,
    pub version: Option<String>,
    pub loaded_models: Vec<String>,
    pub gen_tps: Option<f64>,
    pub today_requests: Option<i32>,
    pub today_input_tokens: Option<i64>,
    pub today_output_tokens: Option<i64>,
    pub last_request_at: Option<String>,
    pub inflight: usize,
    pub inflight_requests: Vec<LlamaSwapInflight>,
}

impl LlamaSwapSnapshot {
    pub fn offline() -> Self {
        Self {
            connected: false,
            error: Some("offline".to_string()),
            version: None,
            loaded_models: Vec::new(),
            gen_tps: None,
            today_requests: None,
            today_input_tokens: None,
            today_output_tokens: None,
            last_request_at: None,
            inflight: 0,
            inflight_requests: Vec::new(),
        }
    }
}

#[derive(Clone)]
struct PublishedSnapshot {
    url: Url,
    snapshot: LlamaSwapSnapshot,
}

#[derive(Default)]
struct InflightState {
    rows: Vec<LlamaSwapInflight>,
    first_seen: HashMap<String, DateTime<Utc>>,
}

pub struct LlamaSwapMonitor {
    config: ConfigStore,
    http: reqwest::Client,
    sse_http: reqwest::Client,
    published: RwLock<Option<PublishedSnapshot>>,
    inflight: Mutex<InflightState>,
    refresh_gate: AsyncMutex<()>,
    generation: AtomicU64,
    stream_wake: Arc<Notify>,
    poll_wake: Arc<Notify>,
    shutdown: Arc<Notify>,
    url_override: RwLock<Option<String>>,
}

impl LlamaSwapMonitor {
    pub fn new(config: ConfigStore) -> Arc<Self> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(REST_TIMEOUT_SECS))
            .user_agent(format!("HyperDeck/{}", hyperdeck_core::paths::VERSION))
            .build()
            .expect("llamaswap http client");
        let sse_http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(format!("HyperDeck/{}", hyperdeck_core::paths::VERSION))
            .build()
            .expect("llamaswap sse client");
        Arc::new(Self {
            config,
            http,
            sse_http,
            published: RwLock::new(None),
            inflight: Mutex::new(InflightState::default()),
            refresh_gate: AsyncMutex::new(()),
            generation: AtomicU64::new(0),
            stream_wake: Arc::new(Notify::new()),
            poll_wake: Arc::new(Notify::new()),
            shutdown: Arc::new(Notify::new()),
            url_override: RwLock::new(None),
        })
    }

    pub fn stop(&self) {
        self.shutdown.notify_waiters();
    }

    pub fn set_url_override_for_test(&self, url: Option<String>) {
        *self.url_override.write().unwrap() = url;
    }

    fn url_str(&self) -> String {
        if let Some(ref ov) = *self.url_override.read().unwrap() {
            return ov.trim().to_string();
        }
        self.config.get().llama_swap.url.trim().to_string()
    }

    fn base_url(&self) -> Option<Url> {
        let u = self.url_str();
        let parsed = Url::parse(&u).ok()?;
        (parsed.scheme() == "http" || parsed.scheme() == "https").then_some(parsed)
    }

    pub fn has_address(&self) -> bool {
        self.base_url().is_some()
    }

    fn url_matches(&self, base: &Url) -> bool {
        self.base_url().as_ref() == Some(base)
    }

    pub fn inflight_view(inflight: &[LlamaSwapInflight]) -> Vec<LlamaSwapInflightView> {
        inflight
            .iter()
            .map(|r| LlamaSwapInflightView {
                id: r.id.clone(),
                model: r.model.clone(),
                elapsed_ms: r.elapsed_ms,
            })
            .collect()
    }

    pub fn inflight_now(&self) -> Vec<LlamaSwapInflight> {
        self.inflight_at(Utc::now())
    }

    pub fn inflight_at(&self, now: DateTime<Utc>) -> Vec<LlamaSwapInflight> {
        let mut guard = self.inflight.lock().unwrap();
        let stale_ids: Vec<String> = guard
            .rows
            .iter()
            .filter(|r| {
                guard
                    .first_seen
                    .get(&r.id)
                    .is_some_and(|t| (now - *t).num_seconds() > MAX_INFLIGHT_AGE_SECS)
            })
            .map(|r| r.id.clone())
            .collect();
        for id in &stale_ids {
            guard.first_seen.remove(id);
        }
        guard.rows.retain(|r| !stale_ids.contains(&r.id));
        guard
            .rows
            .iter()
            .map(|r| {
                let elapsed = guard
                    .first_seen
                    .get(&r.id)
                    .map(|t| (now - *t).num_milliseconds().clamp(0, i32::MAX as i64) as i32)
                    .unwrap_or(r.elapsed_ms);
                let mut copy = r.clone();
                copy.elapsed_ms = elapsed;
                copy
            })
            .collect()
    }

    pub fn read_for_phone(&self) -> (Option<LlamaSwapSnapshot>, Vec<LlamaSwapInflight>) {
        let pub_opt = self.published.read().unwrap().clone();
        let Some(pub_snap) = pub_opt else {
            return (None, Vec::new());
        };
        if !self.has_address() || !self.url_matches(&pub_snap.url) {
            return (None, Vec::new());
        }
        if !pub_snap.snapshot.connected {
            return (Some(pub_snap.snapshot), Vec::new());
        }
        let rows = self.inflight_now();
        if self.url_matches(&pub_snap.url) {
            (Some(pub_snap.snapshot), rows)
        } else {
            (None, Vec::new())
        }
    }

    pub fn clear_inflight(&self) {
        let mut guard = self.inflight.lock().unwrap();
        guard.rows.clear();
        guard.first_seen.clear();
    }

    pub fn apply_inflight_event(&self, payload: &str, from: Option<&Url>) {
        self.apply_inflight_event_at(payload, from, Utc::now());
    }

    pub fn apply_inflight_event_at(
        &self,
        payload: &str,
        from: Option<&Url>,
        now: DateTime<Utc>,
    ) {
        let Ok(Value::Object(doc)) = serde_json::from_str::<Value>(payload) else {
            return;
        };
        let Some(op) = doc.get("operation").and_then(|v| v.as_str()) else {
            return;
        };
        let mut guard = self.inflight.lock().unwrap();
        if let Some(u) = from {
            if !self.url_matches(u) {
                return;
            }
        }

        let add_entry = |guard: &mut InflightState, r: LlamaSwapInflight| {
            if !guard.first_seen.contains_key(&r.id) {
                let started = now - chrono::Duration::milliseconds(r.elapsed_ms as i64);
                guard.first_seen.insert(r.id.clone(), started);
            }
            guard.rows.push(r);
        };

        match op {
            "snapshot" => {
                let Some(arr) = doc.get("requests").and_then(|v| v.as_array()) else {
                    return;
                };
                guard.rows.clear();
                guard.first_seen.clear();
                for item in arr {
                    if let Some(r) = Self::parse_inflight_entry(item) {
                        add_entry(&mut guard, r);
                    }
                }
            }
            "upsert" => {
                if let Some(one) = doc.get("request").and_then(Self::parse_inflight_entry) {
                    guard.rows.retain(|r| r.id != one.id);
                    add_entry(&mut guard, one);
                }
            }
            "remove" => {
                if let Some(gone) = doc.get("id").and_then(Self::id_of) {
                    guard.rows.retain(|r| r.id != gone);
                    guard.first_seen.remove(&gone);
                }
            }
            _ => {}
        }
    }

    fn id_of(v: &Value) -> Option<String> {
        match v {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => n.as_i64().map(|x| x.to_string()),
            _ => None,
        }
    }

    fn parse_inflight_entry(e: &Value) -> Option<LlamaSwapInflight> {
        let obj = e.as_object()?;
        let id = Self::id_of(obj.get("id")?)?;
        let str_field = |k: &str| {
            obj.get(k)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        };
        let int_field = |k: &str| -> Option<i64> {
            match obj.get(k) {
                None => Some(0),
                Some(Value::Number(n)) => n.as_i64(),
                _ => None,
            }
        };
        let elapsed = int_field("elapsed_ms")?;
        let resp_bytes = int_field("resp_bytes")?;
        Some(LlamaSwapInflight {
            id,
            model: str_field("model"),
            path: str_field("req_path"),
            elapsed_ms: elapsed.min(i32::MAX as i64).max(0) as i32,
            resp_bytes,
        })
    }

    pub fn spawn(self: Arc<Self>) -> Vec<tokio::task::JoinHandle<()>> {
        let s1 = self.clone();
        let h1 = tokio::spawn(async move { s1.poll_loop().await });
        let s2 = self.clone();
        let h2 = tokio::spawn(async move { s2.stream_loop().await });
        let s3 = self.clone();
        let h3 = tokio::spawn(async move { s3.address_watch_loop().await });
        vec![h1, h2, h3]
    }

    fn refresh_seconds(&self) -> u64 {
        self.config.get().llama_swap.refresh_seconds.clamp(10, 3600) as u64
    }

    async fn poll_loop(&self) {
        loop {
            self.refresh_once().await;
            let secs = self.refresh_seconds();
            tokio::select! {
                _ = self.shutdown.notified() => break,
                _ = self.poll_wake.notified() => {}
                _ = tokio::time::sleep(Duration::from_secs(secs)) => {}
            }
        }
    }

    async fn address_watch_loop(&self) {
        let mut last = self.base_url();
        let mut last_interval = self.refresh_seconds();
        loop {
            tokio::select! {
                _ = self.shutdown.notified() => break,
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
            let interval = self.refresh_seconds();
            if interval != last_interval {
                last_interval = interval;
                self.poll_wake.notify_waiters();
            }
            let cur = self.base_url();
            if cur != last {
                last = cur;
                self.generation.fetch_add(1, Ordering::AcqRel);
                self.clear_inflight();
                *self.published.write().unwrap() = None;
                self.stream_wake.notify_waiters();
                self.poll_wake.notify_waiters();
            }
        }
    }

    async fn stream_loop(&self) {
        let mut backoff = Duration::from_secs(1);
        loop {
            let gen_before = self.generation.load(Ordering::Acquire);
            let mut ok = false;
            if let Some(base) = self.base_url() {
                match self.stream_once(&base, gen_before).await {
                    Ok(()) => ok = true,
                    Err(e) => {
                        tracing::debug!("llama-swap events stream failed: {}", e);
                        self.clear_inflight();
                    }
                }
            }
            backoff = if ok {
                Duration::from_secs(1)
            } else {
                (backoff * 2).min(Duration::from_secs(30))
            };
            if self.generation.load(Ordering::Acquire) != gen_before {
                backoff = Duration::from_secs(1);
                continue;
            }
            tokio::select! {
                _ = self.shutdown.notified() => break,
                _ = self.stream_wake.notified() => {
                    backoff = Duration::from_secs(1);
                }
                _ = tokio::time::sleep(backoff) => {}
            }
        }
    }

    async fn stream_once(&self, base: &Url, gen_at_start: u64) -> Result<(), String> {
        if !self.url_matches(base) || self.generation.load(Ordering::Acquire) != gen_at_start {
            return Ok(());
        }
        let target = base.join("api/events").map_err(|e| e.to_string())?;
        let res = tokio::time::timeout(
            Duration::from_secs(HEADER_WAIT_SECS),
            self.sse_http
                .get(target)
                .header("Accept", "text/event-stream")
                .send(),
        )
        .await
        .map_err(|_| "stream header timeout".to_string())?
        .map_err(|e| e.to_string())?;

        if !res.status().is_success() {
            return Err(format!("llama-swap /api/events -> {}", res.status().as_u16()));
        }
        let ct = res
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if !ct
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .eq_ignore_ascii_case("text/event-stream")
        {
            return Err(format!("llama-swap /api/events -> {}", ct));
        }

        self.clear_inflight();
        let lifetime = tokio::time::sleep(Duration::from_secs(STREAM_LIFETIME_SECS));
        tokio::pin!(lifetime);

        let mut res = res;
        let mut line_buf: Vec<u8> = Vec::new();
        let mut oversized = false;

        loop {
            if !self.url_matches(base) || self.generation.load(Ordering::Acquire) != gen_at_start {
                break;
            }
            tokio::select! {
                _ = self.shutdown.notified() => break,
                _ = &mut lifetime => break,
                _ = self.stream_wake.notified() => break,
                chunk = res.chunk() => {
                    match chunk {
                        Ok(Some(bytes)) => {
                            for &b in bytes.iter() {
                                if b == b'\n' {
                                    if !oversized {
                                        if line_buf.last() == Some(&b'\r') {
                                            line_buf.pop();
                                        }
                                        let line = String::from_utf8_lossy(&line_buf);
                                        self.handle_sse_line(&line, base);
                                    }
                                    line_buf.clear();
                                    oversized = false;
                                } else if !oversized {
                                    if line_buf.len() >= MAX_LINE_BYTES {
                                        oversized = true;
                                        line_buf.clear();
                                    } else {
                                        line_buf.push(b);
                                    }
                                }
                            }
                        }
                        Ok(None) => break,
                        Err(e) => return Err(e.to_string()),
                    }
                }
            }
        }
        Ok(())
    }

    fn handle_sse_line(&self, line: &str, base: &Url) {
        let Some(rest) = line.strip_prefix("data:") else {
            return;
        };
        let payload = rest.trim_start();
        let Ok(doc) = serde_json::from_str::<Value>(payload) else {
            return;
        };
        if doc.get("type").and_then(|v| v.as_str()) != Some("inflight") {
            return;
        }
        let Some(data) = doc.get("data") else {
            return;
        };
        if let Some(s) = data.as_str() {
            self.apply_inflight_event(s, Some(base));
        } else if data.is_object() {
            if let Ok(raw) = serde_json::to_string(data) {
                self.apply_inflight_event(&raw, Some(base));
            }
        }
    }

    pub async fn refresh_once(&self) {
        let Some(base) = self.base_url() else {
            *self.published.write().unwrap() = None;
            self.clear_inflight();
            return;
        };

        let _guard = self.refresh_gate.lock().await;
        let cur_gen = self.generation.load(Ordering::Acquire);
        if !self.url_matches(&base) {
            return;
        }
        let Some(ver_val) = self.get_json(&base, "api/version").await else {
            if self.url_matches(&base) && self.generation.load(Ordering::Acquire) == cur_gen {
                self.clear_inflight();
                self.publish(&base, LlamaSwapSnapshot::offline());
            }
            return;
        };
        let models_val = self.get_json(&base, "v1/models").await;
        let today = self.read_activity(&base).await;
        if !self.url_matches(&base) || self.generation.load(Ordering::Acquire) != cur_gen {
            return;
        }
        let inflight = self.inflight_now();
        let snap = LlamaSwapSnapshot {
            connected: true,
            error: None,
            version: Self::parse_version(&ver_val),
            loaded_models: Self::parse_loaded_models(models_val.as_ref()),
            gen_tps: today.4,
            today_requests: today.0,
            today_input_tokens: today.1,
            today_output_tokens: today.2,
            last_request_at: today.3,
            inflight: inflight.len(),
            inflight_requests: inflight,
        };
        self.publish(&base, snap);
    }

    fn publish(&self, base: &Url, snap: LlamaSwapSnapshot) {
        if self.url_matches(base) {
            *self.published.write().unwrap() = Some(PublishedSnapshot {
                url: base.clone(),
                snapshot: snap,
            });
        }
    }

    async fn get_json(&self, base: &Url, path: &str) -> Option<Value> {
        let url = base.join(path).ok()?;
        let res = tokio::time::timeout(
            Duration::from_secs(REST_TIMEOUT_SECS),
            self.http.get(url).send(),
        )
        .await
        .ok()?
        .ok()?;
        if !res.status().is_success() {
            return None;
        }
        if res.content_length().is_some_and(|l| l > MAX_BODY_BYTES as u64) {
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
        let text = String::from_utf8_lossy(&buf);
        hyperdeck_core::jsonc::parse_jsonc_value(&text).ok()
    }

    pub fn parse_version(val: &Value) -> Option<String> {
        val.get("version")
            .and_then(|v| v.as_str())
            .map(str::to_string)
    }

    pub fn parse_loaded_models(val: Option<&Value>) -> Vec<String> {
        let Some(arr) = val.and_then(|v| v.get("data")).and_then(|v| v.as_array()) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for m in arr {
            let loaded = m
                .get("status")
                .and_then(|s| s.get("value"))
                .and_then(|v| v.as_str())
                == Some("loaded");
            if loaded {
                if let Some(id) = m.get("id").and_then(|v| v.as_str()) {
                    out.push(id.to_string());
                }
            }
        }
        out
    }

    async fn read_activity(
        &self,
        base: &Url,
    ) -> (Option<i32>, Option<i64>, Option<i64>, Option<String>, Option<f64>) {
        let now_local = Local::now();
        let day_start = now_local
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .and_then(|ndt| Local.from_local_datetime(&ndt).single())
            .unwrap_or(now_local);
        let start_encoded: String = url::form_urlencoded::byte_serialize(
            day_start.to_rfc3339().as_bytes(),
        )
        .collect();

        let first_path = format!(
            "api/metrics/activity?start={}&limit={}&page=1",
            start_encoded, ACTIVITY_WINDOW
        );
        let Some(first_page) = self.get_json(base, &first_path).await else {
            return (None, None, None, None, None);
        };
        let Some(first_data) = first_page.get("data").and_then(|v| v.as_array()) else {
            return (None, None, None, None, None);
        };
        let total = first_page
            .get("total")
            .and_then(|v| v.as_i64())
            .filter(|&t| t >= 0)
            .map(|t| t as usize);

        let mut input: i64 = 0;
        let mut output: i64 = 0;
        let mut in_day: usize = 0;
        let mut seen: usize = 0;
        let mut last: Option<DateTime<Local>> = None;
        let mut tps: Option<f64> = None;
        let mut newest_read = false;
        let mut saw_older = false;
        let mut complete = true;
        let mut row_ids: HashSet<i64> = HashSet::new();
        let mut newest_id: Option<i64> = None;

        for page_no in 1..=MAX_ACTIVITY_PAGES {
            let page_val;
            let data: &Vec<Value> = if page_no == 1 {
                first_data
            } else {
                let p = format!(
                    "api/metrics/activity?start={}&limit={}&page={}",
                    start_encoded, ACTIVITY_WINDOW, page_no
                );
                let Some(nxt) = self.get_json(base, &p).await else {
                    complete = false;
                    break;
                };
                page_val = nxt;
                let Some(arr) = page_val.get("data").and_then(|v| v.as_array()) else {
                    complete = false;
                    break;
                };
                if newest_id.is_none() {
                    if let (Some(before), Some(now_tot)) = (
                        total,
                        page_val.get("total").and_then(|v| v.as_i64()).map(|x| x as usize),
                    ) {
                        if now_tot != before {
                            complete = false;
                            break;
                        }
                    }
                }
                arr
            };

            if page_no == 1 {
                for entry in data {
                    if let Some(id) = entry.get("id").and_then(|v| v.as_i64()) {
                        if newest_id.is_none_or(|cur| id > cur) {
                            newest_id = Some(id);
                        }
                    }
                }
            }

            let mut skipped = 0usize;
            for entry in data {
                if !entry.is_object() {
                    skipped += 1;
                    continue;
                }
                if let Some(row_n) = entry.get("id").and_then(|v| v.as_i64()) {
                    if (page_no > 1 && newest_id.is_some_and(|n| row_n > n))
                        || !row_ids.insert(row_n)
                    {
                        skipped += 1;
                        continue;
                    }
                }
                if !newest_read {
                    newest_read = true;
                    tps = Self::tps_of(entry);
                }
                if let Some(ts) = Self::timestamp_of(entry) {
                    if last.is_none_or(|l| ts > l) {
                        last = Some(ts);
                    }
                    if ts < day_start {
                        saw_older = true;
                        break;
                    }
                }
                in_day += 1;
                if let Some(tk) = entry.get("tokens") {
                    input += tk.get("input_tokens").and_then(|v| v.as_i64()).unwrap_or(0);
                    output += tk.get("output_tokens").and_then(|v| v.as_i64()).unwrap_or(0);
                }
            }
            if saw_older {
                break;
            }
            seen += data.len().saturating_sub(skipped);
            if let Some(exp) = total {
                if seen >= exp {
                    break;
                }
                if data.is_empty() {
                    complete = false;
                    break;
                }
            } else if data.is_empty() {
                break;
            }
            if page_no == MAX_ACTIVITY_PAGES {
                complete = false;
            }
        }

        if (total == Some(0) || (total.is_none() && complete && in_day == 0)) && last.is_none() {
            if let Some(newest) = self.get_json(base, "api/metrics/activity?limit=1&page=1").await {
                if let Some(first) = newest
                    .get("data")
                    .and_then(|v| v.as_array())
                    .and_then(|a| a.first())
                {
                    tps = Self::tps_of(first);
                    last = Self::timestamp_of(first);
                }
            }
        }

        let requests = if saw_older {
            complete.then_some(in_day.min(i32::MAX as usize) as i32)
        } else {
            total
                .map(|t| t.min(i32::MAX as usize) as i32)
                .or_else(|| complete.then_some(in_day.min(i32::MAX as usize) as i32))
        };
        (
            requests,
            complete.then_some(input),
            complete.then_some(output),
            last.map(|dt| dt.to_rfc3339()),
            tps,
        )
    }

    fn tps_of(entry: &Value) -> Option<f64> {
        entry
            .get("tokens")
            .and_then(|t| t.get("tokens_per_second"))
            .and_then(|v| v.as_f64())
            .filter(|n| n.is_finite())
    }

    fn timestamp_of(entry: &Value) -> Option<DateTime<Local>> {
        entry
            .get("timestamp")
            .and_then(|v| v.as_str())
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&Local))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inflight_projection_hides_path_and_resp_bytes_and_tracks_ops() {
        let dir = std::env::temp_dir().join(format!("pb_llamaswap_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("config.json");
        std::fs::write(&cfg, r#"{"llamaSwap":{"url":"http://127.0.0.1:8080"}}"#).unwrap();
        let mon = LlamaSwapMonitor::new(ConfigStore::new(cfg));

        let t0 = Utc::now();
        mon.apply_inflight_event_at(
            r#"{"operation":"snapshot","requests":[{"id":"r1","model":"qwen3","req_path":"/v1/chat/completions","elapsed_ms":500,"resp_bytes":4096}]}"#,
            None,
            t0,
        );
        let list = mon.inflight_at(t0 + chrono::Duration::milliseconds(1000));
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].elapsed_ms, 1500);
        let view = LlamaSwapMonitor::inflight_view(&list);
        let json = serde_json::to_string(&view).unwrap();
        assert!(json.contains("\"model\":\"qwen3\""));
        assert!(!json.contains("req_path"));
        assert!(!json.contains("respBytes"));
        assert!(!json.contains("/v1/chat/completions"));

        mon.apply_inflight_event_at(r#"{"operation":"remove","id":"r1"}"#, None, t0);
        assert!(mon.inflight_at(t0).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn loaded_models_and_version_parsers() {
        let ver = serde_json::json!({"version":"v1.2.3"});
        assert_eq!(LlamaSwapMonitor::parse_version(&ver).as_deref(), Some("v1.2.3"));
        let models = serde_json::json!({
            "data": [
                {"id":"m1","status":{"value":"loaded"}},
                {"id":"m2","status":{"value":"unloaded"}}
            ]
        });
        assert_eq!(
            LlamaSwapMonitor::parse_loaded_models(Some(&models)),
            vec!["m1"]
        );
    }
}

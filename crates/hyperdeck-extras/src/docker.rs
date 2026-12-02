use chrono::DateTime;
use hyperdeck_core::config::ConfigStore;
use hyperdeck_core::paths::now_unix_ms;
use hyperdeck_integrations::tool_process::{find_tool, run_tool};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex as AsyncMutex, Notify};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DockerContainer {
    pub id: String,
    pub name: String,
    pub image: String,
    pub state: String,
    pub status: String,
    pub health: Option<String>,
    pub cpu: Option<f64>,
    pub mem: Option<String>,
    pub project: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DockerSnapshot {
    pub available: bool,
    pub error: Option<String>,
    pub containers: Vec<DockerContainer>,
    pub updated: i64,
}

impl Default for DockerSnapshot {
    fn default() -> Self {
        Self {
            available: false,
            error: None,
            containers: Vec::new(),
            updated: 0,
        }
    }
}

pub struct DockerMonitor {
    config: ConfigStore,
    snap: RwLock<DockerSnapshot>,
    last_request_ms: AtomicI64,
    stats: Mutex<HashMap<String, (f64, String)>>,
    stats_at: Mutex<Option<Instant>>,
    gate: AsyncMutex<()>,
    clis: Vec<PathBuf>,
    active_cli: RwLock<Option<PathBuf>>,
    shutdown: Arc<Notify>,
}

impl DockerMonitor {
    pub fn new(config: ConfigStore) -> Arc<Self> {
        Arc::new(Self {
            config,
            snap: RwLock::new(DockerSnapshot::default()),
            last_request_ms: AtomicI64::new(0),
            stats: Mutex::new(HashMap::new()),
            stats_at: Mutex::new(None),
            gate: AsyncMutex::new(()),
            clis: Self::find_clis(),
            active_cli: RwLock::new(None),
            shutdown: Arc::new(Notify::new()),
        })
    }

    pub fn stop(&self) {
        self.shutdown.notify_waiters();
    }

    fn find_clis() -> Vec<PathBuf> {
        let mut out = Vec::new();
        for name in ["docker", "podman"] {
            if let Some(p) = find_tool(name) {
                out.push(p);
                continue;
            }
            let app_bin = PathBuf::from("/Applications/Docker.app/Contents/Resources/bin").join(name);
            if app_bin.is_file() {
                out.push(app_bin);
            }
        }
        out
    }

    pub fn snapshot(&self) -> DockerSnapshot {
        self.last_request_ms.store(mono_ms(), Ordering::Release);
        self.snap.read().unwrap().clone()
    }

    pub async fn snapshot_async(&self) -> DockerSnapshot {
        self.last_request_ms.store(mono_ms(), Ordering::Release);
        if self.snap.read().unwrap().updated == 0 {
            let _ = tokio::time::timeout(Duration::from_secs(2), self.refresh_cold(true)).await;
        }
        self.snap.read().unwrap().clone()
    }

    pub fn control_allowed(&self) -> bool {
        self.config
            .get()
            .widgets(true)
            .into_iter()
            .any(|w| w.widget_type == "docker" && w.opt_bool("control") == Some(true))
    }

    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                let last = self.last_request_ms.load(Ordering::Acquire);
                let active = last > 0 && mono_ms() - last < 30_000;
                if active {
                    if let Ok(_g) = self.gate.try_lock() {
                        self.refresh_core(true).await;
                    }
                    tokio::select! {
                        _ = self.shutdown.notified() => break,
                        _ = tokio::time::sleep(Duration::from_secs(4)) => {}
                    }
                } else {
                    tokio::select! {
                        _ = self.shutdown.notified() => break,
                        _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                    }
                }
            }
        })
    }

    async fn refresh_cold(&self, with_stats: bool) {
        let Ok(_g) = tokio::time::timeout(Duration::from_secs(2), self.gate.lock()).await else {
            return;
        };
        if self.snap.read().unwrap().updated == 0 {
            self.refresh_core(with_stats).await;
        }
    }

    async fn refresh_core(&self, with_stats: bool) {
        let cli_opt = self
            .active_cli
            .read()
            .unwrap()
            .clone()
            .or_else(|| self.clis.first().cloned());
        let Some(mut cli) = cli_opt else {
            *self.snap.write().unwrap() = DockerSnapshot {
                available: false,
                error: Some("Docker is not installed (no docker or podman command found)".to_string()),
                containers: Vec::new(),
                updated: now_unix_ms(),
            };
            return;
        };

        let mut fmt = Self::format_arg(&cli);
        let mut res = Self::exec(&cli, &["ps", "-a", "--format", fmt]).await;
        if res.0 != 0 && self.clis.len() > 1 {
            for alt in &self.clis {
                if alt == &cli {
                    continue;
                }
                let alt_fmt = Self::format_arg(alt);
                let r2 = Self::exec(alt, &["ps", "-a", "--format", alt_fmt]).await;
                if r2.0 == 0 {
                    cli = alt.clone();
                    fmt = alt_fmt;
                    *self.active_cli.write().unwrap() = Some(alt.clone());
                    res = r2;
                    break;
                }
            }
        } else if res.0 == 0 {
            *self.active_cli.write().unwrap() = Some(cli.clone());
        }

        if res.0 != 0 {
            let prev_containers = self.snap.read().unwrap().containers.clone();
            *self.snap.write().unwrap() = DockerSnapshot {
                available: true,
                error: Some(
                    first_line(&res.2).unwrap_or_else(|| "docker ps failed".to_string()),
                ),
                containers: prev_containers,
                updated: now_unix_ms(),
            };
            return;
        }

        let stats_snapshot = self.stats.lock().unwrap().clone();
        let list = Self::parse_containers(&res.1, Some(&stats_snapshot));
        *self.snap.write().unwrap() = DockerSnapshot {
            available: true,
            error: None,
            containers: list,
            updated: now_unix_ms(),
        };

        let due_stats = {
            let g = self.stats_at.lock().unwrap();
            g.is_none_or(|at| at.elapsed() > Duration::from_secs(15))
        };
        if with_stats && due_stats {
            *self.stats_at.lock().unwrap() = Some(Instant::now());
            let (sc, so, _) = Self::exec(&cli, &["stats", "--no-stream", "--format", fmt]).await;
            if sc == 0 {
                let parsed = Self::parse_stats(&so);
                *self.stats.lock().unwrap() = parsed.clone();
                let updated_list = Self::parse_containers(&res.1, Some(&parsed));
                *self.snap.write().unwrap() = DockerSnapshot {
                    available: true,
                    error: None,
                    containers: updated_list,
                    updated: now_unix_ms(),
                };
            }
        }
    }

    pub async fn act_async(&self, id: &str, action: &str) -> Option<String> {
        if !self.control_allowed() {
            return Some(
                "starting and stopping containers is turned off in the widget's settings".to_string(),
            );
        }
        if !matches!(action, "start" | "stop" | "restart") {
            return Some("unknown action".to_string());
        }
        if self.snap.read().unwrap().updated == 0 {
            self.refresh_cold(false).await;
        }
        if !self
            .snap
            .read()
            .unwrap()
            .containers
            .iter()
            .any(|c| c.id == id)
        {
            return Some("unknown container".to_string());
        }
        let Some(cli) = self
            .active_cli
            .read()
            .unwrap()
            .clone()
            .or_else(|| self.clis.first().cloned())
        else {
            return Some("no docker or podman command found".to_string());
        };
        if !self.control_allowed() {
            return Some(
                "starting and stopping containers is turned off in the widget's settings".to_string(),
            );
        }
        let (code, _, err) = Self::exec(&cli, &[action, id]).await;
        tracing::info!(
            "docker {} {}: {}",
            action,
            id,
            if code == 0 { "ok" } else { err.trim() }
        );
        *self.stats_at.lock().unwrap() = None;
        self.last_request_ms.store(mono_ms(), Ordering::Release);
        if let Ok(_g) = tokio::time::timeout(Duration::from_secs(25), self.gate.lock()).await {
            self.refresh_core(true).await;
        }
        if code == 0 {
            None
        } else {
            Some(first_line(&err).unwrap_or_else(|| format!("docker {} failed", action)))
        }
    }

    fn format_arg(cli: &Path) -> &'static str {
        let stem = cli
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if stem.eq_ignore_ascii_case("podman") {
            "json"
        } else {
            "{{json .}}"
        }
    }

    async fn exec(cli: &Path, args: &[&str]) -> (i32, String, String) {
        let path_env = {
            let cur = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string());
            let mut parts: Vec<String> = cur.split(':').map(str::to_string).collect();
            for extra in ["/opt/homebrew/bin", "/usr/local/bin", "/Volumes/Drive/.system/homebrew/bin"] {
                if !parts.iter().any(|p| p == extra) {
                    parts.push(extra.to_string());
                }
            }
            parts.join(":")
        };
        match run_tool(
            &cli.to_string_lossy(),
            args,
            Duration::from_secs(20),
            None,
            &[("PATH", Some(&path_env))],
        )
        .await
        {
            Ok(out) => (out.exit_code, out.output, out.error),
            Err(e) => (-1, String::new(), e.to_string()),
        }
    }

    pub fn parse_stats(raw: &str) -> HashMap<String, (f64, String)> {
        let mut stats = HashMap::new();
        for j in enumerate_json(raw) {
            let id = str_k(&j, "ID")
                .or_else(|| str_k(&j, "id"))
                .or_else(|| str_k(&j, "ContainerID"))
                .or_else(|| str_k(&j, "Container"))
                .unwrap_or_default();
            if id.is_empty() {
                continue;
            }
            let short_id = if id.len() > 12 {
                id[..12].to_string()
            } else {
                id
            };
            let cpu = str_k(&j, "CPUPerc")
                .or_else(|| str_k(&j, "cpu_percent"))
                .or_else(|| str_k(&j, "avg_cpu"))
                .and_then(|s| s.trim_end_matches('%').trim().parse::<f64>().ok())
                .or_else(|| num_k(&j, "CPU"))
                .or_else(|| num_k(&j, "AvgCPU"))
                .unwrap_or(0.0);

            let mem = if let Some(ms) = str_k(&j, "MemUsage").or_else(|| str_k(&j, "mem_usage")) {
                let part = ms.split('/').next().unwrap_or("").trim();
                if part == "--" || part == "0B" {
                    String::new()
                } else {
                    part.to_string()
                }
            } else if let Some(bytes) = num_k(&j, "MemUsage").filter(|&b| b > 0.0) {
                format_bytes(bytes)
            } else {
                String::new()
            };
            stats.insert(short_id.to_ascii_lowercase(), (cpu, mem));
        }
        stats
    }

    pub fn parse_containers(
        raw: &str,
        stats: Option<&HashMap<String, (f64, String)>>,
    ) -> Vec<DockerContainer> {
        let mut list = Vec::new();
        for j in enumerate_json(raw) {
            if j.get("IsInfra") == Some(&Value::Bool(true)) {
                continue;
            }
            let id = str_k(&j, "ID")
                .or_else(|| str_k(&j, "Id"))
                .or_else(|| str_k(&j, "id"))
                .unwrap_or_default();
            if id.is_empty() {
                continue;
            }
            let short_id = if id.len() > 12 {
                id[..12].to_string()
            } else {
                id
            };
            let name = first_str(&j, "Names")
                .or_else(|| str_k(&j, "Name"))
                .unwrap_or_else(|| short_id.clone())
                .trim_start_matches('/')
                .to_string();
            let image = clean_image(&str_k(&j, "Image").unwrap_or_default());
            let state = str_k(&j, "State").unwrap_or_default().to_ascii_lowercase();
            let status = str_k(&j, "Status")
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| fallback_status(&j, &state));
            let project = extract_project(&j);
            let hs = str_k(&j, "HealthStatus")
                .or_else(|| str_k(&j, "Health"))
                .or_else(|| str_k(&j, "Healthcheck"));
            let health = hs.filter(|h| !h.is_empty() && !h.eq_ignore_ascii_case("none"));
            let st = stats.and_then(|m| m.get(&short_id.to_ascii_lowercase()));
            list.push(DockerContainer {
                id: short_id,
                name,
                image,
                state,
                status,
                health,
                cpu: st.map(|x| x.0),
                mem: st.map(|x| x.1.clone()),
                project,
            });
        }
        list.sort_by(|a, b| {
            (a.state != "running")
                .cmp(&(b.state != "running"))
                .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
        });
        list
    }
}

fn enumerate_json(raw: &str) -> Vec<Value> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if trimmed.starts_with('[') {
        if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(trimmed) {
            return arr.into_iter().filter(|v| v.is_object()).collect();
        }
    }
    let mut out = Vec::new();
    for line in trimmed.lines() {
        let t = line.trim();
        if !t.starts_with('{') {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(t) {
            if v.is_object() {
                out.push(v);
            }
        }
    }
    out
}

fn extract_project(j: &Value) -> Option<String> {
    if let Some(labels) = j.get("Labels") {
        if let Some(s) = labels.as_str() {
            for l in s.split(',').map(str::trim).filter(|x| !x.is_empty()) {
                if let Some(rest) = l
                    .strip_prefix("com.docker.compose.project=")
                    .or_else(|| l.strip_prefix("io.podman.compose.project="))
                {
                    let p = rest.trim();
                    if !p.is_empty() {
                        return Some(p.to_string());
                    }
                }
            }
        } else if let Some(obj) = labels.as_object() {
            let p = obj
                .get("com.docker.compose.project")
                .or_else(|| obj.get("io.podman.compose.project"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(proj) = p {
                return Some(proj.to_string());
            }
        }
    }
    str_k(j, "PodName").filter(|s| !s.is_empty())
}

fn clean_image(image: &str) -> String {
    if let Some(rest) = image.strip_prefix("docker.io/library/") {
        rest.to_string()
    } else if let Some(rest) = image.strip_prefix("docker.io/") {
        rest.to_string()
    } else {
        image.to_string()
    }
}

fn fallback_status(j: &Value, state: &str) -> String {
    if state == "running" {
        if let Some(started) = try_started_unix_secs(j).filter(|&s| s > 0) {
            let now = chrono::Utc::now().timestamp();
            let sec = (now - started).max(0);
            if sec >= 86400 {
                return format!("Up {} days", sec / 86400);
            }
            if sec >= 3600 {
                return format!("Up {} hours", sec / 3600);
            }
            if sec >= 60 {
                return format!("Up {} minutes", sec / 60);
            }
            return format!("Up {} seconds", sec);
        }
    }
    str_k(j, "CreatedAt")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| state.to_string())
}

fn try_started_unix_secs(j: &Value) -> Option<i64> {
    if let Some(n) = num_k(j, "StartedAt").filter(|&n| n > 0.0) {
        return Some(n as i64);
    }
    let s = str_k(j, "StartedAt")?;
    let dt = DateTime::parse_from_rfc3339(&s).ok()?;
    (dt.timestamp() > 0).then(|| dt.timestamp())
}

fn format_bytes(bytes: f64) -> String {
    if bytes >= 1_000_000_000.0 {
        trim_dec(bytes / 1_000_000_000.0, 2, "GB")
    } else if bytes >= 1_000_000.0 {
        trim_dec(bytes / 1_000_000.0, 1, "MB")
    } else if bytes >= 1_000.0 {
        format!("{:.0}kB", bytes / 1_000.0)
    } else {
        format!("{:.0}B", bytes)
    }
}

fn trim_dec(v: f64, places: usize, unit: &str) -> String {
    let s = format!("{:.*}", places, v);
    let trimmed = s.trim_end_matches('0').trim_end_matches('.');
    format!("{}{}", trimmed, unit)
}

fn str_k(j: &Value, name: &str) -> Option<String> {
    j.get(name).and_then(|v| v.as_str()).map(str::to_string)
}

fn first_str(j: &Value, name: &str) -> Option<String> {
    let v = j.get(name)?;
    if let Some(s) = v.as_str() {
        return Some(s.to_string());
    }
    v.as_array()?
        .iter()
        .filter_map(|x| x.as_str())
        .find(|s| !s.is_empty())
        .map(str::to_string)
}

fn num_k(j: &Value, name: &str) -> Option<f64> {
    j.get(name).and_then(|v| v.as_f64())
}

fn first_line(s: &str) -> Option<String> {
    s.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(str::to_string)
}

fn mono_ms() -> i64 {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    START.elapsed().as_millis() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_docker_ndjson_podman_array_and_stats() {
        let ps = r#"{"ID":"abcdef1234567890","Names":"web","Image":"docker.io/library/nginx:latest","State":"running","Status":"Up 2 hours","Labels":"com.docker.compose.project=myproj"}
{"ID":"1111222233334444","Names":"db","Image":"postgres:16","State":"exited","Status":"Exited (0)"}"#;
        let stats_raw = r#"{"ID":"abcdef123456","CPUPerc":"12.5%","MemUsage":"25.4MiB / 1GiB"}"#;
        let stats = DockerMonitor::parse_stats(stats_raw);
        let list = DockerMonitor::parse_containers(ps, Some(&stats));
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].name, "web");
        assert_eq!(list[0].image, "nginx:latest");
        assert_eq!(list[0].project.as_deref(), Some("myproj"));
        assert_eq!(list[0].cpu, Some(12.5));
        assert_eq!(list[0].mem.as_deref(), Some("25.4MiB"));
        assert_eq!(list[1].state, "exited");
    }
}

#![cfg(target_os = "macos")]

use crate::sys_ffi::read_plist_cfbundle_icon_file;
use hyperdeck_core::config::ConfigStore;
use hyperdeck_core::traits::AppListEntry;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use tokio::sync::Semaphore;

const RESCAN_MS: i64 = 5 * 60_000;
const FAILURE_RETRY_MS: i64 = 10_000;

#[derive(Debug, Clone)]
pub struct AppEntry {
    pub id: String,
    pub name: String,
    pub path: String,
}

struct IconCacheEntry {
    png: Option<Vec<u8>>,
    at_ms: i64,
}

pub struct AppCatalog {
    cfg: ConfigStore,
    roots: Vec<PathBuf>,
    apps: RwLock<Vec<AppEntry>>,
    by_id: RwLock<HashMap<String, AppEntry>>,
    extra_by_id: RwLock<HashMap<String, AppEntry>>,
    scanned_at: AtomicI64,
    scanning: AtomicBool,
    warming: AtomicBool,
    warm_enabled: AtomicBool,
    stopped: AtomicBool,
    icons: Mutex<HashMap<String, IconCacheEntry>>,
    icon_gates: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    icon_slots: Arc<Semaphore>,
}

impl AppCatalog {
    pub const WIDGET_TYPE: &'static str = "apps";

    pub fn new(cfg: ConfigStore) -> Arc<Self> {
        let home = std::env::var("HOME").unwrap_or_default();
        let mut roots = vec![
            PathBuf::from("/Applications"),
            PathBuf::from("/System/Applications"),
        ];
        if !home.is_empty() {
            roots.push(PathBuf::from(home).join("Applications"));
        }
        Self::with_roots(cfg, roots)
    }

    pub fn with_roots(cfg: ConfigStore, roots: Vec<PathBuf>) -> Arc<Self> {
        Arc::new(Self {
            cfg,
            roots,
            apps: RwLock::new(Vec::new()),
            by_id: RwLock::new(HashMap::new()),
            extra_by_id: RwLock::new(HashMap::new()),
            scanned_at: AtomicI64::new(i64::MIN / 2),
            scanning: AtomicBool::new(false),
            warming: AtomicBool::new(false),
            warm_enabled: AtomicBool::new(true),
            stopped: AtomicBool::new(false),
            icons: Mutex::new(HashMap::new()),
            icon_gates: Mutex::new(HashMap::new()),
            icon_slots: Arc::new(Semaphore::new(2)),
        })
    }

    pub fn set_warm_icons(&self, enabled: bool) {
        self.warm_enabled.store(enabled, Ordering::Release);
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
    }

    pub fn id_of(path: &str) -> String {
        let d = Sha256::digest(path.as_bytes());
        let mut out = String::with_capacity(16);
        for b in &d[..8] {
            out.push_str(&format!("{:02x}", b));
        }
        out
    }

    pub fn open_allowed(&self) -> bool {
        self.cfg
            .get()
            .widgets(true)
            .into_iter()
            .any(|w| matches!(w.widget_type.as_str(), Self::WIDGET_TYPE | "app-dock"))
    }

    pub fn list(self: &Arc<Self>, warm_icons: bool) -> Vec<AppListEntry> {
        let first = {
            let by_id = self.by_id.read().unwrap();
            by_id.is_empty() && self.scanned_at.load(Ordering::Acquire) < 0
        };
        if first {
            self.rescan(warm_icons);
        } else {
            let now = hyperdeck_core::paths::now_unix_ms();
            if now - self.scanned_at.load(Ordering::Acquire) > RESCAN_MS
                && !self.scanning.swap(true, Ordering::AcqRel)
            {
                let me = self.clone();
                std::thread::spawn(move || {
                    me.rescan(warm_icons);
                    me.scanning.store(false, Ordering::Release);
                });
            }
        }
        self.apps
            .read()
            .unwrap()
            .iter()
            .map(|a| AppListEntry {
                id: a.id.clone(),
                name: a.name.clone(),
            })
            .collect()
    }

    pub fn find(self: &Arc<Self>, id: &str) -> Option<AppEntry> {
        if id.is_empty() {
            return None;
        }
        if let Some(hit) = self.extra_by_id.read().unwrap().get(id).cloned() {
            return Some(hit);
        }
        let _ = self.list(true);
        self.by_id
            .read()
            .unwrap()
            .get(id)
            .cloned()
            .or_else(|| self.extra_by_id.read().unwrap().get(id).cloned())
    }

    pub fn ensure_known_apps(&self, entries: &[(String, String)]) {
        if entries.is_empty() {
            return;
        }
        let mut missing: Vec<(&str, &str, String)> = Vec::new();
        {
            let by_id = self.by_id.read().unwrap();
            let extra = self.extra_by_id.read().unwrap();
            for (name, path) in entries {
                if path.is_empty() {
                    continue;
                }
                let id = Self::id_of(path);
                if !extra.contains_key(&id) && !by_id.contains_key(&id) {
                    missing.push((name.as_str(), path.as_str(), id));
                }
            }
        }
        if missing.is_empty() {
            return;
        }
        let mut extra = self.extra_by_id.write().unwrap();
        for (name, path, id) in missing {
            if extra.contains_key(&id) || !Path::new(path).exists() {
                continue;
            }
            extra.insert(
                id.clone(),
                AppEntry {
                    id,
                    name: name.to_string(),
                    path: path.to_string(),
                },
            );
        }
    }

    pub fn rescan(self: &Arc<Self>, warm_icons: bool) {
        let mut found: HashMap<String, AppEntry> = HashMap::new();
        for root in &self.roots {
            for app in scan_bundles(root) {
                let id = Self::id_of(&app);
                let name = Path::new(&app)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&app)
                    .to_string();
                found.entry(id.clone()).or_insert(AppEntry {
                    id,
                    name,
                    path: app,
                });
            }
        }
        let include_finder = self
            .roots
            .iter()
            .any(|r| r == Path::new("/System/Applications"));
        if include_finder {
            let finder = "/System/Library/CoreServices/Finder.app";
            if Path::new(finder).is_dir() {
                let id = Self::id_of(finder);
                found.entry(id.clone()).or_insert(AppEntry {
                    id,
                    name: "Finder".to_string(),
                    path: finder.to_string(),
                });
            }
        }
        let mut list: Vec<AppEntry> = found.values().cloned().collect();
        list.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
        });

        *self.apps.write().unwrap() = list.clone();
        *self.by_id.write().unwrap() = found;
        self.scanned_at
            .store(hyperdeck_core::paths::now_unix_ms(), Ordering::Release);

        if warm_icons
            && self.warm_enabled.load(Ordering::Acquire)
            && !self.stopped.load(Ordering::Acquire)
            && !self.warming.swap(true, Ordering::AcqRel)
        {
            let me = self.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    for a in list {
                        if me.stopped.load(Ordering::Acquire)
                            || !me.warm_enabled.load(Ordering::Acquire)
                        {
                            break;
                        }
                        if me.try_cached(&a.id).is_some() {
                            continue;
                        }
                        let _ = me.icon_async(&a.id).await;
                    }
                    me.warming.store(false, Ordering::Release);
                });
            } else {
                self.warming.store(false, Ordering::Release);
            }
        }
    }

    pub fn open(self: &Arc<Self>, id: &str) -> Result<(), String> {
        if !self.open_allowed() {
            return Err("Add an All apps widget to a page to open apps from the phone".to_string());
        }
        let Some(app) = self.find(id) else {
            return Err("Unknown app".to_string());
        };
        if !Path::new(&app.path).is_dir() {
            return Err(format!("{} is no longer installed", app.name));
        }
        if crate::dock::MacDock::focus_path_if_running(&app.path) {
            tracing::info!("app {} focused from the phone: ok", app.name);
            return Ok(());
        }
        let ok = launch_detached("/usr/bin/open", &[&app.path]);
        tracing::info!(
            "app {} opened from the phone: {}",
            app.name,
            if ok { "ok" } else { "failed" }
        );
        if ok {
            Ok(())
        } else {
            Err(format!("Could not open {}", app.name))
        }
    }

    fn try_cached(&self, id: &str) -> Option<Option<Vec<u8>>> {
        let cache = self.icons.lock().unwrap();
        let entry = cache.get(id)?;
        let now = hyperdeck_core::paths::now_unix_ms();
        if entry.png.is_none() && now - entry.at_ms >= FAILURE_RETRY_MS {
            return None;
        }
        Some(entry.png.clone())
    }

    pub async fn icon_async(self: &Arc<Self>, id: &str) -> Option<Vec<u8>> {
        let app = self.find(id)?;
        if let Some(hit) = self.try_cached(id) {
            return hit;
        }
        let gate = {
            let mut gates = self.icon_gates.lock().unwrap();
            gates
                .entry(id.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        let _gate_guard = gate.lock().await;
        if let Some(hit) = self.try_cached(id) {
            return hit;
        }
        let _permit = self.icon_slots.acquire().await.ok()?;
        let path_clone = app.path.clone();
        let id_clone = app.id.clone();
        let png = tokio::task::spawn_blocking(move || make_app_icon(&id_clone, &path_clone))
            .await
            .ok()
            .flatten();
        self.icons.lock().unwrap().insert(
            id.to_string(),
            IconCacheEntry {
                png: png.clone(),
                at_ms: hyperdeck_core::paths::now_unix_ms(),
            },
        );
        png
    }
}

fn scan_bundles(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(root) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name.starts_with('.') {
            continue;
        }
        if name.to_ascii_lowercase().ends_with(".app") {
            out.push(path.to_string_lossy().into_owned());
            continue;
        }
        if let Ok(sub) = std::fs::read_dir(&path) {
            for inner in sub.flatten() {
                let ip = inner.path();
                if !ip.is_dir() {
                    continue;
                }
                let iname = ip.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if !iname.starts_with('.') && iname.to_ascii_lowercase().ends_with(".app") {
                    out.push(ip.to_string_lossy().into_owned());
                }
            }
        }
    }
    out
}

fn make_app_icon(id: &str, app_path: &str) -> Option<Vec<u8>> {
    let dir = std::env::temp_dir().join("hyperdeck-app-icons");
    let _ = std::fs::create_dir_all(&dir);
    let target = dir.join(format!("{}.png", id));
    if target.is_file() {
        if let Ok(bytes) = std::fs::read(&target) {
            if !bytes.is_empty() {
                return Some(bytes);
            }
        }
    }

    let tmp_png = dir.join(format!("{}.{}.tmp.png", id, uuid::Uuid::new_v4().simple()));
    let ql_dir = dir.join(format!("ql-{}-{}", id, uuid::Uuid::new_v4().simple()));

    let plist_path = Path::new(app_path).join("Contents").join("Info.plist");
    if let Ok(plist_bytes) = std::fs::read(&plist_path) {
        if let Some(mut icon_name) = read_plist_cfbundle_icon_file(&plist_bytes) {
            let trimmed = icon_name.trim().to_string();
            if !trimmed.is_empty() {
                icon_name = if trimmed.to_ascii_lowercase().ends_with(".icns") {
                    trimmed
                } else {
                    format!("{}.icns", trimmed)
                };
                if let Some(file_name) = Path::new(&icon_name).file_name() {
                    let icns = Path::new(app_path)
                        .join("Contents")
                        .join("Resources")
                        .join(file_name);
                    if icns.is_file() {
                        let tmp_s = tmp_png.to_string_lossy().into_owned();
                        let icns_s = icns.to_string_lossy().into_owned();
                        let ok = run_with_timeout(
                            "/usr/bin/sips",
                            &["-s", "format", "png", "--resampleWidth", "96", &icns_s, "--out", &tmp_s],
                            8000,
                        );
                        if ok && tmp_png.is_file() {
                            if std::fs::rename(&tmp_png, &target).is_ok() {
                                return std::fs::read(&target).ok();
                            }
                        }
                    }
                }
            }
        }
    }

    let _ = std::fs::create_dir_all(&ql_dir);
    let ql_s = ql_dir.to_string_lossy().into_owned();
    let _ = run_with_timeout(
        "/usr/bin/qlmanage",
        &["-t", "-s", "96", "-o", &ql_s, app_path],
        10_000,
    );
    let res = std::fs::read_dir(&ql_dir)
        .ok()
        .and_then(|rd| {
            rd.flatten()
                .find(|e| {
                    e.path()
                        .extension()
                        .and_then(|s| s.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("png"))
                })
                .map(|e| e.path())
        })
        .and_then(|thumb| {
            std::fs::rename(&thumb, &target).ok()?;
            std::fs::read(&target).ok()
        });
    let _ = std::fs::remove_file(&tmp_png);
    let _ = std::fs::remove_dir_all(&ql_dir);
    res
}

fn run_with_timeout(program: &str, args: &[&str], timeout_ms: u64) -> bool {
    let Ok(mut child) = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

fn launch_detached(program: &str, args: &[&str]) -> bool {
    run_with_timeout(program, args, 10_000)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyperdeck_core::config::ConfigStore;

    #[test]
    fn scans_app_bundles_and_hashes_deterministic_id() {
        let dir = std::env::temp_dir().join(format!("pb_apps_test_{}", uuid::Uuid::new_v4().simple()));
        let apps_dir = dir.join("Apps");
        std::fs::create_dir_all(apps_dir.join("Warp.app")).unwrap();
        std::fs::create_dir_all(apps_dir.join("Utilities").join("Console.app")).unwrap();
        std::fs::create_dir_all(apps_dir.join(".Hidden.app")).unwrap();

        let cfg = ConfigStore::new(dir.join("config.json"));
        let cat = AppCatalog::with_roots(cfg, vec![apps_dir]);
        let list = cat.list(false);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].name, "Console");
        assert_eq!(list[1].name, "Warp");
        assert_eq!(AppCatalog::id_of("/Applications/Warp.app").len(), 16);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

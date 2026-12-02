#![cfg(target_os = "macos")]

use crate::apps::AppCatalog;
use hyperdeck_core::config::AgentConfig;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

unsafe extern "C" {
    fn pb_dock_running_apps_json() -> *mut c_char;
    fn pb_dock_read_prefs_json() -> *mut c_char;
    fn pb_dock_read_plist_apps_json(plist_path_utf8: *const c_char) -> *mut c_char;
    fn pb_dock_app_action(pid: c_int, action_utf8: *const c_char) -> c_int;
    fn pb_dock_free_str(s: *mut c_char);
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DockPrefs {
    pub autohide: bool,
    pub magnification: bool,
    pub edge: String,
    pub tile_size: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DockAppItem {
    pub id: String,
    pub name: String,
    pub bundle_id: String,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<i32>,
    pub pinned: bool,
    pub running: bool,
    pub active: bool,
    pub hidden: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DockSnapshot {
    pub supported: bool,
    pub control: bool,
    pub prefs: Option<DockPrefs>,
    pub items: Vec<DockAppItem>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawPinnedTile {
    pub name: String,
    pub bundle_id: String,
    pub path: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawRunningApp {
    pub pid: i32,
    pub name: String,
    pub bundle_id: String,
    pub path: String,
    pub active: bool,
    pub hidden: bool,
}

fn take_cstr(ptr: *mut c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    let s = unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned();
    unsafe { pb_dock_free_str(ptr) };
    Some(s)
}

pub fn dock_plist_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    PathBuf::from(home).join("Library/Preferences/com.apple.dock.plist")
}

pub fn read_prefs() -> Option<DockPrefs> {
    let json = take_cstr(unsafe { pb_dock_read_prefs_json() })?;
    serde_json::from_str(&json).ok()
}

pub fn read_running_apps() -> Vec<RawRunningApp> {
    let Some(json) = take_cstr(unsafe { pb_dock_running_apps_json() }) else {
        return Vec::new();
    };
    serde_json::from_str(&json).unwrap_or_default()
}

struct PinnedPlistCache {
    path: PathBuf,
    modified: Option<SystemTime>,
    len: u64,
    tiles: Vec<RawPinnedTile>,
}

static PINNED_PLIST_CACHE: OnceLock<Mutex<Option<PinnedPlistCache>>> = OnceLock::new();

pub fn read_pinned_tiles(plist_override: Option<&Path>) -> Vec<RawPinnedTile> {
    let path = plist_override
        .map(Path::to_path_buf)
        .unwrap_or_else(dock_plist_path);
    let meta = std::fs::metadata(&path).ok();
    let modified = meta.as_ref().and_then(|m| m.modified().ok());
    let len = meta.as_ref().map(|m| m.len()).unwrap_or(0);
    if plist_override.is_none() {
        let cache = PINNED_PLIST_CACHE.get_or_init(|| Mutex::new(None));
        if let Some(ref c) = *cache.lock().unwrap() {
            if c.path == path && c.modified == modified && c.len == len {
                return c.tiles.clone();
            }
        }
    }
    let Ok(cpath) = CString::new(path.to_string_lossy().as_bytes()) else {
        return Vec::new();
    };
    let Some(json) = take_cstr(unsafe { pb_dock_read_plist_apps_json(cpath.as_ptr()) }) else {
        return Vec::new();
    };
    let tiles: Vec<RawPinnedTile> = serde_json::from_str(&json).unwrap_or_default();
    if plist_override.is_none() {
        let cache = PINNED_PLIST_CACHE.get_or_init(|| Mutex::new(None));
        *cache.lock().unwrap() = Some(PinnedPlistCache {
            path,
            modified,
            len,
            tiles: tiles.clone(),
        });
    }
    tiles
}

fn norm_path(p: &str) -> String {
    p.trim_end_matches('/').to_ascii_lowercase()
}

pub fn merge_dock_items(
    pinned: Vec<RawPinnedTile>,
    running: Vec<RawRunningApp>,
    show_running: bool,
) -> Vec<DockAppItem> {
    let mut items = Vec::new();
    let mut used_pids: HashSet<i32> = HashSet::new();
    let mut seen_keys: HashSet<String> = HashSet::new();

    // Always place Finder first if it is running and not explicitly in persistent-apps (matching macOS Dock).
    let finder_in_pinned = pinned.iter().any(|p| {
        p.bundle_id.eq_ignore_ascii_case("com.apple.finder")
            || norm_path(&p.path) == "/system/library/coreservices/finder.app"
    });
    if !finder_in_pinned {
        if let Some(finder) = running
            .iter()
            .find(|r| r.bundle_id.eq_ignore_ascii_case("com.apple.finder"))
        {
            used_pids.insert(finder.pid);
            let id_seed = if !finder.path.is_empty() {
                finder.path.as_str()
            } else {
                "com.apple.finder"
            };
            seen_keys.insert(norm_path(id_seed));
            items.push(DockAppItem {
                id: AppCatalog::id_of(id_seed),
                name: if finder.name.is_empty() {
                    "Finder".to_string()
                } else {
                    finder.name.clone()
                },
                bundle_id: finder.bundle_id.clone(),
                path: finder.path.clone(),
                pid: Some(finder.pid),
                pinned: true,
                running: true,
                active: finder.active,
                hidden: finder.hidden,
            });
        }
    }

    for tile in pinned {
        let tile_norm = norm_path(&tile.path);
        let matched = running.iter().find(|r| {
            !used_pids.contains(&r.pid)
                && ((!tile_norm.is_empty() && norm_path(&r.path) == tile_norm)
                    || (!tile.bundle_id.is_empty()
                        && r.bundle_id.eq_ignore_ascii_case(&tile.bundle_id))
                    || (!tile.name.is_empty() && r.name.eq_ignore_ascii_case(&tile.name)))
        });
        let path = if !tile.path.is_empty() {
            tile.path.clone()
        } else {
            matched.map(|m| m.path.clone()).unwrap_or_default()
        };
        let bundle_id = if !tile.bundle_id.is_empty() {
            tile.bundle_id.clone()
        } else {
            matched.map(|m| m.bundle_id.clone()).unwrap_or_default()
        };
        let name = if !tile.name.is_empty() {
            tile.name.clone()
        } else {
            matched.map(|m| m.name.clone()).unwrap_or_default()
        };
        let id_seed = if !path.is_empty() {
            path.as_str()
        } else if !bundle_id.is_empty() {
            bundle_id.as_str()
        } else {
            name.as_str()
        };
        if id_seed.is_empty() {
            continue;
        }
        let dedup_key = norm_path(id_seed);
        if !seen_keys.insert(dedup_key) {
            continue;
        }
        if let Some(m) = matched {
            used_pids.insert(m.pid);
        }
        items.push(DockAppItem {
            id: AppCatalog::id_of(id_seed),
            name,
            bundle_id,
            path,
            pid: matched.map(|m| m.pid),
            pinned: true,
            running: matched.is_some(),
            active: matched.is_some_and(|m| m.active),
            hidden: matched.is_some_and(|m| m.hidden),
        });
    }

    if show_running {
        let mut extra: Vec<&RawRunningApp> = running
            .iter()
            .filter(|r| !used_pids.contains(&r.pid))
            .collect();
        extra.sort_by(|a, b| {
            b.active
                .cmp(&a.active)
                .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
        });
        for r in extra {
            let id_seed = if !r.path.is_empty() {
                r.path.as_str()
            } else if !r.bundle_id.is_empty() {
                r.bundle_id.as_str()
            } else {
                r.name.as_str()
            };
            if id_seed.is_empty() {
                continue;
            }
            let dedup_key = norm_path(id_seed);
            if !seen_keys.insert(dedup_key) {
                continue;
            }
            items.push(DockAppItem {
                id: AppCatalog::id_of(id_seed),
                name: r.name.clone(),
                bundle_id: r.bundle_id.clone(),
                path: r.path.clone(),
                pid: Some(r.pid),
                pinned: false,
                running: true,
                active: r.active,
                hidden: r.hidden,
            });
        }
    }

    items
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DockWidgetFlags {
    pub enabled: bool,
    pub control: bool,
    pub show_running: bool,
    pub show_prefs: bool,
}

pub struct MacDock;

impl MacDock {
    pub fn widget_flags(cfg: &AgentConfig) -> DockWidgetFlags {
        let widgets = cfg.widgets(true);
        let matching: Vec<_> = widgets
            .iter()
            .filter(|w| {
                matches!(w.widget_type.as_str(), "app-dock" | "mac-dock")
                    && w.opt_bool("showDock") != Some(false)
            })
            .collect();
        let enabled = !matching.is_empty();
        let control = matching
            .iter()
            .any(|w| w.opt_bool("control") != Some(false));
        let show_running = matching
            .iter()
            .any(|w| w.opt_bool("showRunning") != Some(false));
        let show_prefs = matching
            .iter()
            .any(|w| w.opt_bool("showPrefs") != Some(false));
        DockWidgetFlags {
            enabled,
            control,
            show_running,
            show_prefs,
        }
    }

    pub fn focus_path_if_running(path: &str) -> bool {
        let target = norm_path(path);
        if target.is_empty() {
            return false;
        }
        read_running_apps()
            .into_iter()
            .find(|r| norm_path(&r.path) == target)
            .is_some_and(|r| call_app_action(r.pid, "focus"))
    }

    pub fn snapshot(cfg: &AgentConfig, apps: &AppCatalog) -> DockSnapshot {
        let flags = Self::widget_flags(cfg);
        let items = merge_dock_items(
            read_pinned_tiles(None),
            read_running_apps(),
            flags.show_running,
        );
        let known: Vec<(String, String)> = items
            .iter()
            .filter(|i| !i.path.is_empty())
            .map(|i| (i.name.clone(), i.path.clone()))
            .collect();
        apps.ensure_known_apps(&known);
        DockSnapshot {
            supported: true,
            control: flags.control,
            prefs: read_prefs(),
            items,
        }
    }

    pub fn act(
        cfg: &AgentConfig,
        apps: &AppCatalog,
        action: &str,
        id: Option<&str>,
        pid: Option<i32>,
        value: Option<&str>,
    ) -> Result<(), String> {
        let flags = Self::widget_flags(cfg);
        if !flags.enabled {
            return Err("Add an Application dock widget to an enabled page first".to_string());
        }
        if !flags.control {
            return Err(
                "Turn on \"Allow macOS Dock actions from the phone\" in the widget's settings"
                    .to_string(),
            );
        }

        match action {
            "autohide" => {
                let target = parse_bool_toggle(value, read_prefs().map(|p| p.autohide));
                set_dock_pref_script(&format!(
                    "tell application \"System Events\" to set autohide of dock preferences to {}",
                    if target { "true" } else { "false" }
                ))
            }
            "magnification" => {
                let target = parse_bool_toggle(value, read_prefs().map(|p| p.magnification));
                set_dock_pref_script(&format!(
                    "tell application \"System Events\" to set magnification of dock preferences to {}",
                    if target { "true" } else { "false" }
                ))
            }
            "edge" => {
                let edge = match value.unwrap_or("").trim().to_ascii_lowercase().as_str() {
                    "left" => "left",
                    "right" => "right",
                    "bottom" => "bottom",
                    _ => return Err("Edge must be bottom, left, or right".to_string()),
                };
                set_dock_pref_script(&format!(
                    "tell application \"System Events\" to set screen edge of dock preferences to {}",
                    edge
                ))
            }
            "open" | "focus" | "hide" | "unhide" | "quit" => {
                let snap = Self::snapshot(cfg, apps);
                let item = id
                    .filter(|s| !s.is_empty())
                    .and_then(|target_id| snap.items.iter().find(|i| i.id == target_id))
                    .or_else(|| {
                        pid.filter(|&p| p > 0)
                            .and_then(|p| snap.items.iter().find(|i| i.pid == Some(p)))
                    });
                let target_pid = pid
                    .filter(|&p| p > 0)
                    .or_else(|| item.and_then(|i| i.pid));
                if action == "open" || action == "focus" {
                    if let Some(p) = target_pid {
                        if call_app_action(p, "focus") {
                            return Ok(());
                        }
                    }
                    let Some(app) = item else {
                        return Err("Unknown Dock app".to_string());
                    };
                    if app.path.is_empty() || !Path::new(&app.path).is_dir() {
                        return Err(format!("{} is unavailable", app.name));
                    }
                    let ok = Command::new("/usr/bin/open")
                        .arg(&app.path)
                        .status()
                        .is_ok_and(|s| s.success());
                    if ok {
                        Ok(())
                    } else {
                        Err(format!("Could not open {}", app.name))
                    }
                } else {
                    let Some(p) = target_pid else {
                        return Err("App is not running".to_string());
                    };
                    if call_app_action(p, action) {
                        Ok(())
                    } else {
                        Err(format!("Could not {} app", action))
                    }
                }
            }
            _ => Err("Unknown Dock action".to_string()),
        }
    }
}

pub fn toggle_autohide() -> Result<(), String> {
    let next = !read_prefs().is_some_and(|p| p.autohide);
    set_dock_pref_script(&format!(
        "tell application \"System Events\" to set autohide of dock preferences to {}",
        if next { "true" } else { "false" }
    ))
}

fn parse_bool_toggle(value: Option<&str>, current: Option<bool>) -> bool {
    match value.map(str::trim).filter(|s| !s.is_empty()) {
        Some(v) if v.eq_ignore_ascii_case("true") || v == "1" || v.eq_ignore_ascii_case("on") => {
            true
        }
        Some(v)
            if v.eq_ignore_ascii_case("false") || v == "0" || v.eq_ignore_ascii_case("off") =>
        {
            false
        }
        _ => !current.unwrap_or(false),
    }
}

fn call_app_action(pid: i32, action: &str) -> bool {
    let Ok(cact) = CString::new(action) else {
        return false;
    };
    unsafe { pb_dock_app_action(pid as c_int, cact.as_ptr()) == 1 }
}

fn set_dock_pref_script(script: &str) -> Result<(), String> {
    let out = Command::new("/usr/bin/osascript")
        .args(["-e", script])
        .output()
        .map_err(|e| format!("osascript failed: {}", e))?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if err.contains("-1743") || err.to_ascii_lowercase().contains("not authorized") {
        return Err(
        "macOS refused: allow HyperDeck to control System Events in System Settings › Privacy & Security › Automation"
                .to_string(),
        );
    }
    Err(if err.is_empty() {
        "Dock preference update failed".to_string()
    } else {
        err
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_pinned_tiles_and_running_apps_with_finder_first() {
        let pinned = vec![
            RawPinnedTile {
                name: "Safari".into(),
                bundle_id: "com.apple.Safari".into(),
                path: "/System/Volumes/Preboot/Cryptexes/App/System/Applications/Safari.app".into(),
            },
            RawPinnedTile {
                name: "Warp".into(),
                bundle_id: "dev.warp.Warp-Stable".into(),
                path: "/Applications/Warp.app".into(),
            },
        ];
        let running = vec![
            RawRunningApp {
                pid: 10,
                name: "Finder".into(),
                bundle_id: "com.apple.finder".into(),
                path: "/System/Library/CoreServices/Finder.app".into(),
                active: false,
                hidden: false,
            },
            RawRunningApp {
                pid: 20,
                name: "Warp".into(),
                bundle_id: "dev.warp.Warp-Stable".into(),
                path: "/Applications/Warp.app".into(),
                active: true,
                hidden: false,
            },
            RawRunningApp {
                pid: 30,
                name: "Notes".into(),
                bundle_id: "com.apple.Notes".into(),
                path: "/System/Applications/Notes.app".into(),
                active: false,
                hidden: true,
            },
        ];

        let with_running = merge_dock_items(pinned.clone(), running.clone(), true);
        assert_eq!(with_running.len(), 4);
        assert_eq!(with_running[0].name, "Finder");
        assert!(with_running[0].pinned && with_running[0].running);
        assert_eq!(with_running[1].name, "Safari");
        assert!(with_running[1].pinned && !with_running[1].running);
        assert_eq!(with_running[2].name, "Warp");
        assert!(with_running[2].pinned && with_running[2].running && with_running[2].active);
        assert_eq!(with_running[3].name, "Notes");
        assert!(!with_running[3].pinned && with_running[3].running && with_running[3].hidden);

        let pinned_only = merge_dock_items(pinned, running, false);
        assert_eq!(pinned_only.len(), 3);
        assert!(pinned_only.iter().all(|i| i.pinned));
    }

    #[test]
    fn parse_bool_toggle_supports_explicit_and_flip() {
        assert!(parse_bool_toggle(Some("true"), Some(false)));
        assert!(!parse_bool_toggle(Some("false"), Some(true)));
        assert!(!parse_bool_toggle(None, Some(true)));
        assert!(parse_bool_toggle(None, Some(false)));
    }

    #[test]
    fn reads_dock_prefs_and_running_apps_live() {
        let prefs = read_prefs();
        assert!(prefs.is_some(), "expected DockPrefs from com.apple.dock");
        let running = read_running_apps();
        assert!(!running.is_empty(), "expected at least Finder in running GUI apps");
    }

    #[test]
    fn widget_flags_supports_app_dock_and_respects_gates() {
        use hyperdeck_core::config::{PageConfig, WidgetConfig};
        use serde_json::Value;

        let mut cfg = AgentConfig::default();
        assert_eq!(
            MacDock::widget_flags(&cfg),
            DockWidgetFlags {
                enabled: false,
                control: false,
                show_running: false,
                show_prefs: false,
            }
        );

        let mut w = WidgetConfig {
            id: "app-dock".into(),
            widget_type: "app-dock".into(),
            x: 0,
            y: 0,
            w: 12,
            h: 6,
            ..Default::default()
        };
        w.set_opt("control", Value::Bool(false));
        w.set_opt("showPrefs", Value::Bool(false));
        cfg.pages.push(PageConfig {
            id: "mac".into(),
            title: "Mac".into(),
            enabled: true,
            widgets: Some(vec![w]),
            ..Default::default()
        });
        assert_eq!(
            MacDock::widget_flags(&cfg),
            DockWidgetFlags {
                enabled: true,
                control: false,
                show_running: true,
                show_prefs: false,
            }
        );

        let w_mut = cfg.pages[0].widgets.as_mut().unwrap().get_mut(0).unwrap();
        w_mut.set_opt("control", Value::Bool(true));
        w_mut.set_opt("showDock", Value::Bool(false));
        assert!(!MacDock::widget_flags(&cfg).enabled);
    }
}

use axum::body::Body;
use axum::extract::{Extension, Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Map, Value};
use std::collections::HashMap;

use hyperdeck_adb::find_adb;
use hyperdeck_core::catalog::catalog_json;
use hyperdeck_core::config::{
    apply_note_edit, ConfigStore, MqttConfig, OpenClawConfig, SaveError, SlackConfig, CONFLICT_MSG,
};
use hyperdeck_core::helpers::shortcut_program_revision;
use hyperdeck_core::media_stores::{content_revision, ICON_MAX_BYTES, WALLPAPER_MAX_BYTES};
use hyperdeck_core::pairing::PairingCodes;
use hyperdeck_core::paths::{now_unix_ms, AppPaths, VERSION};
use hyperdeck_core::security::{local_macs, machine_name, network_addresses};
use hyperdeck_core::state::{PhoneSeen, WebViewDoctor};
use hyperdeck_extras::steam::SteamMonitor;

use crate::app_state::{AppState, ListenerKind, ListenerMeta};
use crate::assets;

pub async fn get_root() -> Response {
    assets::settings_html(&settings_boot())
}

/// What the Settings page needs before its first paint: the system (it picks the layout) and, on macOS, the
/// appearance and accent (the theme). The same values /api/info reports.
fn settings_boot() -> Value {
    #[cfg(target_os = "macos")]
    let macos_theme = serde_json::to_value(hyperdeck_macos::theme::read_macos_theme()).unwrap_or(Value::Null);
    #[cfg(not(target_os = "macos"))]
    let macos_theme = Value::Null;
    serde_json::json!({ "os": AppPaths::os_name(), "macosTheme": macos_theme })
}

pub async fn get_favicon() -> Response {
    assets::favicon_ico()
}

pub async fn get_logo() -> Response {
    assets::logo_svg()
}

pub async fn get_icon() -> Response {
    assets::icon_png()
}

pub async fn get_panel_root(uri: Uri) -> Response {
    assets::serve_panel_root(&uri)
}

pub async fn get_panel_file(Path(file): Path<String>) -> Response {
    assets::serve_panel_file(Some(&file))
}

pub async fn get_catalog() -> Response {
    let mut resp = Response::new(Body::from(catalog_json()));
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    resp
}

pub async fn get_latency(State(state): State<AppState>) -> Response {
    Json(state.timings.summary()).into_response()
}

pub async fn get_info(State(state): State<AppState>) -> Response {
    let cfg = state.cfg.get();
    let adb_connected = state.adb.connected();
    let phone_connected = state.presence.is_connected();
    let connected = adb_connected || phone_connected;
    let via = if adb_connected {
        Some("USB")
    } else if phone_connected {
        Some("Wi-Fi")
    } else {
        None
    };
    let adb_path = find_adb(cfg.adb_path.as_deref()).map(|p| p.to_string_lossy().to_string());
    let webview_problem = WebViewDoctor::diagnose_recent(&state.phones.all(), now_unix_ms());
    #[cfg(target_os = "macos")]
    let macos_theme = Some(hyperdeck_macos::theme::read_macos_theme());
    #[cfg(not(target_os = "macos"))]
    let macos_theme: Option<Value> = None;

    Json(serde_json::json!({
        "version": VERSION,
        "os": AppPaths::os_name(),
        "sensors": { "lhm": Value::Null },
        "configPath": state.paths.config_path.to_string_lossy(),
        "logPath": state.paths.log_path.to_string_lossy(),
        "adb": adb_path,
        "connected": connected,
        "via": via,
        "devices": state.adb.all_devices(),
        "appMissing": state.adb.missing_app(),
        "usbProblem": state.adb.usb_problem(),
        "webviewProblem": webview_problem,
        "bridgeRefused": state.clipboard_bridge.refused(),
        "macosTheme": macos_theme,
    }))
    .into_response()
}

pub async fn get_config(
    State(state): State<AppState>,
    Extension(meta): Extension<ListenerMeta>,
    headers: HeaderMap,
) -> Response {
    let settings = state.cfg.get();
    let device_id = headers
        .get("x-phonebox-device")
        .or_else(|| headers.get("x-hyperdeck-device"))
        .or_else(|| headers.get("x-deskbox-device"))
        .and_then(|v| v.to_str().ok());
    let auth = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok());
    let standby = meta.kind == ListenerKind::Usb
        && state
            .usb
            .matches_phone(settings.device_serial.as_deref(), auth);

    let wp_rev = state.wallpaper.revision();
    let public = settings.to_public(
        device_id,
        |s| {
            if let Some(up) = state.icons.revision(&s.id) {
                (Some(up), true)
            } else {
                (shortcut_program_revision(s), false)
            }
        },
        wp_rev,
        standby,
        Some(cfg!(target_os = "macos")),
    );

    Json(serde_json::json!({
        "version": state.cfg.version_text(),
        "config": public,
    }))
    .into_response()
}

pub async fn get_settings(
    State(state): State<AppState>,
    Extension(meta): Extension<ListenerMeta>,
    headers: HeaderMap,
) -> Response {
    let config = state.cfg.get();
    let mut val = serde_json::to_value(&config).unwrap_or_else(|_| Value::Object(Map::new()));
    let hstr = |k: &str| {
        headers
            .get(k)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
    };
    let desktop_settings_fetch = meta.kind == ListenerKind::Local
        && hstr("sec-fetch-site") == "same-origin"
        && hstr("sec-fetch-mode") == "cors"
        && hstr("sec-fetch-dest") == "empty";

    if let Some(root) = val.as_object_mut() {
        if meta.kind == ListenerKind::Local && !desktop_settings_fetch {
            if let Some(Value::Object(steam)) = root.get_mut("steam") {
                steam.remove("apiKey");
            }
        }
        MqttConfig::redact_json(root);
        SlackConfig::redact_json(root);
        OpenClawConfig::redact_json(root);
    }

    let body = serde_json::to_string_pretty(&val).unwrap_or_else(|_| "{}".to_string());
    let mut resp = Response::new(Body::from(body));
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    if let Ok(hv) = HeaderValue::from_str(&state.cfg.version_text()) {
        resp.headers_mut().insert("X-Config-Version", hv);
    }
    resp
}

pub async fn put_settings(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !ct.to_ascii_lowercase().starts_with("application/json") {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    let expected = headers
        .get("x-config-version")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<i64>().ok());

    if ConfigStore::lan_port_collides_with_local(&body, state.local_port as i32) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": format!("Wi-Fi port cannot be the same as the local port ({})", state.local_port)
            })),
        )
            .into_response();
    }
    if ConfigStore::lan_keys_shared(&body) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "The Wi-Fi key and the webhook key must be different: make a new key for one of them"
            })),
        )
            .into_response();
    }

    let effective_body = if let Ok(mut proposed) = hyperdeck_core::config::parse_config_jsonc(&body) {
        state.cfg.preserve_secrets(&mut proposed);
        let steam_id_trimmed = proposed
            .steam
            .steam_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        proposed.steam.steam_id = steam_id_trimmed.clone();
        if let Some(profile) = steam_id_trimmed {
            if profile.len() != 17 || !profile.bytes().all(|b| b.is_ascii_digit()) {
                if !proposed.steam.enabled || !SteamMonitor::widget_wanted(&proposed) {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({
                            "error": "Add a Steam widget to an enabled page and enable Steam before saving a profile URL"
                        })),
                    )
                        .into_response();
                }
                let Some(api_key) = proposed
                    .steam
                    .api_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({
                            "error": "Enter your Steam Web API key before saving a profile URL"
                        })),
                    )
                        .into_response();
                };
                match state.steam.resolve_account_id(&profile, api_key).await {
                    Ok(resolved) => {
                        proposed.steam.steam_id = Some(resolved);
                    }
                    Err(err) => {
                        let clean = err.replace(api_key, "[redacted]");
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(serde_json::json!({ "error": clean })),
                        )
                            .into_response();
                    }
                }
            }
        }
        serde_json::to_string_pretty(&proposed).unwrap_or(body)
    } else {
        body
    };

    let before_cfg = state.cfg.get();
    let save_res = {
        let _lock = state.icon_commit.lock().unwrap();
        state.cfg.save(&effective_body, expected)
    };

    match save_res {
        Ok(saved_ver) => {
            let current = state.cfg.get();
            let ids: Vec<&str> = current.shortcuts.iter().map(|s| s.id.as_str()).collect();
            state.icons.cleanup(ids);
            state.control_deck.stop_disabled_controls();
            state.photos.forget_cache();
            state.cameras.settings_saved();
            state.mqtt_conn.notify_config_changed();
            state.phone_mic.sync_config();
            if before_cfg.open_claw.enabled != current.open_claw.enabled
                || before_cfg.open_claw.auto_discover != current.open_claw.auto_discover
                || before_cfg.open_claw.gateway_url != current.open_claw.gateway_url
                || before_cfg.open_claw.token != current.open_claw.token
                || before_cfg.open_claw.password != current.open_claw.password
                || before_cfg.open_claw.sessions != current.open_claw.sessions
                || before_cfg.open_claw.phone_approvals != current.open_claw.phone_approvals
            {
                state.openclaw.reconnect();
            }
            state.adb.poke_reconcile();
            state.state_signal.poke();
            tracing::info!("settings saved");
            Json(serde_json::json!({ "version": saved_ver.to_string() })).into_response()
        }
        Err(SaveError::Conflict) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({ "error": CONFLICT_MSG })),
        )
            .into_response(),
        Err(SaveError::BadRequest(msg)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": msg })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
pub struct NoteQuery {
    pub text: Option<String>,
    pub version: Option<String>,
}

pub async fn post_widget_note(
    State(state): State<AppState>,
    Path((page_id, widget_id)): Path<(String, String)>,
    Query(q): Query<NoteQuery>,
) -> Response {
    let expected = q.version.as_deref().and_then(|s| s.trim().parse::<i64>().ok());
    let res = {
        let _lock = state.icon_commit.lock().unwrap();
        apply_note_edit(&state.cfg, &page_id, &widget_id, q.text.as_deref(), expected)
    };
    match res.status {
        200 => {
            state.state_signal.poke();
            Json(serde_json::json!({ "version": res.version })).into_response()
        }
        404 => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": res.error })),
        )
            .into_response(),
        409 => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({ "error": res.error })),
        )
            .into_response(),
        _ => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": res.error })),
        )
            .into_response(),
    }
}

pub async fn get_phones(State(state): State<AppState>) -> Response {
    let c = state.cfg.get();
    let seen_list = state.phones.all();
    let seen: HashMap<String, PhoneSeen> =
        seen_list.into_iter().map(|p| (p.id.clone(), p)).collect();
    let mut ids: Vec<String> = seen.keys().cloned().collect();
    for p in &c.phones {
        if !ids.contains(&p.id) {
            ids.push(p.id.clone());
        }
    }

    let mut rows: Vec<(i64, Value)> = ids
        .into_iter()
        .map(|id| {
            let s = seen.get(&id);
            let conf = c.phones.iter().find(|p| p.id == id);
            let sort_ts = s.map(|x| x.last_seen).unwrap_or(0);
            let row = serde_json::json!({
                "id": id,
                "model": s.map(|x| x.model.clone()),
                "lastSeen": s.map(|x| x.last_seen),
                "via": s.map(|x| x.via.clone()),
                "webView": s.and_then(|x| x.web_view.clone()),
                "viewport": s.and_then(|x| x.viewport.clone()),
                "webviewProblem": s.and_then(|x| WebViewDoctor::diagnose(x.web_view.as_deref(), Some(&x.model))),
                "name": conf.map(|x| x.name.clone()),
                "pages": conf.and_then(|x| x.pages.clone()),
            });
            (sort_ts, row)
        })
        .collect();
    rows.sort_by(|a, b| b.0.cmp(&a.0));
    let out: Vec<Value> = rows.into_iter().map(|(_, v)| v).collect();
    Json(out).into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PhoneBatteryQuery {
    pub level: i32,
    pub plugged: bool,
    pub temp: Option<f64>,
    pub source: Option<String>,
    pub usb: Option<String>,
    pub view_width: Option<i32>,
    pub view_height: Option<i32>,
}

pub async fn post_phone_battery(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<PhoneBatteryQuery>,
) -> Response {
    state.batteries.report(
        q.level,
        q.plugged,
        q.temp,
        q.source.as_deref(),
        q.usb.as_deref(),
    );
    if let Some(dev) = headers
        .get("x-phonebox-device")
        .or_else(|| headers.get("x-hyperdeck-device"))
        .or_else(|| headers.get("x-deskbox-device"))
        .and_then(|v| v.to_str().ok())
    {
        state.phones.set_viewport(dev, q.view_width, q.view_height);
    }
    StatusCode::OK.into_response()
}

pub async fn post_phone_open(State(state): State<AppState>) -> Response {
    state.adb.open_panel().await;
    StatusCode::OK.into_response()
}

#[derive(Deserialize)]
pub struct StateQuery {
    pub ev: Option<i64>,
}

pub fn build_state_value(state: &AppState, ev_since: Option<i64>) -> Value {
    let cfg = state.cfg.get();
    let pc = state.telemetry.pc_snapshot();
    let audio = state.telemetry.audio_snapshot();
    let ping = state.telemetry.ping_snapshot();
    let privacy = state.telemetry.privacy_snapshot();
    let events = ev_since
        .map(|since| state.push.since(since))
        .unwrap_or_default();
    let media = state.control_deck.effective_media(state.media.peek());
    let mut toggles = state
        .shortcuts
        .states(&cfg, &state.push, Some(&state.audio));
    let voice_snap = cfg.open_claw.enabled.then(|| state.openclaw_voice.status());
    let voice_active = voice_snap
        .as_ref()
        .and_then(|v| v["state"].as_str())
        .is_some_and(|s| s != "idle" && s != "error");
    for sc in &cfg.shortcuts {
        if sc.cmd == "builtin:phone-mic" {
            toggles
                .get_or_insert_with(HashMap::new)
                .insert(sc.id.clone(), state.phone_mic.enabled() && !state.phone_mic.is_muted());
        } else if sc.cmd == "builtin:openclaw-talk" {
            toggles
                .get_or_insert_with(HashMap::new)
                .insert(sc.id.clone(), voice_active);
        }
    }
    let cycles = state.shortcuts.cycle_states(&cfg);
    let obs_snap = state.obs.snapshot();
    let obs_val = if obs_snap.connected {
        serde_json::json!({
            "streaming": obs_snap.streaming,
            "recording": obs_snap.recording,
            "recordPaused": obs_snap.record_paused,
        })
    } else {
        Value::Null
    };

    serde_json::json!({
        "update": Value::Null,
        "ts": now_unix_ms(),
        "host": machine_name(),
        "os": AppPaths::os_name(),
        "cfgVersion": state.cfg.version_text(),
        "pushVersion": state.push.version(),
        "macLook": state.mac_look.snapshot(),
        "evSeq": state.push.seq(),
        "events": events,
        "pc": pc,
        "media": media,
        "audio": audio,
        "ping": ping,
        "rules": state.rule_engine.active(),
        "rulesPaused": state.rule_engine.paused_until(),
        "privacy": privacy,
        "obs": obs_val,
        "toggles": toggles,
        "cycles": cycles,
        "phoneMic": state.phone_mic.phone_state(),
        "openclaw": voice_snap.map(|v| serde_json::json!({
            "connected": state.openclaw.is_connected(),
            "voiceState": v["state"],
            "voiceMuted": v["muted"],
            "playbackTarget": v["playbackTarget"],
        })),
    })
}

pub async fn get_state(
    State(state): State<AppState>,
    Query(q): Query<StateQuery>,
) -> Response {
    Json(build_state_value(&state, q.ev)).into_response()
}

pub async fn get_pair(
    State(state): State<AppState>,
    Extension(meta): Extension<ListenerMeta>,
    headers: HeaderMap,
) -> Response {
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let auth = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok());
    if meta.kind != ListenerKind::Usb
        || !state.phone_allowed(meta, "GET", "/api/pair", origin, auth)
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let lan = state.cfg.get().lan;
    if !lan.enabled || state.active_lan_port.is_none() {
        return Json(serde_json::json!({
            "enabled": false,
            "pc": machine_name(),
        }))
        .into_response();
    }
    Json(serde_json::json!({
        "enabled": true,
        "pc": machine_name(),
        "port": state.lan_port_bound,
        "token": lan.token,
        "fingerprint": state.cert.fingerprint,
        "hosts": network_addresses(),
        "macs": local_macs(),
    }))
    .into_response()
}

pub async fn get_wake_macs() -> Response {
    Json(serde_json::json!({ "macs": local_macs() })).into_response()
}

pub async fn post_pair_start(State(state): State<AppState>) -> Response {
    let lan = state.cfg.get().lan;
    if !lan.enabled || state.active_lan_port.is_none() {
        return Json(serde_json::json!({
            "enabled": false,
            "configured": lan.enabled,
        }))
        .into_response();
    }
    let (code, expires_at, attempt) = state.pairing.start(now_unix_ms());
    let hosts = network_addresses();
    let fp = &state.cert.fingerprint;
    let pc = machine_name();
    let link = PairingCodes::link(&pc, fp, state.lan_port_bound as i32, &hosts, &code);
    let repo = state.cfg.get().updates.repo;
    let repo = repo.trim();
    let repo = if repo.is_empty() { "prabhat0206/HyperDeck" } else { repo };
    let apk = format!(
        "https://github.com/{}/releases/download/v{}/HyperDeck-{}.apk",
        repo, VERSION, VERSION
    );
    Json(serde_json::json!({
        "enabled": true,
        "pc": pc,
        "hosts": hosts,
        "port": state.lan_port_bound,
        "expiresAt": expires_at,
        "claims": state.pairing.claims(),
        "attempt": attempt,
        "check": PairingCodes::check(fp),
        "link": link,
        "qr": PairingCodes::svg(&link),
        "app": apk,
        "appQr": PairingCodes::svg(&apk),
    }))
    .into_response()
}

#[derive(Deserialize)]
pub struct PairCancelQuery {
    pub attempt: i64,
}

pub async fn post_pair_cancel(
    State(state): State<AppState>,
    Query(q): Query<PairCancelQuery>,
) -> Response {
    state.pairing.cancel(q.attempt);
    StatusCode::OK.into_response()
}

pub async fn get_pair_status(State(state): State<AppState>) -> Response {
    Json(serde_json::json!({ "claims": state.pairing.claims() })).into_response()
}

#[derive(Deserialize)]
struct PairClaimBody {
    code: Option<String>,
}

pub async fn post_pair_claim(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if !state.cfg.get().lan.enabled || state.active_lan_port.is_none() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(bytes) = read_bounded_body(body, 1024).await else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let parsed: Option<PairClaimBody> = serde_json::from_slice(&bytes).ok();
    let code = parsed.and_then(|p| p.code);
    let lan = state.cfg.get().lan;
    if !lan.enabled || !state.pairing.claim(code.as_deref(), now_unix_ms()) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let model = headers
        .get("x-phonebox-model")
        .or_else(|| headers.get("x-hyperdeck-model"))
        .or_else(|| headers.get("x-deskbox-model"))
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    tracing::info!("phone paired over Wi-Fi ({})", model);
    Json(serde_json::json!({
        "enabled": true,
        "pc": machine_name(),
        "port": state.lan_port_bound,
        "token": lan.token,
        "fingerprint": state.cert.fingerprint,
        "hosts": network_addresses(),
        "macs": local_macs(),
    }))
    .into_response()
}

pub async fn get_lan(State(state): State<AppState>) -> Response {
    let lan = state.cfg.get().lan;
    let active = state.active_lan_port.is_some();
    let bound = state.lan_port_bound as i32;
    let restart_needed = if state.lan_port_problem.is_some() {
        lan.enabled && lan.port != bound
    } else {
        lan.enabled != active || (active && lan.port != bound)
    };
    Json(serde_json::json!({
        "configured": lan.enabled,
        "active": active,
        "port": state.lan_port_bound,
        "restartNeeded": restart_needed,
        "portProblem": state.lan_port_problem,
        "hosts": network_addresses(),
        "fingerprint": if active { Some(state.cert.fingerprint.clone()) } else { None },
    }))
    .into_response()
}

fn pinned_update_status(state: &AppState, include_android: bool) -> Value {
    let app_version = if include_android {
        state.presence.android_version()
    } else {
        None
    };
    serde_json::json!({
        "agentVersion": VERSION,
        "appVersion": app_version,
        "latest": VERSION,
        "releaseUrl": Value::Null,
        "agentUpdate": false,
        "appUpdate": false,
        "lastCheck": Value::Null,
        "state": "idle",
        "error": Value::Null,
    })
}

pub async fn get_update(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let platform = headers
        .get("x-phonebox-platform")
        .or_else(|| headers.get("x-hyperdeck-platform"))
        .or_else(|| headers.get("x-deskbox-platform"))
        .and_then(|v| v.to_str().ok());
    let model = headers
        .get("x-phonebox-model")
        .or_else(|| headers.get("x-hyperdeck-model"))
        .or_else(|| headers.get("x-deskbox-model"))
        .and_then(|v| v.to_str().ok());
    let include_android = !hyperdeck_core::security::is_ios_app(platform, model);
    Json(serde_json::json!({
        "status": pinned_update_status(&state, include_android),
        "auto": false,
        "installed": false,
    }))
    .into_response()
}

pub async fn post_update_check(State(state): State<AppState>) -> Response {
    Json(pinned_update_status(&state, true)).into_response()
}

pub async fn post_update_apply() -> Response {
    StatusCode::ACCEPTED.into_response()
}

pub async fn post_phone_install(State(state): State<AppState>) -> Response {
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(p) = std::env::var("HYPERDECK_APK_PATH") {
        let p = p.trim();
        if !p.is_empty() {
            candidates.push(std::path::PathBuf::from(p));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("HyperDeck.apk"));
            candidates.push(dir.join("../Resources/HyperDeck.apk"));
        }
    }
    candidates.push(std::path::PathBuf::from(
        "apps/hyperdeck-mobile/src-tauri/gen/android/app/build/outputs/apk/universal/release/app-universal-release.apk",
    ));
    candidates.push(std::path::PathBuf::from(
        "apps/hyperdeck-mobile/src-tauri/gen/android/app/build/outputs/apk/universal/debug/app-universal-debug.apk",
    ));

    let cached_apk = state.paths.local_dir.join("cache").join(format!("HyperDeck-{}.apk", VERSION));
    let local_apk = candidates.into_iter().find(|p| p.is_file());
    let apk_path = if let Some(path) = local_apk {
        path
    } else if cached_apk.is_file() {
        cached_apk
    } else {
        let repo = state.cfg.get().updates.repo;
        let repo = repo.trim();
        let repo = if repo.is_empty() { "prabhat0206/HyperDeck" } else { repo };
        let url = format!(
            "https://github.com/{}/releases/download/v{}/HyperDeck-{}.apk",
            repo, VERSION, VERSION
        );
        let dl_client = match reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::limited(5))
            .timeout(std::time::Duration::from_secs(120))
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({ "error": format!("HTTP client error: {}", e) })),
                )
                    .into_response();
            }
        };
        match dl_client.get(&url).send().await {
            Ok(resp) if resp.status().is_success() => match resp.bytes().await {
                Ok(bytes) => {
                    if let Some(parent) = cached_apk.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    if let Err(e) = std::fs::write(&cached_apk, &bytes) {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(serde_json::json!({ "error": format!("Failed to save downloaded APK: {}", e) })),
                        )
                            .into_response();
                    }
                    cached_apk
                }
                Err(e) => {
                    return (
                        StatusCode::BAD_GATEWAY,
                        Json(serde_json::json!({ "error": format!("Failed to read APK download: {}", e) })),
                    )
                        .into_response();
                }
            },
            Ok(resp) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "error": format!("HyperDeck APK not found locally or at {} (HTTP {})", url, resp.status())
                    })),
                )
                    .into_response();
            }
            Err(e) => {
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(serde_json::json!({ "error": format!("Could not download HyperDeck APK: {}", e) })),
                )
                    .into_response();
            }
        }
    };

    match state.adb.install_apk(&apk_path).await {
        Ok(n) => Json(serde_json::json!({ "ok": true, "installed": n })).into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": err })),
        )
            .into_response(),
    }
}

pub async fn post_restart(State(state): State<AppState>) -> Response {
    state.request_shutdown(true);
    StatusCode::OK.into_response()
}

#[derive(Deserialize)]
pub struct WallpaperQuery {
    pub v: Option<String>,
}

pub async fn get_wallpaper(
    State(state): State<AppState>,
    Query(q): Query<WallpaperQuery>,
) -> Response {
    let Some((bytes, mime)) = state.wallpaper.read() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let rev = content_revision(&bytes).to_string();
    let cc = if q.v.as_deref() == Some(rev.as_str()) {
        "private, max-age=31536000, immutable"
    } else {
        "no-store"
    };
    let mut resp = Response::new(Body::from(bytes));
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static(cc));
    resp.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp
}

/// The Mac's desktop picture, for the panel's "Mac desktop" background (`?v=` its revision, from the state frame).
pub async fn get_mac_wallpaper(
    State(state): State<AppState>,
    Query(q): Query<WallpaperQuery>,
) -> Response {
    let Some((bytes, rev)) = state.mac_look.wallpaper() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let cc = if q.v.as_deref() == Some(rev.as_str()) {
        "private, max-age=31536000, immutable"
    } else {
        "no-store"
    };
    let mut resp = Response::new(Body::from(bytes.as_ref().clone()));
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg"));
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static(cc));
    resp.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp
}

pub async fn post_settings_wallpaper(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let ver = headers
        .get("x-config-version")
        .and_then(|v| v.to_str().ok());
    if state.cfg.version_conflict(ver) {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({ "error": CONFLICT_MSG })),
        )
            .into_response();
    }
    let bytes = read_bounded_body(body, WALLPAPER_MAX_BYTES).await;
    let _lock = state.icon_commit.lock().unwrap();
    if state.cfg.version_conflict(ver) {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({ "error": CONFLICT_MSG })),
        )
            .into_response();
    }
    let before = state.wallpaper.revision();
    if let Err(err) = state.wallpaper.save(bytes.as_deref()) {
        if state.wallpaper.revision() == before {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": err })),
            )
                .into_response();
        }
        state.cfg.touch();
        state.state_signal.poke();
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({ "error": err, "version": state.cfg.version_text() })),
        )
            .into_response();
    }
    state.cfg.touch();
    state.state_signal.poke();
    Json(serde_json::json!({ "version": state.cfg.version_text() })).into_response()
}

pub async fn delete_settings_wallpaper(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    let ver = headers
        .get("x-config-version")
        .and_then(|v| v.to_str().ok());
    let _lock = state.icon_commit.lock().unwrap();
    if state.cfg.version_conflict(ver) {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({ "error": CONFLICT_MSG })),
        )
            .into_response();
    }
    let res = state.wallpaper.remove();
    state.cfg.touch();
    state.state_signal.poke();
    match res {
        Ok(()) => Json(serde_json::json!({ "version": state.cfg.version_text() })).into_response(),
        Err(err) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({ "error": err, "version": state.cfg.version_text() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
pub struct ShortcutIconQuery {
    pub id: String,
    pub upload: Option<bool>,
}

pub async fn get_shortcut_icon(
    State(state): State<AppState>,
    Query(q): Query<ShortcutIconQuery>,
) -> Response {
    let cfg = state.cfg.get();
    let Some(sc) = cfg.shortcuts.into_iter().find(|s| s.id == q.id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let icons = state.icons.clone();
    let upload_only = q.upload == Some(true);
    let found = tokio::task::spawn_blocking(move || {
        hyperdeck_macos::shortcuts::shortcut_icon_bytes(&sc, &icons, upload_only)
    })
    .await
    .ok()
    .flatten();
    let Some((bytes, mime)) = found else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mut resp = Response::new(Body::from(bytes));
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    resp.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'; sandbox"),
    );
    resp.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp
}

#[derive(Deserialize)]
pub struct ShortcutIdQuery {
    pub id: String,
}

pub async fn post_settings_shortcut_icon(
    State(state): State<AppState>,
    Query(q): Query<ShortcutIdQuery>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if !state.cfg.get().shortcuts.iter().any(|s| s.id == q.id) {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "Unknown shortcut (save it once first)" })),
        )
            .into_response();
    }
    let ver = headers
        .get("x-config-version")
        .and_then(|v| v.to_str().ok());
    if state.cfg.version_conflict(ver) {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({ "error": CONFLICT_MSG })),
        )
            .into_response();
    }
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let bytes = read_bounded_body(body, ICON_MAX_BYTES).await;

    let _lock = state.icon_commit.lock().unwrap();
    if state.cfg.version_conflict(ver) {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({ "error": CONFLICT_MSG })),
        )
            .into_response();
    }
    let current = state.cfg.get();
    if !current.shortcuts.iter().any(|s| s.id == q.id) {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "Unknown shortcut (save it once first)" })),
        )
            .into_response();
    }
    if let Err(err) = state.icons.save(&q.id, ct.as_deref(), bytes.as_deref()) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": err })),
        )
            .into_response();
    }
    state.cfg.touch();
    state.state_signal.poke();
    Json(serde_json::json!({ "version": state.cfg.version_text() })).into_response()
}

pub async fn delete_settings_shortcut_icon(
    State(state): State<AppState>,
    Query(q): Query<ShortcutIdQuery>,
    headers: HeaderMap,
) -> Response {
    let ver = headers
        .get("x-config-version")
        .and_then(|v| v.to_str().ok());
    let _lock = state.icon_commit.lock().unwrap();
    if !state.cfg.get().shortcuts.iter().any(|s| s.id == q.id) {
        return StatusCode::NOT_FOUND.into_response();
    }
    if state.cfg.version_conflict(ver) {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({ "error": CONFLICT_MSG })),
        )
            .into_response();
    }
    state.icons.remove(&q.id);
    state.cfg.touch();
    state.state_signal.poke();
    Json(serde_json::json!({ "version": state.cfg.version_text() })).into_response()
}

pub async fn read_bounded_body(body: Body, max_bytes: usize) -> Option<Vec<u8>> {
    let mut stream = body.into_data_stream();
    let mut buf = Vec::new();
    while let Some(chunk) = stream.next().await {
        let Ok(bytes) = chunk else {
            return None;
        };
        if buf.len() + bytes.len() > max_bytes {
            return None;
        }
        buf.extend_from_slice(&bytes);
    }
    Some(buf)
}

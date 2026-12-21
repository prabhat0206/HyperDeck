use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};

use axum::body::Bytes;
use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use hyperdeck_core::config::{AgentConfig, normalize_hex_color};
use hyperdeck_core::paths::now_unix_ms;
use hyperdeck_extras::smart_lights::{LightCommand, MusicSyncPatch, SmartLightError};
use serde::Deserialize;
use serde_json::json;

use crate::app_state::{AppState, ListenerKind, ListenerMeta};

const REMOTE_CMD_PER_SECOND: usize = 30;

fn remote_rate_gate() -> &'static Mutex<HashMap<String, VecDeque<i64>>> {
    static GATE: OnceLock<Mutex<HashMap<String, VecDeque<i64>>>> = OnceLock::new();
    GATE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn take_remote_command_slot(light_id: &str) -> bool {
    let now = now_unix_ms();
    let mut map = remote_rate_gate().lock().unwrap();
    if map.len() > 64 {
        map.retain(|_, q| q.back().is_some_and(|&t| now - t < 1000));
    }
    let q = map.entry(light_id.to_string()).or_default();
    while q.front().is_some_and(|&t| now - t >= 1000) {
        q.pop_front();
    }
    if q.len() >= REMOTE_CMD_PER_SECOND {
        return false;
    }
    q.push_back(now);
    true
}

fn remote_control_allowed(cfg: &AgentConfig, light_id: Option<&str>) -> bool {
    if !cfg.smart_devices.enabled {
        return false;
    }
    cfg.widgets(true).into_iter().any(|w| {
        if w.widget_type != "smart-light" || w.opt_bool("control") != Some(true) {
            return false;
        }
        match light_id {
            None => true,
            Some(target) => match w.opt_str("lightId").map(str::trim).filter(|s| !s.is_empty()) {
                None => true,
                Some(bound) => bound == target,
            },
        }
    })
}

fn map_error(err: SmartLightError) -> Response {
    let status = match &err {
        SmartLightError::Disabled => StatusCode::FORBIDDEN,
        SmartLightError::NotFound(_) => StatusCode::NOT_FOUND,
        SmartLightError::InvalidCommand(_) => StatusCode::BAD_REQUEST,
        SmartLightError::Ble(_) => StatusCode::BAD_GATEWAY,
        SmartLightError::Audio(_) => StatusCode::CONFLICT,
    };
    (status, Json(json!({ "ok": false, "error": err.to_string() }))).into_response()
}

pub async fn get_audio_status(State(state): State<AppState>) -> Response {
    let audio = state.smart_lights.audio_status().await;
    Json(audio).into_response()
}

#[derive(Deserialize)]
pub struct StatusQuery {
    pub init: Option<String>,
}

pub async fn get_status(
    State(state): State<AppState>,
    Query(q): Query<StatusQuery>,
) -> Response {
    let init = q
        .init
        .as_deref()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let adapter = state.smart_lights.adapter_status(init).await;
    Json(json!({
        "enabled": state.smart_lights.is_enabled(),
        "adapter": adapter,
        "lights": state.smart_lights.list_lights(),
    }))
    .into_response()
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ScanRequest {
    pub timeout_sec: Option<f64>,
    pub include_all: Option<bool>,
}

pub async fn post_scan(
    State(state): State<AppState>,
    body: Option<Json<ScanRequest>>,
) -> Response {
    let req = body.map(|Json(r)| r).unwrap_or_default();
    let timeout = req.timeout_sec.unwrap_or(5.0);
    let include_all = req.include_all.unwrap_or(false);
    match state.smart_lights.scan(timeout, include_all).await {
        Ok(devices) => {
            let adapter = state.smart_lights.adapter_status(false).await;
            Json(json!({
                "ok": true,
                "devices": devices,
                "adapter": adapter,
            }))
            .into_response()
        }
        Err(err) => map_error(err),
    }
}

pub async fn get_lights(
    State(state): State<AppState>,
    Extension(meta): Extension<ListenerMeta>,
) -> Response {
    let cfg = state.cfg.get();
    let control = if meta.kind == ListenerKind::Local {
        cfg.smart_devices.enabled
    } else {
        remote_control_allowed(&cfg, None)
    };
    Json(json!({
        "enabled": cfg.smart_devices.enabled,
        "control": control,
        "lights": state.smart_lights.list_lights(),
    }))
    .into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModesQuery {
    pub family: Option<String>,
    pub light_id: Option<String>,
}

pub async fn get_modes(
    State(state): State<AppState>,
    Query(q): Query<ModesQuery>,
) -> Response {
    let catalog = state
        .smart_lights
        .modes_for_family(q.family.as_deref(), q.light_id.as_deref());
    Json(catalog).into_response()
}

pub async fn post_connect(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    match state.smart_lights.connect(&id).await {
        Ok(light) => Json(json!({ "ok": true, "light": light })).into_response(),
        Err(err) => map_error(err),
    }
}

pub async fn post_disconnect(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    match state.smart_lights.disconnect(&id).await {
        Ok(light) => Json(json!({ "ok": true, "light": light })).into_response(),
        Err(err) => map_error(err),
    }
}

fn parse_bool_param(q: &HashMap<String, String>, key: &str) -> Result<bool, SmartLightError> {
    let raw = q
        .get(key)
        .map(String::as_str)
        .ok_or_else(|| SmartLightError::InvalidCommand(format!("Missing '{key}' parameter")))?;
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => Ok(true),
        "0" | "false" | "off" | "no" => Ok(false),
        _ => Err(SmartLightError::InvalidCommand(format!(
            "Invalid boolean '{key}': {raw}"
        ))),
    }
}

fn parse_u8_param(q: &HashMap<String, String>, key: &str) -> Result<u8, SmartLightError> {
    let raw = q
        .get(key)
        .map(String::as_str)
        .ok_or_else(|| SmartLightError::InvalidCommand(format!("Missing '{key}' parameter")))?;
    raw.trim()
        .parse::<u8>()
        .map_err(|_| SmartLightError::InvalidCommand(format!("Invalid u8 '{key}': {raw}")))
}

fn parse_u16_param(q: &HashMap<String, String>, key: &str) -> Result<u16, SmartLightError> {
    let raw = q
        .get(key)
        .map(String::as_str)
        .ok_or_else(|| SmartLightError::InvalidCommand(format!("Missing '{key}' parameter")))?;
    raw.trim()
        .parse::<u16>()
        .map_err(|_| SmartLightError::InvalidCommand(format!("Invalid u16 '{key}': {raw}")))
}

fn parse_music_sync_patch(q: &HashMap<String, String>) -> Result<MusicSyncPatch, SmartLightError> {
    let mut patch = MusicSyncPatch::default();
    if let Some(m) = q.get("mode").or_else(|| q.get("style")) {
        let trimmed = m.trim();
        if !trimmed.is_empty() {
            patch.mode = Some(trimmed.to_string());
        }
    }
    if let Some(c) = q.get("primaryColor") {
        let norm = normalize_hex_color(c).ok_or_else(|| {
            SmartLightError::InvalidCommand(format!("Invalid hex color 'primaryColor': {c}"))
        })?;
        patch.primary_color = Some(norm);
    }
    if let Some(raw_pal) = q.get("palette") {
        let mut cols = Vec::new();
        for item in raw_pal.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let norm = normalize_hex_color(item).ok_or_else(|| {
                SmartLightError::InvalidCommand(format!("Invalid hex color in 'palette': {item}"))
            })?;
            cols.push(norm);
        }
        if !cols.is_empty() {
            patch.palette = Some(cols);
        }
    }
    if q.contains_key("floorBrightness") {
        patch.floor_brightness = Some(parse_u8_param(q, "floorBrightness")?);
    }
    if q.contains_key("maxBrightness") {
        patch.max_brightness = Some(parse_u8_param(q, "maxBrightness")?);
    }
    if q.contains_key("sensitivity") {
        patch.sensitivity = Some(parse_u8_param(q, "sensitivity")?);
    }
    if q.contains_key("smoothing") {
        patch.smoothing = Some(parse_u8_param(q, "smoothing")?);
    }
    if q.contains_key("beatPunch") {
        patch.beat_punch = Some(parse_u8_param(q, "beatPunch")?);
    }
    if q.contains_key("effectMode") {
        patch.effect_mode = Some(parse_u8_param(q, "effectMode")?);
    }
    if q.contains_key("delayMs") {
        patch.delay_ms = Some(parse_u16_param(q, "delayMs")?);
    }
    if q.contains_key("autoDelay") {
        patch.auto_delay = Some(parse_bool_param(q, "autoDelay")?);
    }
    if q.contains_key("autoPauseSilence") {
        patch.auto_pause_silence = Some(parse_bool_param(q, "autoPauseSilence")?);
    }
    if let Some(app) = q.get("appFilter") {
        patch.app_filter = Some(app.trim().to_string());
    }
    Ok(patch)
}

fn command_from_query(q: &HashMap<String, String>) -> Result<LightCommand, SmartLightError> {
    let action = q
        .get("action")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| SmartLightError::InvalidCommand("Missing command payload".to_string()))?;
    match action {
        "power" => Ok(LightCommand::Power {
            on: parse_bool_param(q, "on")?,
        }),
        "toggle" => Ok(LightCommand::Toggle),
        "color" => Ok(LightCommand::Color {
            r: parse_u8_param(q, "r")?,
            g: parse_u8_param(q, "g")?,
            b: parse_u8_param(q, "b")?,
            w: if q.contains_key("w") {
                parse_u8_param(q, "w")?
            } else {
                0xFF
            },
        }),
        "brightness" => Ok(LightCommand::Brightness {
            value: parse_u8_param(q, "value")?,
        }),
        "white" => Ok(LightCommand::White {
            warm: parse_u8_param(q, "warm")?,
            cool: parse_u8_param(q, "cool")?,
        }),
        "mode" => Ok(LightCommand::Mode {
            mode: parse_u8_param(q, "mode")?,
        }),
        "speed" => Ok(LightCommand::Speed {
            value: parse_u8_param(q, "value")?,
        }),
        "direction" => Ok(LightCommand::Direction {
            reverse: parse_bool_param(q, "reverse")?,
        }),
        "playPause" => Ok(LightCommand::PlayPause {
            playing: parse_bool_param(q, "playing")?,
        }),
        "micMode" => Ok(LightCommand::MicMode {
            mode: parse_u8_param(q, "mode")?,
        }),
        "micSensitivity" => Ok(LightCommand::MicSensitivity {
            value: parse_u8_param(q, "value")?,
        }),
        "spi" => Ok(LightCommand::Spi {
            pixels: parse_u16_param(q, "pixels")?,
            order: parse_u8_param(q, "order")?,
            chip: parse_u8_param(q, "chip")?,
        }),
        "musicSyncStart" => Ok(LightCommand::MusicSyncStart {
            patch: parse_music_sync_patch(q)?,
        }),
        "musicSyncStop" => Ok(LightCommand::MusicSyncStop),
        "musicSyncConfig" => Ok(LightCommand::MusicSyncConfig {
            patch: parse_music_sync_patch(q)?,
        }),
        other => Err(SmartLightError::InvalidCommand(format!(
            "Unknown light action: {other}"
        ))),
    }
}

pub async fn post_command(
    State(state): State<AppState>,
    Extension(meta): Extension<ListenerMeta>,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let cmd = if !body.is_empty() {
        match serde_json::from_slice::<LightCommand>(&body) {
            Ok(c) => c,
            Err(err) => {
                return map_error(SmartLightError::InvalidCommand(format!(
                    "Invalid light command JSON: {err}"
                )));
            }
        }
    } else {
        match command_from_query(&query) {
            Ok(c) => c,
            Err(err) => return map_error(err),
        }
    };

    let cfg = state.cfg.get();
    if !cfg.smart_devices.enabled {
        return map_error(SmartLightError::Disabled);
    }
    if !state.smart_lights.has_light(&id) {
        return map_error(SmartLightError::NotFound(id));
    }
    if meta.kind != ListenerKind::Local {
        if !remote_control_allowed(&cfg, Some(&id)) {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({
                    "ok": false,
                    "error": "Enable control on a Smart Light widget in Settings before controlling lights from the panel"
                })),
            )
                .into_response();
        }
        if !take_remote_command_slot(&id) {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({
                    "ok": false,
                    "error": "Too many light commands; slow down slightly"
                })),
            )
                .into_response();
        }
    }

    match state.smart_lights.send_command(&id, cmd).await {
        Ok(light) => Json(json!({ "ok": true, "light": light })).into_response(),
        Err(err) => map_error(err),
    }
}

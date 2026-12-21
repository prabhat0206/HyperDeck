use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};

use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use hyperdeck_core::config::AgentConfig;
use hyperdeck_core::paths::now_unix_ms;
use hyperdeck_extras::smart_lights::{LightCommand, SmartLightError};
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
    };
    (status, Json(json!({ "ok": false, "error": err.to_string() }))).into_response()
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

pub async fn post_command(
    State(state): State<AppState>,
    Extension(meta): Extension<ListenerMeta>,
    Path(id): Path<String>,
    Json(cmd): Json<LightCommand>,
) -> Response {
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

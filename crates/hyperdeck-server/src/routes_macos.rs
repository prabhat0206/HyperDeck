use axum::body::Body;
use axum::extract::ws::{Message, WebSocket};
use axum::extract::{Path, Query, State, WebSocketUpgrade};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use hyperdeck_core::config::Shortcut;
use hyperdeck_core::helpers::{check_shortcut_value, ValueRateGate};
use hyperdeck_core::traits::KillResult;
use hyperdeck_integrations::openclaw_voice::VoiceStartOptions;
use hyperdeck_macos::dictation::DictationTarget;
use hyperdeck_macos::dock::MacDock;
use hyperdeck_macos::input::{MacMouse, TrackpadHandler, TrackpadPayload};
use hyperdeck_macos::shortcuts::hint_or_generic_error;
use serde::Deserialize;

use crate::app_state::AppState;
use crate::routes_core::read_bounded_body;

#[derive(Deserialize)]
pub struct ProcsQuery {
    pub top: Option<usize>,
}

pub async fn get_procs(State(state): State<AppState>, Query(q): Query<ProcsQuery>) -> Response {
    let top = q.top.unwrap_or(40).clamp(1, 200);
    let all = state.procs.snapshot();
    let total: usize = all.iter().map(|g| g.count).sum();
    let group_count = all.len();
    let groups: Vec<_> = all.into_iter().take(top).collect();
    Json(serde_json::json!({
        "total": total,
        "groupCount": group_count,
        "groups": groups,
    }))
    .into_response()
}

#[derive(Deserialize)]
pub struct NameQuery {
    pub name: String,
}

pub async fn get_procs_icon(State(state): State<AppState>, Query(q): Query<NameQuery>) -> Response {
    let procs = state.procs.clone();
    let name = q.name;
    let png = tokio::task::spawn_blocking(move || procs.icon(&name))
        .await
        .ok()
        .flatten();
    let Some(bytes) = png else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mut resp = Response::new(Body::from(bytes));
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("image/png"));
    resp
}

pub async fn get_procs_detail(
    State(state): State<AppState>,
    Query(q): Query<NameQuery>,
) -> Response {
    let procs = state.procs.clone();
    let name = q.name;
    let detail = tokio::task::spawn_blocking(move || procs.detail(&name))
        .await
        .unwrap_or_else(|_| hyperdeck_core::traits::ProcDetail {
            name: String::new(),
            title: String::new(),
            locked: true,
            instances: Vec::new(),
        });
    Json(detail).into_response()
}

#[derive(Deserialize)]
pub struct KillQuery {
    pub name: Option<String>,
    pub pid: Option<i32>,
}

pub async fn post_procs_kill(State(state): State<AppState>, Query(q): Query<KillQuery>) -> Response {
    if !state.cfg.get().allow_kill() {
        return (
            StatusCode::FORBIDDEN,
            Json(KillResult {
                killed: 0,
                failed: 0,
                error: Some("Terminating processes is disabled in the settings".to_string()),
            }),
        )
            .into_response();
    }
    let procs = state.procs.clone();
    let res = tokio::task::spawn_blocking(move || {
        if let Some(pid) = q.pid {
            procs.kill_pid(pid)
        } else {
            procs.kill_by_name(q.name.as_deref().unwrap_or(""))
        }
    })
    .await
    .unwrap_or(KillResult {
        killed: 0,
        failed: 1,
        error: Some("process termination task failed".to_string()),
    });
    if res.killed > 0 {
        Json(res).into_response()
    } else {
        (StatusCode::CONFLICT, Json(res)).into_response()
    }
}

pub async fn get_apps(State(state): State<AppState>) -> Response {
    let can_open = state.apps.open_allowed();
    let apps_catalog = state.apps.clone();
    let apps = tokio::task::spawn_blocking(move || apps_catalog.list(true))
        .await
        .unwrap_or_default();
    Json(serde_json::json!({
        "supported": true,
        "canOpen": can_open,
        "apps": apps,
    }))
    .into_response()
}

#[derive(Deserialize)]
pub struct AppIdQuery {
    pub id: String,
}

pub async fn get_apps_icon(State(state): State<AppState>, Query(q): Query<AppIdQuery>) -> Response {
    let Some(bytes) = state.apps.icon_async(&q.id).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mut resp = Response::new(Body::from(bytes));
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("image/png"));
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=86400"),
    );
    resp
}

pub async fn post_apps_open(State(state): State<AppState>, Query(q): Query<AppIdQuery>) -> Response {
    let apps = state.apps.clone();
    let res = tokio::task::spawn_blocking(move || apps.open(&q.id))
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
    match res {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(error) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": error })),
        )
            .into_response(),
    }
}

pub async fn get_dock(State(state): State<AppState>) -> Response {
    let cfg = state.cfg.get();
    let apps = state.apps.clone();
    let snap = tokio::task::spawn_blocking(move || MacDock::snapshot(&cfg, &apps))
        .await
        .unwrap_or_else(|_| hyperdeck_macos::dock::DockSnapshot {
            supported: true,
            control: false,
            prefs: None,
            items: Vec::new(),
        });
    Json(snap).into_response()
}

#[derive(Deserialize)]
pub struct DockActionQuery {
    pub id: Option<String>,
    pub pid: Option<i32>,
    pub value: Option<String>,
}

pub async fn post_dock_action(
    State(state): State<AppState>,
    Path(action): Path<String>,
    Query(q): Query<DockActionQuery>,
) -> Response {
    let cfg = state.cfg.get();
    let apps = state.apps.clone();
    let res = tokio::task::spawn_blocking(move || {
        MacDock::act(
            &cfg,
            &apps,
            &action,
            q.id.as_deref(),
            q.pid,
            q.value.as_deref(),
        )
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()));
    match res {
        Ok(()) => {
            let cfg2 = state.cfg.get();
            let apps2 = state.apps.clone();
            let snap = tokio::task::spawn_blocking(move || MacDock::snapshot(&cfg2, &apps2))
                .await
                .ok();
            Json(serde_json::json!({ "ok": true, "snapshot": snap })).into_response()
        }
        Err(error) => {
            let status = if error.contains("Turn on")
                || error.contains("Add an Application dock")
                || error.contains("Add a Mac Dock")
            {
                StatusCode::FORBIDDEN
            } else {
                StatusCode::BAD_REQUEST
            };
            (status, Json(serde_json::json!({ "ok": false, "error": error }))).into_response()
        }
    }
}

#[derive(Deserialize)]
pub struct VolumeQuery {
    pub level: Option<i32>,
    pub op: Option<String>,
}

pub async fn post_volume(State(state): State<AppState>, Query(q): Query<VolumeQuery>) -> Response {
    let audio = state.audio.clone();
    let (ok, cur) = tokio::task::spawn_blocking(move || {
        let ok = match q.op.as_deref() {
            Some("mute") => audio.toggle_mute(),
            Some("up") => audio.step(5),
            Some("down") => audio.step(-5),
            _ => match q.level {
                Some(l) => audio.set_volume(l),
                None => false,
            },
        };
        let cur = if ok { audio.current() } else { None };
        (ok, cur)
    })
    .await
    .unwrap_or((false, None));

    if ok {
        state.state_signal.poke();
        Json(cur).into_response()
    } else {
        StatusCode::BAD_REQUEST.into_response()
    }
}

#[derive(Deserialize)]
pub struct RunShortcutQuery {
    pub hold: Option<bool>,
    pub value: Option<String>,
}

pub async fn post_run_shortcut(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<RunShortcutQuery>,
) -> Response {
    let cfg = state.cfg.get();
    let hold = q.hold == Some(true);
    let mut checked_val: Option<String> = None;

    if let Some(ref raw_val) = q.value {
        if let Some(sc) = cfg.shortcuts.iter().find(|s| s.id == id) {
            if hold {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({ "error": "A long press takes no value." })),
                )
                    .into_response();
            }
            match check_shortcut_value(sc, Some(raw_val)) {
                Ok(v) => checked_val = Some(v),
                Err(msg) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({ "error": msg })),
                    )
                        .into_response();
                }
            }
            if !state.value_rate_gate.try_take(&id) {
                return (
                    StatusCode::TOO_MANY_REQUESTS,
                    Json(serde_json::json!({
                        "error": format!("At most {} values a second for one shortcut.", ValueRateGate::PER_SECOND)
                    })),
                )
                    .into_response();
            }
        }
    }

    if let Some(sc) = cfg.shortcuts.iter().find(|s| s.id == id) {
        if sc.cmd == "builtin:phone-mic" {
            let arg = sc.args.as_deref().unwrap_or("").trim().to_ascii_lowercase();
            match arg.as_str() {
                "mute" => state.phone_mic.set_muted(true),
                "unmute" => state.phone_mic.set_muted(false),
                _ => {
                    state.phone_mic.toggle();
                }
            }
            state.state_signal.poke();
            return StatusCode::OK.into_response();
        }
        if sc.cmd == "builtin:openclaw-talk" {
            let arg = sc.args.as_deref().unwrap_or("").trim().to_ascii_lowercase();
            let cur_state = state.openclaw_voice.status()["state"]
                .as_str()
                .unwrap_or("idle")
                .to_string();
            let res = match arg.as_str() {
                "start" => state.openclaw_voice.start_session(VoiceStartOptions::default()).await,
                "stop" => state.openclaw_voice.stop_session(Some("detach")).await,
                "interrupt" => state.openclaw_voice.interrupt(Some("shortcut")).await,
                _ => {
                    if cur_state == "idle" || cur_state == "error" {
                        state.openclaw_voice.start_session(VoiceStartOptions::default()).await
                    } else if cur_state == "speaking" {
                        state.openclaw_voice.interrupt(Some("shortcut")).await
                    } else {
                        state.openclaw_voice.stop_session(Some("detach")).await
                    }
                }
            };
            state.state_signal.poke();
            return match res {
                Ok(_) => StatusCode::OK.into_response(),
                Err(err) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({ "detail": err, "status": 500 })),
                )
                    .into_response(),
            };
        }
        if sc.cmd == "builtin:openclaw-say" {
            let text = sc.args.as_deref().unwrap_or("").trim();
            return match state.openclaw_voice.speak_text(text, None).await {
                Ok(_) => StatusCode::OK.into_response(),
                Err(err) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({ "detail": err, "status": 500 })),
                )
                    .into_response(),
            };
        }
    }

    let runner = state.shortcuts.clone();
    let push = state.push.clone();
    let audio = state.audio.clone();
    let procs = state.procs.clone();
    let adb = state.adb.clone();
    let handle = tokio::runtime::Handle::current();
    let cfg_for_lock = cfg.clone();

    let res = tokio::task::spawn_blocking(move || {
        let on_locked = || {
            if cfg_for_lock.display.lock_phone_with_shortcut {
                let a = adb.clone();
                handle.spawn(async move {
                    a.sleep_phones().await;
                });
            }
        };
        runner.run(
            &cfg,
            &id,
            &push,
            &audio,
            Some(&procs),
            hold,
            checked_val.as_deref(),
            Some(&on_locked),
        )
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()));

    match res {
        Ok(()) => {
            state.state_signal.poke();
            StatusCode::OK.into_response()
        }
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "detail": hint_or_generic_error(&err),
                "status": 500
            })),
        )
            .into_response(),
    }
}

pub async fn post_shortcuts_test(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !ct.to_ascii_lowercase().starts_with("application/json") {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    let Some(bytes) = read_bounded_body(body, 64 * 1024).await else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Ok(sc) = serde_json::from_slice::<Shortcut>(&bytes) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "invalid shortcut json" })),
        )
            .into_response();
    };
    if sc.cmd.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "command is empty" })),
        )
            .into_response();
    }

    let cfg = state.cfg.get();
    let runner = state.shortcuts.clone();
    let push = state.push.clone();
    let audio = state.audio.clone();
    let procs = state.procs.clone();
    let adb = state.adb.clone();
    let handle = tokio::runtime::Handle::current();
    let cfg_for_lock = cfg.clone();

    let res = tokio::task::spawn_blocking(move || {
        let on_locked = || {
            if cfg_for_lock.display.lock_phone_with_shortcut {
                let a = adb.clone();
                handle.spawn(async move {
                    a.sleep_phones().await;
                });
            }
        };
        runner.execute(
            &sc,
            Some(&cfg),
            0,
            &push,
            &audio,
            Some(&procs),
            None,
            Some(&on_locked),
        )
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()));

    match res {
        Ok(()) => {
            state.state_signal.poke();
            StatusCode::OK.into_response()
        }
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": err })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
pub struct DictateQuery {
    pub widget: Option<String>,
    pub text: Option<String>,
}

pub async fn post_dictate(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<DictateQuery>,
) -> Response {
    let dev = headers
        .get("x-phonebox-device")
        .or_else(|| headers.get("x-hyperdeck-device"))
        .or_else(|| headers.get("x-deskbox-device"))
        .and_then(|v| v.to_str().ok());
    let prep = match state
        .dictation
        .prepare(dev, q.widget.as_deref(), q.text.as_deref())
    {
        Ok(p) => p,
        Err((st, msg)) => {
            return (
                StatusCode::from_u16(st).unwrap_or(StatusCode::BAD_REQUEST),
                Json(serde_json::json!({ "error": msg })),
            )
                .into_response();
        }
    };

    match prep.target {
        DictationTarget::OpenClaw {
            session_key,
            speak_reply,
        } => {
            match state
                .openclaw_voice
                .send_utterance_to(session_key.as_deref(), &prep.text, speak_reply)
                .await
            {
                Ok(res) => Json(serde_json::json!({ "ok": true, "openclaw": res })).into_response(),
                Err(msg) => (
                    StatusCode::BAD_GATEWAY,
                    Json(serde_json::json!({ "error": msg })),
                )
                    .into_response(),
            }
        }
        DictationTarget::Type => {
            let (status, err) = state
                .dictation
                .type_text_async(dev, q.widget.as_deref(), prep.text, prep.press_enter)
                .await;
            match err {
                None => Json(serde_json::json!({ "ok": true })).into_response(),
                Some(msg) => (
                    StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                    Json(serde_json::json!({ "error": msg })),
                )
                    .into_response(),
            }
        }
    }
}

#[derive(Deserialize)]
pub struct CommandWidgetQuery {
    pub force: Option<bool>,
}

pub async fn get_widget_command(
    State(state): State<AppState>,
    Path((page, widget)): Path<(String, String)>,
    Query(q): Query<CommandWidgetQuery>,
) -> Response {
    match state.command_runner.get(&page, &widget, q.force == Some(true)) {
        Some(res) => Json(res).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

pub async fn get_network_adapters(State(state): State<AppState>) -> Response {
    Json(state.telemetry.network_adapters()).into_response()
}

pub async fn ws_trackpad(State(state): State<AppState>, ws: WebSocketUpgrade) -> Response {
    if !TrackpadHandler::is_allowed(&state.cfg.get()) {
        return StatusCode::FORBIDDEN.into_response();
    }
    ws.on_upgrade(move |socket| handle_trackpad_socket(socket, state))
}

struct LeftDragGuard(bool);
impl Drop for LeftDragGuard {
    fn drop(&mut self) {
        if self.0 {
            let _ = MacMouse::up();
        }
    }
}

async fn handle_trackpad_socket(mut socket: WebSocket, state: AppState) {
    let mut left_held = LeftDragGuard(false);
    let mut logged_err = false;
    while let Some(Ok(msg)) = socket.recv().await {
        match msg {
            Message::Text(txt) => {
                if !TrackpadHandler::is_allowed(&state.cfg.get()) {
                    continue;
                }
                if let Ok(payload) = serde_json::from_str::<TrackpadPayload>(&txt) {
                    if let Err(err) = TrackpadHandler::execute(&payload, &mut left_held.0) {
                        if !logged_err {
                            logged_err = true;
                            tracing::warn!("Trackpad execution failed: {}", err);
                        }
                    }
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
}

pub async fn post_trackpad(State(state): State<AppState>, body: Body) -> Response {
    if !TrackpadHandler::is_allowed(&state.cfg.get()) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if let Some(bytes) = read_bounded_body(body, 16 * 1024).await {
        if let Ok(payload) = serde_json::from_slice::<TrackpadPayload>(&bytes) {
            let mut left_held = false;
            if let Err(err) = TrackpadHandler::execute(&payload, &mut left_held) {
                tracing::debug!("Trackpad POST execution failed: {}", err);
            }
        }
    }
    StatusCode::OK.into_response()
}

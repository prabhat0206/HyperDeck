use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::Value;

use hyperdeck_core::push::{PushStore, MAX_BYTES};

use crate::app_state::AppState;
use crate::routes_core::read_bounded_body;

pub async fn get_push_all(State(state): State<AppState>) -> Response {
    Json(serde_json::json!({
        "version": state.push.version(),
        "items": state.push.snapshot(),
    }))
    .into_response()
}

pub async fn get_push_key(
    State(state): State<AppState>,
    Path(key): Path<String>,
) -> Response {
    match state.push.get(&key) {
        Some(item) => Json(item).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

#[derive(Deserialize)]
pub struct PushSetQuery {
    pub ttl: Option<i32>,
    pub value: Option<String>,
}

pub async fn set_push_key(
    State(state): State<AppState>,
    Path(key): Path<String>,
    Query(q): Query<PushSetQuery>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let data = match read_webhook_body(q.value.as_deref(), &headers, body).await {
        Ok(v) => v,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": err })),
            )
                .into_response();
        }
    };
    match state.push.set(&key, data, q.ttl) {
        Ok(()) => Json(serde_json::json!({
            "ok": true,
            "key": key,
            "version": state.push.version(),
        }))
        .into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": err })),
        )
            .into_response(),
    }
}

pub async fn delete_push_key(
    State(state): State<AppState>,
    Path(key): Path<String>,
) -> Response {
    if state.push.remove(&key) {
        StatusCode::OK.into_response()
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

pub async fn delete_push_all(State(state): State<AppState>) -> Response {
    state.push.clear();
    StatusCode::OK.into_response()
}

#[derive(Deserialize)]
pub struct ValueQuery {
    pub value: Option<String>,
}

pub async fn post_notify(
    State(state): State<AppState>,
    Query(q): Query<ValueQuery>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let d = match read_webhook_body(q.value.as_deref(), &headers, body).await {
        Ok(v) => v,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": err })),
            )
                .into_response();
        }
    };
    let payload = if d.is_object() {
        d
    } else {
        let text = match &d {
            Value::String(s) => s.clone(),
            Value::Null => String::new(),
            other => other.to_string(),
        };
        serde_json::json!({ "text": text })
    };
    let has_text = payload.get("text").is_some();
    let has_title = payload.get("title").is_some();
    if !has_text && !has_title {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "give a text or a title" })),
        )
            .into_response();
    }
    let ev = state.push.emit("notify", Some(payload));
    Json(ev).into_response()
}

#[derive(Deserialize)]
pub struct GotoQuery {
    pub countdown: Option<i32>,
}

pub async fn post_goto_next(State(state): State<AppState>) -> Response {
    let ev = state
        .push
        .emit("goto", Some(serde_json::json!({ "step": "next" })));
    Json(ev).into_response()
}

pub async fn post_goto_prev(State(state): State<AppState>) -> Response {
    let ev = state
        .push
        .emit("goto", Some(serde_json::json!({ "step": "prev" })));
    Json(ev).into_response()
}

pub async fn post_goto_page(
    State(state): State<AppState>,
    Path(page): Path<String>,
    Query(q): Query<GotoQuery>,
) -> Response {
    let countdown = q.countdown.map(|c| c.clamp(0, 30));
    let ev = state.push.emit(
        "goto",
        Some(serde_json::json!({ "page": page, "countdown": countdown })),
    );
    Json(ev).into_response()
}

#[derive(Deserialize)]
pub struct RefreshQuery {
    pub reload: Option<bool>,
}

pub async fn post_refresh(
    State(state): State<AppState>,
    Query(q): Query<RefreshQuery>,
) -> Response {
    state.wake.now();
    state.calendar.trigger_refresh();
    let kind = if q.reload == Some(true) {
        "reload"
    } else {
        "refresh"
    };
    let ev = state.push.emit(kind, None);
    Json(ev).into_response()
}

async fn read_webhook_body(
    query_val: Option<&str>,
    headers: &HeaderMap,
    body: Body,
) -> Result<Value, String> {
    if let Some(qv) = query_val {
        return Ok(PushStore::parse_scalar_value(qv));
    }
    if let Some(cl) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<usize>().ok())
    {
        if cl > MAX_BYTES {
            return Err(format!("body too large (max {} KB)", MAX_BYTES / 1024));
        }
    }
    let Some(bytes) = read_bounded_body(body, MAX_BYTES).await else {
        return Err(format!("body too large (max {} KB)", MAX_BYTES / 1024));
    };
    let text = String::from_utf8_lossy(&bytes).trim().to_string();
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("json"));
    if is_json {
        let src = if text.is_empty() { "null" } else { &text };
        serde_json::from_str::<Value>(src).map_err(|e| format!("invalid JSON: {}", e))
    } else {
        Ok(PushStore::parse_scalar_value(&text))
    }
}

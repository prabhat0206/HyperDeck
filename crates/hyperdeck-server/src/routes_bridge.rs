use axum::body::Body;
use axum::extract::{Extension, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use bytes::Bytes;
use futures_util::stream::poll_fn;
use hyperdeck_bridge::bridge_stream::BridgeEvent;
use hyperdeck_bridge::clipboard_bridge::ClipboardResult;
use hyperdeck_bridge::notification_bridge::{NotificationIcon, NotifyResult, PhoneNotification};
use hyperdeck_core::paths::now_unix_ms;
use serde_json::{json, Value};
use std::convert::Infallible;
use std::time::Duration;
use tokio::sync::mpsc;

use crate::app_state::{AppState, ListenerKind, ListenerMeta};
use crate::routes_core::read_bounded_body;

const MAX_CLIPBOARD_REQ_BYTES: usize = 512 * 1024;
const MAX_NOTIFICATION_REQ_BYTES: usize = 64 * 1024;

fn device_id_from_headers(headers: &HeaderMap) -> Option<String> {
    let raw = headers
        .get("x-phonebox-device")
        .or_else(|| headers.get("x-hyperdeck-device"))
        .or_else(|| headers.get("x-deskbox-device"))?
        .to_str()
        .ok()?
        .trim();
    if !raw.is_empty() && raw.len() <= 32 && raw.chars().all(|c| c.is_ascii_alphanumeric()) {
        Some(raw.to_string())
    } else {
        None
    }
}

fn parse_last_event_id(headers: &HeaderMap) -> Option<i64> {
    let mut vals = headers.get_all("last-event-id").iter();
    let first = vals.next()?;
    if vals.next().is_some() {
        return None;
    }
    let s = first.to_str().ok()?;
    if s.is_empty() || s.len() > 19 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<i64>().ok()
}

fn auth_check(state: &AppState, meta: ListenerMeta, method: &str, path: &str, headers: &HeaderMap) -> bool {
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let auth = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok());
    state.phone_allowed(meta, method, path, origin, auth)
}

pub async fn post_clipboard(
    State(state): State<AppState>,
    Extension(meta): Extension<ListenerMeta>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if !auth_check(&state, meta, "POST", "/api/bridge/clipboard", &headers) {
        return (StatusCode::FORBIDDEN, Json(json!({ "error": "not allowed here" }))).into_response();
    }
    if !state.cfg.get().bridge.clipboard {
        return (StatusCode::FORBIDDEN, Json(json!({ "error": "off" }))).into_response();
    }
    if let Some(cl) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<usize>().ok())
    {
        if cl > MAX_CLIPBOARD_REQ_BYTES {
            return (StatusCode::PAYLOAD_TOO_LARGE, Json(json!({ "error": "request too large" }))).into_response();
        }
    }
    let Some(bytes) = read_bounded_body(body, MAX_CLIPBOARD_REQ_BYTES).await else {
        return (StatusCode::PAYLOAD_TOO_LARGE, Json(json!({ "error": "request too large" }))).into_response();
    };
    if !auth_check(&state, meta, "POST", "/api/bridge/clipboard", &headers) {
        return (StatusCode::FORBIDDEN, Json(json!({ "error": "not allowed here" }))).into_response();
    }
    let Ok(doc) = serde_json::from_slice::<Value>(&bytes) else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid JSON" }))).into_response();
    };
    let text = doc
        .as_object()
        .and_then(|o| o.get("text"))
        .and_then(|v| v.as_str());
    let Some(text) = text.filter(|s| !s.is_empty()) else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "give a text" }))).into_response();
    };
    let dev = device_id_from_headers(&headers);
    match state.clipboard_bridge.receive_from_phone(text, dev.as_deref()) {
        ClipboardResult::Stored => Json(json!({ "ok": true })).into_response(),
        ClipboardResult::Off => (StatusCode::FORBIDDEN, Json(json!({ "error": "off" }))).into_response(),
        ClipboardResult::TooLarge => (StatusCode::PAYLOAD_TOO_LARGE, Json(json!({ "error": "too large" }))).into_response(),
        ClipboardResult::Failed => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": "could not write the clipboard" }))).into_response(),
    }
}

pub async fn post_notification(
    State(state): State<AppState>,
    Extension(meta): Extension<ListenerMeta>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if !auth_check(&state, meta, "POST", "/api/bridge/notification", &headers) {
        return (StatusCode::FORBIDDEN, Json(json!({ "error": "not allowed here" }))).into_response();
    }
    if !state.notification_bridge.enabled() {
        return (StatusCode::FORBIDDEN, Json(json!({ "error": "off" }))).into_response();
    }
    if let Some(cl) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<usize>().ok())
    {
        if cl > MAX_NOTIFICATION_REQ_BYTES {
            return (StatusCode::PAYLOAD_TOO_LARGE, Json(json!({ "error": "request too large" }))).into_response();
        }
    }
    let Some(bytes) = read_bounded_body(body, MAX_NOTIFICATION_REQ_BYTES).await else {
        return (StatusCode::PAYLOAD_TOO_LARGE, Json(json!({ "error": "request too large" }))).into_response();
    };
    if !auth_check(&state, meta, "POST", "/api/bridge/notification", &headers) {
        return (StatusCode::FORBIDDEN, Json(json!({ "error": "not allowed here" }))).into_response();
    }
    let Ok(doc) = serde_json::from_slice::<Value>(&bytes) else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid JSON" }))).into_response();
    };
    let Some(obj) = doc.as_object() else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "give a key and a title or a text" }))).into_response();
    };
    let str_f = |k: &str| obj.get(k).and_then(|v| v.as_str());
    let key = str_f("key").unwrap_or("");
    let title = str_f("title").unwrap_or("");
    let text = str_f("text").unwrap_or("");
    if key.is_empty() || (title.is_empty() && text.is_empty()) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "give a key and a title or a text" }))).into_response();
    }
    let time = obj.get("time").and_then(|v| v.as_i64()).unwrap_or(0);
    let category = str_f("category")
        .filter(|s| !s.is_empty() && s.len() <= 32)
        .unwrap_or("message")
        .to_string();
    let notif = PhoneNotification {
        key: key.chars().take(128).collect(),
        app: str_f("app").unwrap_or("").to_string(),
        package: str_f("package").unwrap_or("").to_string(),
        title: title.to_string(),
        text: text.to_string(),
        category,
        time,
        icon_png: NotificationIcon::try_decode(str_f("icon")),
    };
    let dev = device_id_from_headers(&headers);
    match state.notification_bridge.receive(&notif, dev.as_deref()) {
        NotifyResult::Queued | NotifyResult::Duplicate => Json(json!({ "ok": true })).into_response(),
        NotifyResult::Off => (StatusCode::FORBIDDEN, Json(json!({ "error": "off" }))).into_response(),
    }
}

pub async fn post_test_notification(State(state): State<AppState>) -> Response {
    if !state.notification_bridge.enabled() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({
                "error": "Show phone notifications is off: turn it on and save first"
            })),
        )
            .into_response();
    }
    let now = now_unix_ms();
    let notif = PhoneNotification {
        key: format!("test-{}", now),
        app: "HyperDeck".to_string(),
        package: "com.prabhat.hyperdeck".to_string(),
        title: "HyperDeck test".to_string(),
        text: "If you can read this, the phone bridge works on this computer.".to_string(),
        category: "message".to_string(),
        time: now,
        icon_png: None,
    };
    match state.notification_bridge.receive(&notif, Some("test")) {
        NotifyResult::Queued | NotifyResult::Duplicate => Json(json!({ "ok": true })).into_response(),
        NotifyResult::Off => (StatusCode::FORBIDDEN, Json(json!({ "error": "off" }))).into_response(),
    }
}

fn event_frame(e: &BridgeEvent) -> String {
    let payload = json!({ "seq": e.seq, "text": e.text }).to_string();
    format!("id: {}\nevent: {}\ndata: {}\n\n", e.seq, e.name, payload)
}

pub async fn get_bridge_stream(
    State(state): State<AppState>,
    Extension(meta): Extension<ListenerMeta>,
    headers: HeaderMap,
) -> Response {
    if !auth_check(&state, meta, "GET", "/api/bridge/stream", &headers) {
        return (StatusCode::FORBIDDEN, Json(json!({ "error": "not allowed here" }))).into_response();
    }
    if !state.cfg.get().bridge.clipboard {
        return (StatusCode::FORBIDDEN, Json(json!({ "error": "off" }))).into_response();
    }

    let origin = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let device = device_id_from_headers(&headers);
    let last_id = parse_last_event_id(&headers);

    let (tx, rx) = mpsc::channel::<Result<Bytes, Infallible>>(32);
    tokio::spawn(async move {
        let mut wake_rx = state.bridge_stream.subscribe();
        let (mut seq, replay) = state.bridge_stream.resume(last_id, device.as_deref());
        let mut next_ping = tokio::time::Instant::now() + Duration::from_secs(15);
        let sd = state.shutdown_notify.clone();

        if tx.send(Ok(Bytes::from_static(b": ping\n\n"))).await.is_err() {
            return;
        }
        for e in replay {
            if !state.cfg.get().bridge.clipboard
                || (meta.kind != ListenerKind::Local
                    && !state.phone_allowed(meta, "GET", "/api/bridge/stream", &origin, auth.as_deref()))
            {
                return;
            }
            if state.bridge_stream.still_queued(e.seq)
                && tx.send(Ok(Bytes::from(event_frame(&e)))).await.is_err()
            {
                return;
            }
        }

        loop {
            if !state.cfg.get().bridge.clipboard
                || (meta.kind != ListenerKind::Local
                    && !state.phone_allowed(meta, "GET", "/api/bridge/stream", &origin, auth.as_deref()))
            {
                break;
            }
            for e in state.bridge_stream.since(seq, device.as_deref()) {
                if !state.cfg.get().bridge.clipboard {
                    return;
                }
                if state.bridge_stream.still_queued(e.seq)
                    && tx.send(Ok(Bytes::from(event_frame(&e)))).await.is_err()
                {
                    return;
                }
                seq = e.seq;
            }
            if tokio::time::Instant::now() >= next_ping {
                if tx.send(Ok(Bytes::from_static(b": ping\n\n"))).await.is_err() {
                    return;
                }
                next_ping = tokio::time::Instant::now() + Duration::from_secs(15);
            }
            tokio::select! {
                _ = sd.notified() => break,
                _ = tx.closed() => break,
                _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                _ = wake_rx.recv() => {}
            }
        }
    });

    let mut rx = rx;
    let stream = poll_fn(move |cx| rx.poll_recv(cx));
    let mut resp = Response::new(Body::from_stream(stream));
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    resp.headers_mut()
        .insert("X-Accel-Buffering", HeaderValue::from_static("no"));
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

use axum::body::Body;
use axum::extract::{Extension, State};
use axum::http::{header, HeaderMap, HeaderValue};
use axum::response::Response;
use bytes::Bytes;
use futures_util::stream::poll_fn;
use hyperdeck_core::paths::now_unix_ms;
use hyperdeck_core::security::is_ios_app;
use hyperdeck_integrations::agent_hooks::WorkBuddyHook;
use hyperdeck_integrations::approvals::ApprovalStore;
use hyperdeck_integrations::sessions::WorkFeed;
use std::convert::Infallible;
use std::time::Duration;
use tokio::sync::mpsc;

use crate::app_state::{AppState, ListenerKind, ListenerMeta};
use crate::routes_core::build_state_value;

pub async fn get_stream(
    State(state): State<AppState>,
    Extension(meta): Extension<ListenerMeta>,
    headers: HeaderMap,
) -> Response {
    let is_phone = headers.contains_key("x-phonebox-app")
        || headers.contains_key("x-hyperdeck-app")
        || headers.contains_key("x-deskbox-app");
    let platform = headers
        .get("x-phonebox-platform")
        .or_else(|| headers.get("x-hyperdeck-platform"))
        .or_else(|| headers.get("x-deskbox-platform"))
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let model = headers
        .get("x-phonebox-model")
        .or_else(|| headers.get("x-hyperdeck-model"))
        .or_else(|| headers.get("x-deskbox-model"))
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    let ios = is_ios_app(platform.as_deref(), model.as_deref());
    let via = meta.via();
    tracing::info!(
        "live stream opened ({}, {})",
        if is_phone { "phone" } else { "other client" },
        via
    );

    let (tx, rx) = mpsc::channel::<Result<Bytes, Infallible>>(32);

    tokio::spawn(async move {
        let mut push_rx = state.push.subscribe();
        let mut sig_rx = state.state_signal.subscribe();
        let mut seq = state.push.seq();
        let mut next_ms: i64 = 0;
        let mut last_state_ms: i64 = 0;
        let mut last_spec_ms: i64 = 0;
        let mut poked = false;
        let mut tick: u64 = 0;
        let mut last_work = String::new();
        let sd = state.shutdown_notify.clone();

        loop {
            // Re-check auth on USB/LAN if key was revoked/unplugged
            if meta.kind != ListenerKind::Local
                && !state.phone_allowed(meta, "GET", "/api/stream", &origin, auth.as_deref())
            {
                break;
            }

            // Emit any pending panel events
            for e in state.push.since(seq) {
                let json = serde_json::to_string(&e).unwrap_or_else(|_| "{}".to_string());
                let frame = format!("event: event\ndata: {}\n\n", json);
                if tx.send(Ok(Bytes::from(frame))).await.is_err() {
                    tracing::info!("live stream closed ({})", via);
                    return;
                }
                seq = e.seq;
            }

            let now = now_unix_ms();
            let tick_due = now >= next_ms;
            let poke_due = poked && (now - last_state_ms >= 100);
            if tick_due || poke_due {
                poked = false;
                if is_phone {
                    state.presence.mark_seen();
                    ApprovalStore::record_phone_seen(now);
                }
                let cache = if ios {
                    &state.ios_state_frames
                } else {
                    &state.state_frames
                };
                let frame = cache.get_or_build(
                    state.push.seq(),
                    state.state_signal.version(),
                    || build_state_value(&state, None),
                );
                if tx.send(Ok(Bytes::from(frame))).await.is_err() {
                    tracing::info!("live stream closed ({})", via);
                    return;
                }
                last_state_ms = now;
            }

            if tick_due {
                if tick.is_multiple_of(2) {
                    let gh = state.github.snapshot();
                    let cfg = state.cfg.get();
                    let work = WorkFeed::build(
                        &state.sessions,
                        gh.as_ref(),
                        Some(&cfg.work_buddy),
                        WorkBuddyHook::installed_cached(),
                    );
                    let w_json = serde_json::to_string(&work).unwrap_or_default();
                    if w_json != last_work {
                        last_work = w_json.clone();
                        let w_frame = format!("event: work\ndata: {}\n\n", w_json);
                        if tx.send(Ok(Bytes::from(w_frame))).await.is_err() {
                            tracing::info!("live stream closed ({})", via);
                            return;
                        }
                    }
                }
                tick = tick.wrapping_add(1);
                next_ms = (now / 1000 + 1) * 1000;
            }

            let spec_active = state.spectrum.active();
            if spec_active && now_unix_ms() - last_spec_ms >= 30 {
                last_spec_ms = now_unix_ms();
                if let Some(bands) = state.spectrum.frame() {
                    let s_json = serde_json::json!({ "b": bands }).to_string();
                    let s_frame = format!("event: spectrum\ndata: {}\n\n", s_json);
                    if tx.send(Ok(Bytes::from(s_frame))).await.is_err() {
                        tracing::info!("live stream closed ({})", via);
                        return;
                    }
                }
            }

            let now_after = now_unix_ms();
            let mut wait_ms = next_ms - now_after;
            if poked {
                wait_ms = wait_ms.min(last_state_ms + 100 - now_after);
            }
            if spec_active {
                wait_ms = wait_ms.min(last_spec_ms + 30 - now_after);
            }
            let wait_dur = Duration::from_millis(wait_ms.max(5) as u64);

            tokio::select! {
                _ = sd.notified() => break,
                _ = tx.closed() => break,
                _ = tokio::time::sleep(wait_dur) => {}
                res = push_rx.recv() => {
                    if res.is_err() {
                        // lagged or closed: loop checks since(seq)
                    }
                }
                res = sig_rx.recv() => {
                    if res.is_ok() {
                        poked = true;
                    }
                }
            }
        }
        tracing::info!("live stream closed ({})", via);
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

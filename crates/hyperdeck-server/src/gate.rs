use axum::body::Body;
use axum::extract::{MatchedPath, Request, State};
use axum::http::{header, HeaderValue, StatusCode, Uri};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Router;
use hyperdeck_core::paths::now_unix_ms;
use hyperdeck_core::security::{
    authorize_lan_request, is_bridge_path, is_foreign_browser, is_ios_app,
    path_starts_with_segment, LanAccess, UsbAccess,
};
use hyperdeck_integrations::approvals::ApprovalStore;
use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Instant;
use tower_service::Service;

use crate::app_state::{AppState, ListenerKind, ListenerMeta, RequestTimings};

/// Tower service wrapper around Axum `Router` that attaches `ListenerMeta` and performs
/// the local-port `/agent/api/...` -> `/api/...` rewrite BEFORE Axum routing executes.
#[derive(Clone)]
pub struct PreRouterService {
    pub inner: Router,
    pub meta: ListenerMeta,
}

impl Service<Request<hyper::body::Incoming>> for PreRouterService {
    type Response = Response;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        <Router as Service<Request<Body>>>::poll_ready(&mut self.inner, cx)
    }

    fn call(&mut self, req: Request<hyper::body::Incoming>) -> Self::Future {
        let mut req = req.map(Body::new);
        req.extensions_mut().insert(self.meta);
        if self.meta.kind == ListenerKind::Local {
            let path = req.uri().path();
            if path_starts_with_segment(path, "/agent/api") {
                let rest = &path["/agent/api".len()..];
                let mut new_pq = format!("/api{}", rest);
                if let Some(q) = req.uri().query() {
                    new_pq.push('?');
                    new_pq.push_str(q);
                }
                if let Ok(new_uri) = new_pq.parse::<Uri>() {
                    *req.uri_mut() = new_uri;
                }
            }
        }
        let fut = self.inner.call(req);
        Box::pin(fut)
    }
}

fn header_str(req: &Request, name: &str) -> Option<String> {
    req.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

pub async fn request_gate_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    let meta = req
        .extensions()
        .get::<ListenerMeta>()
        .copied()
        .unwrap_or(ListenerMeta {
            kind: ListenerKind::Local,
            local_port: state.local_port,
            is_https: false,
        });

    let method = req.method().as_str().to_string();
    let path = req.uri().path().to_string();
    let query = req.uri().query().map(str::to_string);

    let origin = header_str(&req, "origin").unwrap_or_default();
    let auth = header_str(&req, "authorization");

    let mut is_keyless_lan = false;

    if meta.kind == ListenerKind::Usb && meta.is_https {
        match state.usb.authorize(&method, &path, &origin, auth.as_deref()) {
            UsbAccess::Allowed => {}
            UsbAccess::Unauthorized => return StatusCode::UNAUTHORIZED.into_response(),
            UsbAccess::Forbidden => return StatusCode::FORBIDDEN.into_response(),
        }
    } else if meta.kind == ListenerKind::Lan && meta.is_https {
        let query_token = query.as_deref().and_then(|q| extract_query_param(q, "token"));
        let lan = state.cfg.get().lan;
        match authorize_lan_request(
            &lan,
            &method,
            &path,
            &origin,
            auth.as_deref(),
            query_token.as_deref(),
        ) {
            LanAccess::Denied => return StatusCode::FORBIDDEN.into_response(),
            LanAccess::PairingClaim | LanAccess::Webhook => {
                is_keyless_lan = true;
            }
            LanAccess::Phone => {}
        }
    } else {
        let host_raw = header_str(&req, "host").unwrap_or_default();
        let host = strip_port(&host_raw);
        let host_ok = host.eq_ignore_ascii_case("127.0.0.1") || host.eq_ignore_ascii_case("localhost");
        let origin_ok = origin.is_empty() || state.same_origins.iter().any(|o| o == &origin);
        let bridge_blocked = is_bridge_path(&path);
        let sec_site = header_str(&req, "sec-fetch-site");
        let sec_mode = header_str(&req, "sec-fetch-mode");
        let spotify_cb = method == "GET"
            && path == "/api/controls/spotify/callback"
            && state
                .spotify
                .has_pending_state(query.as_deref().and_then(|q| extract_query_param(q, "state")).as_deref());
        let foreign_blocked =
            !spotify_cb && is_foreign_browser(sec_site.as_deref(), sec_mode.as_deref(), &method, &path);
        if !host_ok || !origin_ok || bridge_blocked || foreign_blocked {
            return StatusCode::FORBIDDEN.into_response();
        }
    }

    if !is_keyless_lan {
        let app_ver = header_str(&req, "x-phonebox-app")
            .or_else(|| header_str(&req, "x-hyperdeck-app"))
            .or_else(|| header_str(&req, "x-deskbox-app"));
        let device = header_str(&req, "x-phonebox-device")
            .or_else(|| header_str(&req, "x-hyperdeck-device"))
            .or_else(|| header_str(&req, "x-deskbox-device"));
        let model = header_str(&req, "x-phonebox-model")
            .or_else(|| header_str(&req, "x-hyperdeck-model"))
            .or_else(|| header_str(&req, "x-deskbox-model"));
        let webview = header_str(&req, "x-phonebox-webview")
            .or_else(|| header_str(&req, "x-hyperdeck-webview"))
            .or_else(|| header_str(&req, "x-deskbox-webview"));
        let platform = header_str(&req, "x-phonebox-platform")
            .or_else(|| header_str(&req, "x-hyperdeck-platform"))
            .or_else(|| header_str(&req, "x-deskbox-platform"));

        if app_ver.is_some() {
            state.presence.mark_seen();
            ApprovalStore::record_phone_seen(now_unix_ms());
        }
        if let Some(ref dev) = device {
            if let Some(problem) =
                state
                    .phones
                    .touch(dev, model.as_deref(), meta.via(), webview.as_deref())
            {
                tracing::warn!("WebView: {}", problem);
            }
        }
        if !is_ios_app(platform.as_deref(), model.as_deref()) {
            if let Some(ref ver) = app_ver {
                state.presence.set_android_version(ver);
            }
        }
    }

    let mut resp = next.run(req).await;

    if !resp.headers().contains_key(header::CACHE_CONTROL) {
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    if !is_keyless_lan {
        let frame_val = if path_starts_with_segment(&path, "/panel") {
            "SAMEORIGIN"
        } else {
            "DENY"
        };
        resp.headers_mut().insert(
            header::X_FRAME_OPTIONS,
            HeaderValue::from_static(frame_val),
        );
    }

    resp
}

pub async fn request_timing_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    let method = req.method().as_str().to_string();
    let path = req.uri().path().to_string();
    let matched_route = req
        .extensions()
        .get::<MatchedPath>()
        .map(|m| m.as_str().to_string());

    let track_timing = path_starts_with_segment(&path, "/api")
        && !path_starts_with_segment(&path, "/api/stream")
        && path != "/api/bridge/stream";
    let started = Instant::now();

    let resp = next.run(req).await;

    if track_timing {
        if let Some(pattern) = matched_route {
            let ms = started.elapsed().as_millis() as i64;
            let route_key = format!("{} {}", method, pattern);
            state.timings.add(&route_key, ms);
            if ms >= RequestTimings::SLOW_MS && method != "GET" {
                tracing::info!("slow request: {} took {} ms", route_key, ms);
            }
        }
    }

    resp
}

fn strip_port(host: &str) -> &str {
    if host.starts_with('[') {
        host.split(']')
            .next()
            .map(|s| s.trim_start_matches('['))
            .unwrap_or(host)
    } else {
        host.rsplit_once(':').map(|(h, _)| h).unwrap_or(host)
    }
}

fn extract_query_param(query: &str, key: &str) -> Option<String> {
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        if k == key {
            return Some(v.into_owned());
        }
    }
    None
}

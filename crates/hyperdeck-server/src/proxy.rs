use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use hyperdeck_core::security::is_public_ip;
use serde::Deserialize;
use std::net::IpAddr;
use std::time::Duration;
use url::Url;

use crate::app_state::AppState;

const MAX_RESPONSE_BYTES: usize = 1_048_576;
const ALLOWED_HOSTS: [&str; 5] = [
    "api.open-meteo.com",
    "air-quality-api.open-meteo.com",
    "hacker-news.firebaseio.com",
    "api.frankfurter.dev",
    "api.coingecko.com",
];

#[derive(Deserialize)]
pub struct ProxyQuery {
    pub url: Option<String>,
}

pub fn validate_target(raw_url: Option<&str>) -> Option<Url> {
    let raw = raw_url?.trim();
    if raw.is_empty() || raw.len() > 2048 {
        return None;
    }
    let parsed = Url::parse(raw).ok()?;
    if parsed.scheme() != "https" {
        return None;
    }
    if parsed.port().is_some() || !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let host = parsed.host_str()?;
    if !ALLOWED_HOSTS
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(host))
    {
        return None;
    }
    Some(parsed)
}

pub async fn handle_proxy(
    State(state): State<AppState>,
    Query(q): Query<ProxyQuery>,
) -> Response {
    let Some(target) = validate_target(q.url.as_deref()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "Disallowed or invalid feed URL" })),
        )
            .into_response();
    };
    let host = target.host_str().unwrap_or("");
    let Ok(addrs) = tokio::net::lookup_host((host, 443)).await else {
        return StatusCode::BAD_GATEWAY.into_response();
    };
    let ips: Vec<IpAddr> = addrs.map(|sa| sa.ip()).collect();
    if ips.is_empty() || !ips.iter().all(|&ip| is_public_ip(ip)) {
        return StatusCode::BAD_GATEWAY.into_response();
    }

    let req_fut = state
        .http_client
        .get(target.as_str())
        .timeout(Duration::from_secs(10))
        .send();

    let mut res = match tokio::time::timeout(Duration::from_secs(10), req_fut).await {
        Ok(Ok(r)) => r,
        Ok(Err(_)) => return StatusCode::BAD_GATEWAY.into_response(),
        Err(_) => return StatusCode::GATEWAY_TIMEOUT.into_response(),
    };

    let status = res.status();
    if status.is_redirection() {
        return StatusCode::BAD_GATEWAY.into_response();
    }
    if let Some(cl) = res.content_length() {
        if cl > MAX_RESPONSE_BYTES as u64 {
            return StatusCode::BAD_GATEWAY.into_response();
        }
    }

    let content_type = res
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json; charset=utf-8")
        .to_string();

    let mut body_bytes = Vec::new();
    while let Ok(Some(chunk)) = res.chunk().await {
        if body_bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return StatusCode::BAD_GATEWAY.into_response();
        }
        body_bytes.extend_from_slice(&chunk);
    }

    let mut resp = Response::new(Body::from(body_bytes));
    *resp.status_mut() = StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::OK);
    if let Ok(ct_val) = HeaderValue::from_str(&content_type) {
        resp.headers_mut().insert(header::CONTENT_TYPE, ct_val);
    }
    resp
}

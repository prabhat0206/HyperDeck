//! Voice avatar imports (Mac Settings > Voice avatar) and file serving for the panel widget.
//!
//! Import/delete routes are Settings-only (local, same-origin; see gate.rs). They store the file in
//! `AvatarStore` and record its entry in `AgentConfig::voice_avatar`, returning the new config
//! version and the updated `voiceAvatar` section. The GET routes serve files by content id to the
//! phone and are cacheable forever: an id names exactly one file's bytes.

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;

use hyperdeck_core::avatar_store::{AVATAR_BACKGROUND_MAX_BYTES, AVATAR_MODEL_MAX_BYTES};
use hyperdeck_core::config::{AvatarBackground, AvatarCharacter, SaveError, VoiceAvatarConfig, CONFLICT_MSG};

use crate::app_state::AppState;
use crate::routes_core::read_bounded_body;

#[derive(Deserialize)]
pub struct AvatarIdQuery {
    pub id: String,
}

fn conflict() -> Response {
    (StatusCode::CONFLICT, Json(serde_json::json!({ "error": CONFLICT_MSG }))).into_response()
}

fn bad_request(msg: impl Into<String>) -> Response {
    (StatusCode::BAD_REQUEST, Json(serde_json::json!({ "error": msg.into() }))).into_response()
}

/// Applies `edit` to the voice avatar config and saves; replies with the new version + section.
fn commit(state: &AppState, edit: impl FnOnce(&mut VoiceAvatarConfig)) -> Response {
    let mut cfg = state.cfg.get();
    edit(&mut cfg.voice_avatar);
    let json = match serde_json::to_string(&cfg) {
        Ok(j) => j,
        Err(e) => return bad_request(e.to_string()),
    };
    match state.cfg.save(&json, None) {
        Ok(_) => {
            state.state_signal.poke();
            let saved = state.cfg.get().voice_avatar;
            Json(serde_json::json!({ "version": state.cfg.version_text(), "voiceAvatar": saved })).into_response()
        }
        Err(SaveError::Conflict) => conflict(),
        Err(SaveError::BadRequest(msg)) => bad_request(msg),
    }
}

fn version_header(headers: &HeaderMap) -> Option<&str> {
    headers.get("x-config-version").and_then(|v| v.to_str().ok())
}

/// The file name the browser sent (`X-File-Name`, URL-encoded), minus its extension, as a fallback label.
fn upload_name(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get("x-file-name")?.to_str().ok()?;
    let decoded = urlencoding_decode(raw);
    let stem = decoded.rsplit(['/', '\\']).next().unwrap_or(&decoded);
    let stem = stem.rsplit_once('.').map(|(s, _)| s).unwrap_or(stem).trim();
    (!stem.is_empty()).then(|| stem.to_string())
}

fn urlencoding_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub async fn post_avatar_character(State(state): State<AppState>, headers: HeaderMap, body: Body) -> Response {
    if state.cfg.version_conflict(version_header(&headers)) {
        return conflict();
    }
    let bytes = read_bounded_body(body, AVATAR_MODEL_MAX_BYTES).await;
    let _lock = state.icon_commit.lock().unwrap();
    let (id, info) = match state.avatars.save_character(bytes.as_deref()) {
        Ok(v) => v,
        Err(e) => return bad_request(e),
    };
    let label = info.name.or_else(|| upload_name(&headers)).unwrap_or_else(|| "Imported avatar".to_string());
    commit(&state, |va| {
        if !va.characters.iter().any(|c| c.id == id) {
            va.characters.push(AvatarCharacter { id: id.clone(), label, ..Default::default() });
        }
        va.style = "anime".to_string();
        va.character = id.clone();
    })
}

pub async fn delete_avatar_character(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<AvatarIdQuery>,
) -> Response {
    if state.cfg.version_conflict(version_header(&headers)) {
        return conflict();
    }
    let _lock = state.icon_commit.lock().unwrap();
    state.avatars.remove_character(&q.id);
    commit(&state, |va| va.characters.retain(|c| c.id != q.id))
}

pub async fn post_avatar_background(State(state): State<AppState>, headers: HeaderMap, body: Body) -> Response {
    if state.cfg.version_conflict(version_header(&headers)) {
        return conflict();
    }
    let bytes = read_bounded_body(body, AVATAR_BACKGROUND_MAX_BYTES).await;
    let _lock = state.icon_commit.lock().unwrap();
    let id = match state.avatars.save_background(bytes.as_deref()) {
        Ok(v) => v,
        Err(e) => return bad_request(e),
    };
    let label = upload_name(&headers).unwrap_or_else(|| "Imported background".to_string());
    commit(&state, |va| {
        if !va.backgrounds.iter().any(|b| b.id == id) {
            va.backgrounds.push(AvatarBackground { id: id.clone(), label });
        }
        va.background = id.clone();
    })
}

pub async fn delete_avatar_background(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<AvatarIdQuery>,
) -> Response {
    if state.cfg.version_conflict(version_header(&headers)) {
        return conflict();
    }
    let _lock = state.icon_commit.lock().unwrap();
    state.avatars.remove_background(&q.id);
    commit(&state, |va| va.backgrounds.retain(|b| b.id != q.id))
}

fn file_response(bytes: Vec<u8>, mime: &'static str) -> Response {
    let mut resp = Response::new(Body::from(bytes));
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    // Ids are content hashes, so a given URL never changes.
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=31536000, immutable"));
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    resp
}

pub async fn get_avatar_character(State(state): State<AppState>, Query(q): Query<AvatarIdQuery>) -> Response {
    match state.avatars.read_character(&q.id) {
        Some(bytes) => file_response(bytes, "model/gltf-binary"),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

pub async fn get_avatar_background(State(state): State<AppState>, Query(q): Query<AvatarIdQuery>) -> Response {
    match state.avatars.read_background(&q.id) {
        Some((bytes, mime)) => file_response(bytes, mime),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_name_strips_path_and_extension() {
        let mut h = HeaderMap::new();
        h.insert("x-file-name", HeaderValue::from_static("My%20Avatar.vrm"));
        assert_eq!(upload_name(&h).as_deref(), Some("My Avatar"));
        h.insert("x-file-name", HeaderValue::from_static("..%2F..%2Fetc%2Fpasswd"));
        assert_eq!(upload_name(&h).as_deref(), Some("passwd"));
        h.insert("x-file-name", HeaderValue::from_static("%E2%9C%A8.png"));
        assert_eq!(upload_name(&h).as_deref(), Some("✨"));
        assert_eq!(upload_name(&HeaderMap::new()), None);
    }
}

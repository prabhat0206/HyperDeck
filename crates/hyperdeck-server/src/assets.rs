use axum::body::Body;
use axum::http::{header, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Redirect, Response};
use regex::Regex;
use rust_embed::Embed;
use std::sync::LazyLock;

#[derive(Embed)]
#[folder = "assets/"]
pub struct Assets;

static PANEL_FILE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(widgets/|vendor/|avatar/(characters|backgrounds)/[A-Za-z0-9_-]+/)?[A-Za-z0-9_.-]+$").unwrap());

/// The Settings page with `boot` (the agent's system and, on macOS, its appearance) written into it as
/// `window.__HD_BOOT`, so the first paint already has the right layout and theme instead of waiting for /api/info.
pub fn settings_html(boot: &serde_json::Value) -> Response {
    match Assets::get("settings.html") {
        Some(f) => (
            [
                (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                // the theme is written into the page: a cached copy would paint yesterday's appearance
                (header::CACHE_CONTROL, "no-store"),
            ],
            inject_boot(&String::from_utf8_lossy(&f.data), boot),
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Puts `<script>window.__HD_BOOT = …</script>` first in `<head>`. `<` is escaped so no value can close the script.
pub fn inject_boot(html: &str, boot: &serde_json::Value) -> String {
    let json = boot.to_string().replace('<', "\\u003c");
    let tag = format!("<head>\n<script>window.__HD_BOOT = {json};</script>");
    html.replacen("<head>", &tag, 1)
}

pub fn favicon_ico() -> Response {
    match Assets::get("hyperdeck.ico") {
        Some(f) => (
            [(header::CONTENT_TYPE, "image/x-icon")],
            f.data.into_owned(),
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

pub fn logo_svg() -> Response {
    match Assets::get("hyperdeck-logo.svg") {
        Some(f) => (
            [(header::CONTENT_TYPE, "image/svg+xml; charset=utf-8")],
            f.data.into_owned(),
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

pub fn icon_png() -> Response {
    match Assets::get("hyperdeck-icon.png") {
        Some(f) => (
            [(header::CONTENT_TYPE, "image/png")],
            f.data.into_owned(),
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

pub fn serve_panel_root(uri: &Uri) -> Response {
    let raw = uri.path();
    if !raw.ends_with('/') {
        let mut target = "/panel/".to_string();
        if let Some(q) = uri.query() {
            target.push('?');
            target.push_str(q);
        }
        return Redirect::temporary(&target).into_response();
    }
    serve_panel_file(Some("index.html"))
}

pub fn serve_panel_file(file: Option<&str>) -> Response {
    let name = match file {
        Some(s) if !s.is_empty() => s,
        _ => "index.html",
    };
    if name.contains("..") || !PANEL_FILE_RE.is_match(name) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let asset_path = format!("www/{}", name);
    let Some(f) = Assets::get(&asset_path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mime = match name.rsplit('.').next().unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "webp" => "image/webp",
        "png" => "image/png",
        _ => "application/octet-stream",
    };
    let mut resp = Response::new(Body::from(f.data.into_owned()));
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    resp
}

#[cfg(test)]
mod tests {
    use super::PANEL_FILE_RE;

    #[test]
    fn panel_paths_allow_widgets_and_avatar_packs_only() {
        for ok in [
            "index.html",
            "widgets/voice.js",
            "avatar/characters/lavender/character.webp",
            "avatar/backgrounds/sakura/background.webp",
            "avatar/characters/sample3d/model.vrm",
            "vendor/vrm-bundle.js",
        ] {
            assert!(PANEL_FILE_RE.is_match(ok), "{ok} should be served");
        }
        for bad in [
            "avatar/base.webp",
            "avatar/lavender/base.webp",
            "avatar/characters/lavender/x/y.webp",
            "avatar/skins/lavender/a.webp",
            "other/file.js",
            "widgets/a/b.js",
            "vendor/a/b.js",
            "/etc/passwd",
        ] {
            assert!(!PANEL_FILE_RE.is_match(bad), "{bad} must be rejected");
        }
    }
}

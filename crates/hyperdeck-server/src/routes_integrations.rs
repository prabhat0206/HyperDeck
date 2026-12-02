use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use hyperdeck_integrations::agent_hooks::{CodexHook, CursorHook, PiHook, WorkBuddyHook, ClaudeHook};
use hyperdeck_integrations::approvals::{CancelOnDrop, CancelToken};
use hyperdeck_integrations::claude_transcript::ClaudeTranscript;
use hyperdeck_integrations::discord::{DiscordFavorites, DiscordMonitor};
use hyperdeck_integrations::llamaswap::LlamaSwapMonitor;
use hyperdeck_integrations::sessions::WorkFeed;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::app_state::AppState;
use crate::routes_core::read_bounded_body;

// ---- Discord ----

pub async fn get_discord(State(state): State<AppState>) -> Response {
    let cfg = state.cfg.get();
    Json(json!({
        "enabled": cfg.discord.enabled,
        "snapshot": state.discord.snapshot(),
        "control": DiscordMonitor::control_allowed(&cfg, None),
        "share": DiscordMonitor::share_wanted(&cfg),
        "shareState": DiscordMonitor::share_state_wanted(&cfg),
        "joinControl": DiscordMonitor::control_allowed(&cfg, Some("join")),
        "widgetControl": DiscordMonitor::widget_control(&cfg),
        "chat": DiscordMonitor::chat_wanted(&cfg),
        "chatUnread": state.discord.chat_unread(),
    }))
    .into_response()
}

#[derive(Deserialize)]
pub struct DiscordShareQuery {
    pub apps: Option<bool>,
}

pub async fn get_discord_share(
    State(state): State<AppState>,
    Query(q): Query<DiscordShareQuery>,
) -> Response {
    Json(state.discord.share_state_json(q.apps == Some(true))).into_response()
}

#[derive(Deserialize)]
pub struct DiscordShareActQuery {
    pub pid: Option<i32>,
}

pub async fn post_discord_share(
    State(state): State<AppState>,
    Path(action): Path<String>,
    Query(q): Query<DiscordShareActQuery>,
) -> Response {
    match state.discord.share_act_async(&action, q.pid).await {
        Some(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err.error, "code": err.code })),
        )
            .into_response(),
        None => Json(json!({ "ok": true })).into_response(),
    }
}

#[derive(Deserialize)]
pub struct DiscordChatQuery {
    pub guild: Option<String>,
    pub picker: Option<bool>,
}

pub async fn get_discord_chat(
    State(state): State<AppState>,
    Query(q): Query<DiscordChatQuery>,
) -> Response {
    Json(
        state
            .discord
            .chat_async(q.guild.as_deref(), q.picker == Some(true))
            .await,
    )
    .into_response()
}

#[derive(Deserialize)]
pub struct DiscordChannelQuery {
    pub channel: Option<String>,
}

pub async fn post_discord_chat_choose(
    State(state): State<AppState>,
    Query(q): Query<DiscordChannelQuery>,
) -> Response {
    match state.discord.chat_choose(q.channel.as_deref()) {
        Some(err) => (StatusCode::BAD_REQUEST, Json(json!({ "error": err }))).into_response(),
        None => Json(json!({ "ok": true })).into_response(),
    }
}

pub async fn post_discord_chat_open(State(state): State<AppState>) -> Response {
    match state.discord.chat_open_async().await {
        Some(err) => (StatusCode::BAD_REQUEST, Json(json!({ "error": err }))).into_response(),
        None => Json(json!({ "ok": true })).into_response(),
    }
}

#[derive(Deserialize)]
pub struct DiscordImgQuery {
    pub kind: String,
    pub id: String,
    pub hash: String,
}

pub async fn get_discord_img(
    State(state): State<AppState>,
    Query(q): Query<DiscordImgQuery>,
) -> Response {
    let Some((data, mime)) = state.discord.image_async(&q.kind, &q.id, &q.hash).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mut resp = Response::new(Body::from(data));
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    resp
}

pub async fn post_discord_action(
    State(state): State<AppState>,
    Path(action): Path<String>,
    Query(q): Query<DiscordChannelQuery>,
) -> Response {
    match state.discord.act_async(&action, q.channel.as_deref()).await {
        Some(err) => (StatusCode::BAD_REQUEST, Json(json!({ "error": err }))).into_response(),
        None => Json(json!({ "ok": true })).into_response(),
    }
}

#[derive(Deserialize)]
pub struct DiscordFavQuery {
    pub kind: Option<String>,
    pub id: Option<String>,
    pub on: Option<bool>,
    pub version: Option<String>,
}

pub async fn post_widget_discord_favorite(
    State(state): State<AppState>,
    Path((page_id, widget_id)): Path<(String, String)>,
    Query(q): Query<DiscordFavQuery>,
) -> Response {
    let Ok(expected) = q.version.as_deref().unwrap_or("").trim().parse::<i64>() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "version is missing" })),
        )
            .into_response();
    };
    let res = {
        let _lock = state.icon_commit.lock().unwrap();
        DiscordFavorites::apply(
            &state.cfg,
            &page_id,
            &widget_id,
            q.kind.as_deref(),
            q.id.as_deref(),
            q.on.unwrap_or(true),
            |k, id| state.discord.knows(k, id),
            Some(expected),
        )
    };
    match res.status {
        200 => {
            state.state_signal.poke();
            Json(json!({ "version": res.version })).into_response()
        }
        404 => (StatusCode::NOT_FOUND, Json(json!({ "error": res.error }))).into_response(),
        409 => (StatusCode::CONFLICT, Json(json!({ "error": res.error }))).into_response(),
        _ => (StatusCode::BAD_REQUEST, Json(json!({ "error": res.error }))).into_response(),
    }
}

// ---- Work, Quotas, LlamaSwap ----

pub async fn get_work(State(state): State<AppState>) -> Response {
    let gh = state.github.snapshot();
    let cfg = state.cfg.get();
    let work = WorkFeed::build(
        &state.sessions,
        gh.as_ref(),
        Some(&cfg.work_buddy),
        WorkBuddyHook::installed_cached(),
    );
    Json(work).into_response()
}

#[derive(Deserialize)]
pub struct WorkConvQuery {
    pub id: String,
}

pub async fn get_work_conversation(
    State(state): State<AppState>,
    Query(q): Query<WorkConvQuery>,
) -> Response {
    let (rows, claude_dir) = state.sessions.conversation_source(&q.id);
    let enabled = state.cfg.get().claude.share_conversation;
    Json(ClaudeTranscript::for_phone(
        enabled,
        &rows,
        &q.id,
        claude_dir.as_deref(),
    ))
    .into_response()
}

pub async fn get_quotas(State(state): State<AppState>) -> Response {
    Json(json!({
        "providers": state.quotas.snapshot(),
        "overview": state.quotas.overview(),
    }))
    .into_response()
}

pub async fn get_llamaswap(State(state): State<AppState>) -> Response {
    let (snap_opt, inflight) = state.llamaswap.read_for_phone();
    let Some(s) = snap_opt else {
        return Json(json!({
            "connected": false,
            "configured": state.llamaswap.has_address(),
            "error": Value::Null,
        }))
        .into_response();
    };
    let view = LlamaSwapMonitor::inflight_view(&inflight);
    Json(json!({
        "connected": s.connected,
        "error": s.error,
        "version": s.version,
        "loadedModels": s.loaded_models,
        "genTps": s.gen_tps,
        "todayRequests": s.today_requests,
        "todayInputTokens": s.today_input_tokens,
        "todayOutputTokens": s.today_output_tokens,
        "lastRequestAt": s.last_request_at,
        "inflight": view.len(),
        "inflightRequests": view,
    }))
    .into_response()
}

// ---- Approvals & AI Agent Hooks ----

pub async fn get_approvals(State(state): State<AppState>) -> Response {
    Json(json!({
        "items": state.approvals.snapshot(),
        "now": state.approvals.agent_now(),
    }))
    .into_response()
}

#[derive(Deserialize)]
pub struct DecideQuery {
    pub decision: String,
    pub value: Option<String>,
}

pub async fn post_approval_decide(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<DecideQuery>,
) -> Response {
    if state
        .approvals
        .decide(&id, &q.decision, q.value.as_deref())
    {
        StatusCode::OK.into_response()
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

async fn read_hook_json(body: Body) -> Option<Value> {
    let bytes = read_bounded_body(body, 256 * 1024).await?;
    serde_json::from_slice::<Value>(&bytes).ok()
}

fn hook_response(val: Option<Value>) -> Response {
    match val {
        Some(v) => Json(v).into_response(),
        None => (StatusCode::OK, "").into_response(),
    }
}

pub async fn post_hook_claude_permission(State(state): State<AppState>, body: Body) -> Response {
    let Some(input) = read_hook_json(body).await else {
        return (StatusCode::OK, "").into_response();
    };
    let cancel = CancelToken::new();
    let _drop_guard = CancelOnDrop(cancel.clone());
    let out = ClaudeHook::handle(
        &input,
        &state.cfg,
        &state.approvals,
        &state.sessions,
        state.idle.as_ref(),
        cancel,
    )
    .await;
    hook_response(out)
}

pub async fn post_hook_claude_stop(State(state): State<AppState>, body: Body) -> Response {
    let Some(input) = read_hook_json(body).await else {
        return (StatusCode::OK, "").into_response();
    };
    let cancel = CancelToken::new();
    let _drop_guard = CancelOnDrop(cancel.clone());
    let out = ClaudeHook::handle_stop(
        &input,
        &state.cfg,
        &state.approvals,
        Some(&state.sessions),
        state.idle.as_ref(),
        cancel,
    )
    .await;
    hook_response(out)
}

pub async fn post_hook_claude_continued(State(state): State<AppState>, body: Body) -> Response {
    if let Some(input) = read_hook_json(body).await {
        ClaudeHook::continued(&input, &state.approvals);
    }
    (StatusCode::OK, "").into_response()
}

pub async fn post_hook_workbuddy_permission(State(state): State<AppState>, body: Body) -> Response {
    let Some(input) = read_hook_json(body).await else {
        return (StatusCode::OK, "").into_response();
    };
    let cancel = CancelToken::new();
    let _drop_guard = CancelOnDrop(cancel.clone());
    let out = ClaudeHook::handle_workbuddy(
        &input,
        &state.cfg,
        &state.approvals,
        &state.sessions,
        state.idle.as_ref(),
        cancel,
    )
    .await;
    hook_response(out)
}

pub async fn post_hook_codex_permission(State(state): State<AppState>, body: Body) -> Response {
    let Some(input) = read_hook_json(body).await else {
        return (StatusCode::OK, "").into_response();
    };
    let cancel = CancelToken::new();
    let _drop_guard = CancelOnDrop(cancel.clone());
    let out = CodexHook::handle(
        &input,
        &state.cfg,
        &state.approvals,
        &state.sessions,
        state.idle.as_ref(),
        cancel,
    )
    .await;
    hook_response(out)
}

pub async fn post_hook_cursor_permission(State(state): State<AppState>, body: Body) -> Response {
    let Some(input) = read_hook_json(body).await else {
        return (StatusCode::OK, "").into_response();
    };
    let cancel = CancelToken::new();
    let _drop_guard = CancelOnDrop(cancel.clone());
    let out = CursorHook::handle(&input, &state.cfg, &state.approvals, &state.sessions, cancel).await;
    hook_response(out)
}

pub async fn post_hook_pi_permission(State(state): State<AppState>, body: Body) -> Response {
    let Some(input) = read_hook_json(body).await else {
        return (StatusCode::OK, "").into_response();
    };
    let cancel = CancelToken::new();
    let _drop_guard = CancelOnDrop(cancel.clone());
    let out = PiHook::handle(&input, &state.cfg, &state.approvals, &state.sessions, cancel).await;
    hook_response(out)
}

fn hook_config_result(err: Option<String>) -> Response {
    match err {
        Some(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))).into_response(),
        None => StatusCode::OK.into_response(),
    }
}

pub async fn get_claude_hook(State(state): State<AppState>) -> Response {
    let targets = ClaudeHook::all_targets(&state.cfg.get().claude);
    Json(json!({
        "installed": targets.iter().any(|t| t.installed),
        "path": ClaudeHook::settings_path().to_string_lossy(),
        "paths": targets,
    }))
    .into_response()
}

pub async fn post_claude_hook(State(state): State<AppState>) -> Response {
    let c = state.cfg.get().claude;
    hook_config_result(ClaudeHook::configure_all(true, state.local_port, &c))
}

pub async fn delete_claude_hook(State(state): State<AppState>) -> Response {
    let c = state.cfg.get().claude;
    hook_config_result(ClaudeHook::configure_all(false, state.local_port, &c))
}

pub async fn get_codex_hook() -> Response {
    Json(json!({
        "installed": CodexHook::installed(),
        "path": CodexHook::hooks_path().to_string_lossy(),
    }))
    .into_response()
}

pub async fn post_codex_hook(State(state): State<AppState>) -> Response {
    let timeout = state.cfg.get().claude.timeout_sec;
    hook_config_result(CodexHook::configure(true, state.local_port, timeout))
}

pub async fn delete_codex_hook(State(state): State<AppState>) -> Response {
    let timeout = state.cfg.get().claude.timeout_sec;
    hook_config_result(CodexHook::configure(false, state.local_port, timeout))
}

pub async fn get_cursor_hook(State(state): State<AppState>) -> Response {
    Json(CursorHook::status(state.cfg.get().cursor.watch_wsl)).into_response()
}

pub async fn post_cursor_hook(State(state): State<AppState>) -> Response {
    let cfg = state.cfg.get();
    hook_config_result(CursorHook::configure_all(
        true,
        state.local_port,
        cfg.claude.timeout_sec,
        cfg.cursor.watch_wsl,
    ))
}

pub async fn delete_cursor_hook(State(state): State<AppState>) -> Response {
    let cfg = state.cfg.get();
    hook_config_result(CursorHook::configure_all(
        false,
        state.local_port,
        cfg.claude.timeout_sec,
        cfg.cursor.watch_wsl,
    ))
}

pub async fn get_workbuddy_hook() -> Response {
    Json(json!({
        "installed": WorkBuddyHook::installed(),
        "path": WorkBuddyHook::settings_path().to_string_lossy(),
    }))
    .into_response()
}

pub async fn post_workbuddy_hook(State(state): State<AppState>) -> Response {
    let timeout = state.cfg.get().work_buddy.timeout_sec;
    hook_config_result(WorkBuddyHook::configure(true, state.local_port, timeout))
}

pub async fn delete_workbuddy_hook(State(state): State<AppState>) -> Response {
    let timeout = state.cfg.get().work_buddy.timeout_sec;
    hook_config_result(WorkBuddyHook::configure(false, state.local_port, timeout))
}

pub async fn get_pi_hook() -> Response {
    let targets = PiHook::targets(None, None);
    let installed = targets.iter().any(|t| t.installed);
    let path = targets
        .iter()
        .find(|t| t.installed)
        .or_else(|| targets.first())
        .map(|t| t.path.clone())
        .unwrap_or_default();
    Json(json!({
        "installed": installed,
        "path": path,
        "paths": targets,
    }))
    .into_response()
}

pub async fn post_pi_hook(State(state): State<AppState>) -> Response {
    let timeout = state.cfg.get().claude.timeout_sec;
    hook_config_result(PiHook::configure_all(
        true,
        state.local_port,
        timeout,
        None,
        None,
    ))
}

pub async fn delete_pi_hook(State(state): State<AppState>) -> Response {
    let timeout = state.cfg.get().claude.timeout_sec;
    hook_config_result(PiHook::configure_all(
        false,
        state.local_port,
        timeout,
        None,
        None,
    ))
}

// ---- Media, Lyrics, Spotify, Plex ----

pub async fn get_art(State(state): State<AppState>) -> Response {
    let Some(art) = state.media.art() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mut resp = Response::new(Body::from(art.bytes));
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(art.mime));
    resp
}

pub async fn get_media(State(state): State<AppState>) -> Response {
    let shown = state
        .control_deck
        .effective_media(state.media.snapshot());
    Json(json!({ "media": shown })).into_response()
}

#[derive(Deserialize)]
pub struct MediaActionQuery {
    pub ms: Option<i64>,
}

pub async fn post_media_action(
    State(state): State<AppState>,
    Path(action): Path<String>,
    Query(q): Query<MediaActionQuery>,
) -> Response {
    let (ok, media) = state
        .control_deck
        .with_media_focus(|| async {
            let sys = state.media.snapshot();
            if let Some(radio_ok) = state
                .control_deck
                .try_control_radio_media_locked(&action, sys.clone())
                .await
            {
                let shown = state
                    .control_deck
                    .effective_media(state.media.snapshot());
                return (radio_ok, shown);
            }
            let starting = action == "next"
                || action == "prev"
                || (action == "playpause" && sys.is_none_or(|m| !m.playing));
            let ok = state.media.control(&action, q.ms).await;
            if ok && starting {
                state.control_deck.stop_all_radios(None, true);
            }
            let shown = state
                .control_deck
                .effective_media(state.media.snapshot());
            (ok, shown)
        })
        .await;
    state.state_signal.poke();
    if ok {
        Json(json!({ "ok": true, "media": media })).into_response()
    } else {
        StatusCode::BAD_REQUEST.into_response()
    }
}

#[derive(Deserialize)]
pub struct LyricsQuery {
    pub widget: Option<String>,
}

pub async fn get_lyrics(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<LyricsQuery>,
) -> Response {
    let dev = headers
        .get("x-phonebox-device")
        .or_else(|| headers.get("x-hyperdeck-device"))
        .or_else(|| headers.get("x-deskbox-device"))
        .and_then(|v| v.to_str().ok());
    let snap = state
        .control_deck
        .effective_media(state.media.snapshot());
    let shown = snap.filter(|m| m.app != "Internet Radio");
    let res = state
        .lyrics
        .for_track(shown.as_ref(), dev, q.widget.as_deref())
        .await;
    Json(res).into_response()
}

pub async fn get_spotify_state(State(state): State<AppState>) -> Response {
    Json(state.spotify.snapshot().await).into_response()
}

#[derive(Deserialize)]
pub struct ControlIdQuery {
    pub id: Option<String>,
}

pub async fn post_spotify_action(
    State(state): State<AppState>,
    Path(action): Path<String>,
    Query(q): Query<ControlIdQuery>,
) -> Response {
    let res = if action == "play-queued" || action == "playlist" {
        state
            .control_deck
            .with_media_focus(|| async {
                let r = state.spotify.act(&action, q.id.as_deref()).await;
                if r.ok {
                    state.control_deck.stop_all_radios(None, true);
                }
                r
            })
            .await
    } else {
        state.spotify.act(&action, q.id.as_deref()).await
    };
    Json(res).into_response()
}

pub async fn get_spotify_connect(State(state): State<AppState>) -> Response {
    match state.spotify.begin() {
        Ok(url) => Json(json!({
            "url": url,
            "redirectUri": state.spotify.redirect_uri(),
        }))
        .into_response(),
        Err(error) => (StatusCode::BAD_REQUEST, Json(json!({ "error": error }))).into_response(),
    }
}

pub async fn post_spotify_disconnect(State(state): State<AppState>) -> Response {
    let _ = state.spotify.disconnect().await;
    StatusCode::OK.into_response()
}

#[derive(Deserialize)]
pub struct SpotifyCallbackQuery {
    pub state: Option<String>,
    pub code: Option<String>,
}

pub async fn get_spotify_callback(
    State(state): State<AppState>,
    Query(q): Query<SpotifyCallbackQuery>,
) -> Response {
    let (Some(st), Some(code)) = (q.state, q.code) else {
        return (
            StatusCode::BAD_REQUEST,
            "Spotify sign-in expired or was refused. Start again from desktop settings.",
        )
            .into_response();
    };
    match state.spotify.complete(&st, &code).await {
        Ok(true) => (
            StatusCode::OK,
            "Spotify connected. Return to HyperDeck settings; this tab can be closed.",
        )
            .into_response(),
        _ => (
            StatusCode::BAD_REQUEST,
            "Spotify sign-in expired or was refused. Start again from desktop settings.",
        )
            .into_response(),
    }
}

pub async fn get_plex_state(State(state): State<AppState>) -> Response {
    Json(state.plex.snapshot().await).into_response()
}

pub async fn post_plex_action(
    State(state): State<AppState>,
    Path(action): Path<String>,
    Query(q): Query<ControlIdQuery>,
) -> Response {
    let res = if action == "play-queued" || action == "playlist" {
        state
            .control_deck
            .with_media_focus(|| async {
                let r = state.plex.act(&action, q.id.as_deref()).await;
                if r.ok {
                    state.control_deck.stop_all_radios(None, true);
                }
                r
            })
            .await
    } else {
        state.plex.act(&action, q.id.as_deref()).await
    };
    Json(res).into_response()
}

pub async fn get_plex_check(State(state): State<AppState>) -> Response {
    Json(state.plex.check().await).into_response()
}

pub async fn get_plex_playlists(State(state): State<AppState>) -> Response {
    Json(state.plex.playlists().await).into_response()
}

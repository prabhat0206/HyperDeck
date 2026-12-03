use axum::body::Body;
use axum::extract::ws::{Message, WebSocket};
use axum::extract::{Path, Query, State, WebSocketUpgrade};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use hyperdeck_core::config::{HomeAssistantConfig, MqttConfig, ObsConfig, RuleConfig};
use hyperdeck_extras::home_assistant::HomeAssistant;
use hyperdeck_extras::mqtt::MqttConnection;
use hyperdeck_extras::obs::ObsMonitor;
use hyperdeck_extras::radio::{RadioBrowserDirectory, RadioCheckItem};
use hyperdeck_extras::slack::SlackMonitor;
use hyperdeck_extras::steam::{OtherGames, SteamPick};
use serde::Deserialize;
use serde_json::json;

use crate::app_state::AppState;

fn device_hdr(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("x-phonebox-device")
        .or_else(|| headers.get("x-hyperdeck-device"))
        .or_else(|| headers.get("x-deskbox-device"))
        .and_then(|v| v.to_str().ok())
}

// ---- Control Deck ----

#[derive(Deserialize)]
pub struct ControlsStateQuery {
    pub levels: Option<String>,
}

pub async fn get_controls_state(
    State(state): State<AppState>,
    Query(q): Query<ControlsStateQuery>,
) -> Response {
    let want_levels = q
        .levels
        .as_deref()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    Json(state.control_deck.snapshot(want_levels).await).into_response()
}

pub async fn get_controls_levels(State(state): State<AppState>) -> Response {
    Json(state.control_deck.levels()).into_response()
}

#[derive(Deserialize)]
pub struct ControlsCommandQuery {
    pub id: Option<String>,
    pub op: Option<String>,
    pub direction: Option<String>,
    pub value: Option<i32>,
    pub muted: Option<bool>,
    pub lease: Option<String>,
}

pub async fn post_controls_command(
    State(state): State<AppState>,
    Path(kind): Path<String>,
    Query(q): Query<ControlsCommandQuery>,
) -> Response {
    let res = state
        .control_deck
        .act(
            &kind,
            q.id.as_deref(),
            q.op.as_deref(),
            q.direction.as_deref(),
            q.value,
            q.muted,
            q.lease.as_deref(),
        )
        .await;
    Json(res).into_response()
}

pub async fn get_controls_listen() -> Response {
    // macOS has no system loopback audio capture in ControlDeck.cs (Windows/Linux only)
    StatusCode::FORBIDDEN.into_response()
}

pub async fn post_controls_capture(State(state): State<AppState>) -> Response {
    match state.control_deck.capture_profile() {
        Ok(p) => Json(p).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))).into_response(),
    }
}

pub async fn get_controls_task_output(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let mut resp = Response::new(Body::from(state.control_deck.task_output(&id)));
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    resp
}

#[derive(Deserialize)]
pub struct IdQuery {
    pub id: Option<String>,
}

pub async fn get_controls_radio_logo(
    State(state): State<AppState>,
    Query(q): Query<IdQuery>,
) -> Response {
    let Some(id) = q.id.as_deref().filter(|s| !s.trim().is_empty()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(logo) = state.control_deck.radio_logo(id).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mut resp = Response::new(Body::from(logo.bytes));
    if let Ok(hv) = HeaderValue::from_str(&logo.mime) {
        resp.headers_mut().insert(header::CONTENT_TYPE, hv);
    }
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(if logo.is_fallback {
            "no-store"
        } else {
            "public, max-age=3600"
        }),
    );
    resp.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'"),
    );
    resp
}

pub async fn get_controls_obs(State(state): State<AppState>) -> Response {
    Json(state.obs.deck_snapshot().await).into_response()
}

#[derive(Deserialize)]
pub struct ObsDeckActQuery {
    pub id: Option<String>,
    pub value: Option<f64>,
    pub enabled: Option<bool>,
}

pub async fn post_controls_obs(
    State(state): State<AppState>,
    Path(action): Path<String>,
    Query(q): Query<ObsDeckActQuery>,
) -> Response {
    match state
        .obs
        .deck_act(&action, q.id.as_deref(), q.value, q.enabled)
        .await
    {
        None => Json(json!({ "ok": true })).into_response(),
        Some(err) => Json(json!({ "ok": false, "error": err })).into_response(),
    }
}

pub async fn get_radio_countries() -> Response {
    match RadioBrowserDirectory::get_countries().await {
        Ok(countries) => Json(json!({ "countries": countries })).into_response(),
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "ok": false, "error": err })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
pub struct RadioStationsQuery {
    pub country: Option<String>,
    pub limit: Option<usize>,
}

pub async fn get_radio_stations(Query(q): Query<RadioStationsQuery>) -> Response {
    match RadioBrowserDirectory::get_stations_by_country(
        q.country.as_deref().unwrap_or(""),
        q.limit.unwrap_or(40),
    )
    .await
    {
        Ok(stations) => Json(json!({ "stations": stations })).into_response(),
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "ok": false, "error": err })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
pub struct RadioCheckPayload {
    #[serde(default)]
    pub stations: Vec<RadioCheckItem>,
}

pub async fn post_radio_check(Json(body): Json<RadioCheckPayload>) -> Response {
    let results = RadioBrowserDirectory::check_streams(&body.stations).await;
    Json(json!({ "results": results })).into_response()
}

// ---- Calendar, Feeds, Photos, Immich, Cameras ----

pub async fn get_calendar(State(state): State<AppState>) -> Response {
    Json(state.calendar.snapshot()).into_response()
}

pub async fn get_feeds(State(state): State<AppState>) -> Response {
    let s = state.feeds.snapshot();
    Json(json!({
        "items": s.items,
        "updated": s.updated,
        "errors": s.errors,
        "canOpen": state.feeds.open_allowed(),
    }))
    .into_response()
}

pub async fn post_feeds_open(
    State(state): State<AppState>,
    Query(q): Query<IdQuery>,
) -> Response {
    match state.feeds.open(q.id.as_deref().unwrap_or("")).await {
        Some(err) => (StatusCode::BAD_REQUEST, Json(json!({ "error": err }))).into_response(),
        None => Json(json!({ "ok": true })).into_response(),
    }
}

pub async fn get_photos(State(state): State<AppState>) -> Response {
    let (ids, error, scanning) = state.photos.list();
    Json(json!({ "ids": ids, "error": error, "scanning": scanning })).into_response()
}

pub async fn get_photo_item(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let (bytes, mime, error) = state.photos.photo(&id).await;
    let Some(bytes) = bytes else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": error }))).into_response();
    };
    let mut resp = Response::new(Body::from(bytes));
    if let Some(ref m) = mime {
        if let Ok(hv) = HeaderValue::from_str(m) {
            resp.headers_mut().insert(header::CONTENT_TYPE, hv);
        }
    }
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=86400"),
    );
    resp
}

#[derive(Deserialize)]
pub struct ImmichAlbumsReq {
    pub url: Option<String>,
    pub key: Option<String>,
}

pub async fn post_immich_albums(
    State(state): State<AppState>,
    Json(body): Json<ImmichAlbumsReq>,
) -> Response {
    let (albums, error) = state
        .photos
        .immich_albums(body.url.as_deref(), body.key.as_deref())
        .await;
    match albums {
        Some(a) => Json(json!({ "albums": a })).into_response(),
        None => Json(json!({ "error": error })).into_response(),
    }
}

#[derive(Deserialize)]
pub struct CameraQuery {
    pub widget: Option<String>,
    pub fresh: Option<String>,
}

pub async fn get_camera(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<CameraQuery>,
) -> Response {
    let fresh = q
        .fresh
        .as_deref()
        .is_some_and(|v| v == "true" || v == "1");
    let (status, jpeg, cam_state) = state
        .cameras
        .frame(device_hdr(&headers), q.widget.as_deref(), fresh);
    let mut resp = if status == 204 {
        StatusCode::NO_CONTENT.into_response()
    } else if let Some(bytes) = jpeg {
        let mut r = Response::new(Body::from(bytes));
        r.headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg"));
        r
    } else {
        let sc = StatusCode::from_u16(status).unwrap_or(StatusCode::SERVICE_UNAVAILABLE);
        (sc, Json(json!({ "state": cam_state }))).into_response()
    };
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp
}

// ---- Docker ----

pub async fn get_docker(State(state): State<AppState>) -> Response {
    Json(json!({
        "snapshot": state.docker.snapshot_async().await,
        "control": state.docker.control_allowed(),
    }))
    .into_response()
}

pub async fn post_docker_act(
    State(state): State<AppState>,
    Path((id, action)): Path<(String, String)>,
) -> Response {
    match state.docker.act_async(&id, &action).await {
        Some(error) => (StatusCode::BAD_REQUEST, Json(json!({ "error": error }))).into_response(),
        None => Json(json!({ "ok": true })).into_response(),
    }
}

// ---- Home Assistant ----

#[derive(Deserialize)]
pub struct HaIdsQuery {
    pub ids: Option<String>,
}

pub async fn get_ha_states(
    State(state): State<AppState>,
    Query(q): Query<HaIdsQuery>,
) -> Response {
    let ids: Vec<String> = q
        .ids
        .as_deref()
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    Json(state.ha.states(&ids).await).into_response()
}

pub async fn post_ha_toggle(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    match state.ha.toggle(&id).await {
        Some(error) => (StatusCode::BAD_REQUEST, Json(json!({ "error": error }))).into_response(),
        None => Json(json!({ "ok": true })).into_response(),
    }
}

pub async fn get_ha_entities(State(state): State<AppState>) -> Response {
    Json(state.ha.list_entities().await).into_response()
}

pub async fn get_ha_dashboards(State(state): State<AppState>) -> Response {
    Json(state.ha.list_dashboards().await).into_response()
}

pub async fn post_ha_test(Json(body): Json<HomeAssistantConfig>) -> Response {
    let result = HomeAssistant::test_connection(
        body.url.as_deref().unwrap_or(""),
        body.token.as_deref().unwrap_or(""),
    )
    .await;
    Json(json!({ "result": result })).into_response()
}

// ---- MQTT ----

pub async fn get_mqtt_status(State(state): State<AppState>) -> Response {
    Json(state.mqtt_conn.status()).into_response()
}

#[derive(Deserialize)]
pub struct MqttActionQuery {
    pub widget: Option<String>,
    pub value: Option<String>,
}

pub async fn post_mqtt_action(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<MqttActionQuery>,
) -> Response {
    match state
        .mqtt_actions
        .run_async(
            device_hdr(&headers),
            q.widget.as_deref(),
            &id,
            q.value.as_deref(),
        )
        .await
    {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(refused) => {
            let sc = StatusCode::from_u16(refused.status).unwrap_or(StatusCode::BAD_REQUEST);
            (
                sc,
                Json(json!({ "error": refused.error, "code": refused.code })),
            )
                .into_response()
        }
    }
}

pub async fn post_mqtt_test(
    State(state): State<AppState>,
    Json(mut body): Json<MqttConfig>,
) -> Response {
    let stored = state.cfg.get().mqtt;
    if body.password.is_none() && stored.password.is_some() {
        let mut fake = state.cfg.get();
        fake.mqtt = body.clone();
        if MqttConfig::keep_password(&mut fake, &stored) {
            body = fake.mqtt;
        }
    }
    body.enabled = true;
    Json(MqttConnection::test_connection(&body).await).into_response()
}

// ---- OBS ----

pub async fn get_obs(State(state): State<AppState>) -> Response {
    let cfg = state.cfg.get();
    let control = cfg.widgets(true).into_iter().any(|w| {
        (w.widget_type == "obs" || w.widget_type.starts_with("obs-"))
            && w.opt_bool("control") == Some(true)
    });
    Json(json!({
        "enabled": cfg.obs.enabled,
        "snapshot": state.obs.snapshot(),
        "control": control,
    }))
    .into_response()
}

#[derive(Deserialize)]
pub struct ObsSceneQuery {
    pub scene: Option<String>,
}

pub async fn post_obs_action(
    State(state): State<AppState>,
    Path(action): Path<String>,
    Query(q): Query<ObsSceneQuery>,
) -> Response {
    match state.obs.act(&action, q.scene.as_deref()).await {
        Some(error) => (StatusCode::BAD_REQUEST, Json(json!({ "error": error }))).into_response(),
        None => Json(json!({ "ok": true })).into_response(),
    }
}

pub async fn post_obs_test(Json(body): Json<ObsConfig>) -> Response {
    let res = ObsMonitor::test_connection(&body.url, body.password.as_deref().unwrap_or("")).await;
    Json(json!({ "result": res })).into_response()
}

// ---- App Console, Steam, Slack, Batteries ----

#[derive(Deserialize)]
pub struct WidgetQuery {
    pub widget: Option<String>,
}

pub async fn get_console(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<WidgetQuery>,
) -> Response {
    let (st, body) = state
        .app_console
        .state(device_hdr(&headers), q.widget.as_deref());
    let code = StatusCode::from_u16(st).unwrap_or(StatusCode::OK);
    (code, Json(body)).into_response()
}

#[derive(Deserialize)]
pub struct ConsoleActQuery {
    pub widget: Option<String>,
    pub times: Option<i32>,
}

pub async fn post_console_act(
    State(state): State<AppState>,
    Path((_profile, _slot)): Path<(String, String)>,
    headers: HeaderMap,
    Query(q): Query<ConsoleActQuery>,
) -> Response {
    let (st, err) = state
        .app_console
        .act(device_hdr(&headers), q.widget.as_deref());
    let _ = q.times;
    let code = StatusCode::from_u16(st).unwrap_or(StatusCode::CONFLICT);
    (code, Json(json!({ "error": err }))).into_response()
}

pub async fn get_steam(State(state): State<AppState>) -> Response {
    let current = state.cfg.get();
    let widgets = current.widgets(true);
    let include_friends = widgets.iter().any(|w| w.widget_type == "steam");
    let include_offline = widgets
        .iter()
        .any(|w| w.widget_type == "steam" && w.opt_bool("offline") == Some(true));
    let include_activity = widgets.iter().any(|w| w.widget_type == "steam-activity");
    Json(json!({
        "enabled": current.steam.enabled,
        "snapshot": state.steam.snapshot(include_friends, include_offline, include_activity),
    }))
    .into_response()
}

#[derive(Deserialize)]
pub struct RequiredIdQuery {
    pub id: String,
}

pub async fn get_steam_avatar(
    State(state): State<AppState>,
    Query(q): Query<RequiredIdQuery>,
) -> Response {
    let Some((bytes, mime)) = state.steam.avatar(&q.id).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mut resp = Response::new(Body::from(bytes));
    if let Ok(hv) = HeaderValue::from_str(&mime) {
        resp.headers_mut().insert(header::CONTENT_TYPE, hv);
    }
    resp
}

pub async fn get_steam_library(State(state): State<AppState>) -> Response {
    let v = state.steam_library.view();
    Json(json!({
        "enabled": v.enabled,
        "found": v.found,
        "error": v.error,
        "running": v.running,
        "games": v.games,
        "others": OtherGames::list(),
    }))
    .into_response()
}

pub async fn get_steam_games(State(state): State<AppState>) -> Response {
    let list: Vec<SteamPick> = state.steam_library.installed();
    Json(list).into_response()
}

pub async fn get_steam_cover(
    State(state): State<AppState>,
    Query(q): Query<IdQuery>,
) -> Response {
    let Some(id) = q.id.as_deref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if id.starts_with("x:") {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(path) = state.steam_library.cover_path(id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok(bytes) = tokio::fs::read(&path).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if bytes.len() > (4 << 20) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let mime = if path
        .to_string_lossy()
        .to_ascii_lowercase()
        .ends_with(".png")
    {
        "image/png"
    } else {
        "image/jpeg"
    };
    let mut resp = Response::new(Body::from(bytes));
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=86400"),
    );
    resp
}

#[derive(Deserialize)]
pub struct SteamLaunchQuery {
    pub id: Option<String>,
    pub widget: Option<String>,
}

pub async fn post_steam_launch(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<SteamLaunchQuery>,
) -> Response {
    let id = q.id.as_deref().unwrap_or("");
    let dev = device_hdr(&headers);
    if id.starts_with("x:") {
        let (code, err) = OtherGames::launch_refused(&state.cfg.get(), dev, q.widget.as_deref());
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err, "code": code })),
        )
            .into_response();
    }
    match state
        .steam_library
        .launch(dev, q.widget.as_deref(), id)
        .await
    {
        Some((code, err)) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err, "code": code })),
        )
            .into_response(),
        None => Json(json!({ "ok": true })).into_response(),
    }
}

pub async fn get_slack(State(state): State<AppState>) -> Response {
    let current = state.cfg.get();
    let mut resp = Json(json!({
        "enabled": current.slack.enabled,
        "snapshot": state.slack.snapshot(SlackMonitor::text_wanted(&current)),
    }))
    .into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

pub async fn get_slack_scopes(State(state): State<AppState>) -> Response {
    let mut resp = Json(json!({ "extraScopes": state.slack.extra_scopes() })).into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

pub async fn get_batteries(State(state): State<AppState>) -> Response {
    Json(json!({ "devices": state.device_batteries.snapshot() })).into_response()
}

// ---- Charge Guard, Rules, Stocks, Guba, Spectrum, PhoneMic ----

pub async fn get_charge(State(state): State<AppState>) -> Response {
    Json(state.charge_guard.status()).into_response()
}

#[derive(Deserialize)]
pub struct ActionQuery {
    pub action: String,
}

pub async fn post_charge_test(
    State(state): State<AppState>,
    Query(q): Query<ActionQuery>,
) -> Response {
    if q.action != "on" && q.action != "off" {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "unknown action" })),
        )
            .into_response();
    }
    let charge = state.cfg.get().charge;
    match state.charge_guard.switch(&charge, &q.action).await {
        Some(err) => (StatusCode::BAD_REQUEST, Json(json!({ "error": err }))).into_response(),
        None => Json(json!({ "ok": true })).into_response(),
    }
}

pub async fn post_rules_test(
    State(state): State<AppState>,
    Json(mut rule): Json<RuleConfig>,
) -> Response {
    if !matches!(
        rule.then.as_str(),
        "goto" | "notify" | "push" | "shortcut" | "night"
    ) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "unknown action" })),
        )
            .into_response();
    }
    if rule.then == "night" {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "the night screen requires an active rule" })),
        )
            .into_response();
    }
    if rule.id.trim().is_empty() {
        rule.id = "test".to_string();
    }
    state.rule_engine.test(&rule);
    Json(json!({ "ok": true })).into_response()
}

#[derive(Deserialize)]
pub struct PauseQuery {
    pub minutes: Option<i32>,
}

pub async fn post_rules_pause(
    State(state): State<AppState>,
    Query(q): Query<PauseQuery>,
) -> Response {
    state.rule_engine.pause(q.minutes.unwrap_or(60));
    Json(json!({ "pausedUntil": state.rule_engine.paused_until() })).into_response()
}

pub async fn get_stocks(State(state): State<AppState>) -> Response {
    let has_widget = state
        .cfg
        .get()
        .widgets(true)
        .into_iter()
        .any(|w| w.widget_type == "stocks");
    if !has_widget {
        return StatusCode::NOT_FOUND.into_response();
    }
    let (quotes, updated, error) = state.stocks.snapshot().await;
    Json(json!({ "quotes": quotes, "updated": updated, "error": error })).into_response()
}

#[derive(Deserialize)]
pub struct CodeQuery {
    pub code: Option<String>,
}

pub async fn get_stocks_minutes(
    State(state): State<AppState>,
    Query(q): Query<CodeQuery>,
) -> Response {
    let has_chart = state
        .cfg
        .get()
        .widgets(true)
        .into_iter()
        .any(|w| w.widget_type == "stocks" && w.opt_str("mode") == Some("chart"));
    if !has_chart {
        return StatusCode::NOT_FOUND.into_response();
    }
    let res = state.stocks.minutes(q.code.as_deref().unwrap_or("")).await;
    if res.points.is_none() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": res.error.unwrap_or_else(|| "no data".to_string()) })),
        )
            .into_response();
    }
    Json(json!({
        "points": res.points,
        "prevClose": res.prev_close,
        "date": res.date,
        "updated": res.updated,
        "error": res.error,
    }))
    .into_response()
}

#[derive(Deserialize)]
pub struct GubaQuery {
    pub code: Option<String>,
    pub count: Option<i32>,
}

pub async fn get_guba(
    State(state): State<AppState>,
    Query(q): Query<GubaQuery>,
) -> Response {
    let Some(code) = q.code.as_deref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let has_widget = state.cfg.get().widgets(true).into_iter().any(|w| {
        w.widget_type == "guba" && w.opt_str("code").unwrap_or("002317").trim() == code
    });
    if !has_widget {
        return StatusCode::NOT_FOUND.into_response();
    }
    let (posts, updated, error) = state.guba.latest(Some(code), q.count.unwrap_or(10)).await;
    match posts {
        Some(p) => Json(json!({ "posts": p, "updated": updated, "error": error })).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": error.unwrap_or_else(|| "no data".to_string()) })),
        )
            .into_response(),
    }
}

pub async fn get_spectrum(State(state): State<AppState>) -> Response {
    let shown = state.spectrum.want();
    Json(json!({
        "shown": shown,
        "active": state.spectrum.active(),
        "fps": 30,
        "b": if shown { state.spectrum.frame() } else { None },
    }))
    .into_response()
}

pub async fn get_phone_mic(State(state): State<AppState>) -> Response {
    Json(json!({ "mic": state.phone_mic.snapshot() })).into_response()
}

#[derive(Deserialize)]
pub struct MuteQuery {
    pub muted: Option<bool>,
}

pub async fn post_phone_mic_mute(
    State(state): State<AppState>,
    Query(q): Query<MuteQuery>,
) -> Response {
    let muted = match q.muted {
        Some(m) => {
            state.phone_mic.set_muted(m);
            m
        }
        None => state.phone_mic.toggle(),
    };
    Json(json!({ "muted": muted })).into_response()
}

pub async fn post_phone_mic_setup(State(state): State<AppState>) -> Response {
    let res = state.phone_mic.setup();
    state.state_signal.poke();
    Json(res).into_response()
}

pub async fn ws_phone_mic(State(state): State<AppState>, ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(move |socket| handle_phone_mic_socket(socket, state))
}

struct PhoneMicWsGuard(std::sync::Arc<hyperdeck_extras::console::PhoneMic>);
impl Drop for PhoneMicWsGuard {
    fn drop(&mut self) {
        self.0.on_ws_disconnected();
    }
}

async fn handle_phone_mic_socket(mut socket: WebSocket, state: AppState) {
    state.phone_mic.on_ws_connected();
    state.state_signal.poke();
    let _guard = PhoneMicWsGuard(state.phone_mic.clone());
    let _ = socket
        .send(Message::Text(
            json!({ "type": "status", "mic": state.phone_mic.snapshot() })
                .to_string()
                .into(),
        ))
        .await;

    let mut tick = tokio::time::interval(std::time::Duration::from_millis(250));
    loop {
        tokio::select! {
            _ = tick.tick() => {
                if socket
                    .send(Message::Text(
                        json!({ "type": "status", "mic": state.phone_mic.snapshot() })
                            .to_string()
                            .into(),
                    ))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            msg = socket.recv() => {
                let Some(Ok(m)) = msg else { break };
                match m {
                    Message::Binary(bytes) => {
                        state.phone_mic.push_pcm16(&bytes, None);
                        if state.cfg.get().open_claw.voice.use_phone_mic_for_mac {
                            let _ = state.openclaw_voice.push_pcm16_audio(&bytes);
                        }
                    }
                    Message::Text(txt) => {
                        if let Ok(doc) = serde_json::from_str::<serde_json::Value>(&txt) {
                            match doc.get("type").and_then(|v| v.as_str()) {
                                Some("config") => {
                                    if let Some(hz) = doc.get("sampleRateHz").and_then(|v| v.as_u64()) {
                                        state.phone_mic.set_sample_rate(hz as u32);
                                    }
                                }
                                Some("mute") => {
                                    if let Some(m) = doc.get("muted").and_then(|v| v.as_bool()) {
                                        state.phone_mic.set_muted(m);
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        }
    }
    state.state_signal.poke();
}

pub mod app_state;
pub mod assets;
pub mod gate;
pub mod listeners;
pub mod proxy;
pub mod routes_avatar;
pub mod routes_bridge;
pub mod routes_core;
pub mod routes_extras;
pub mod routes_integrations;
pub mod routes_macos;
pub mod routes_push;
pub mod routes_smart_devices;
pub mod sse;

use axum::middleware;
use axum::routing::{get, post};
use axum::Router;
use hyperdeck_integrations::agent_hooks::{ClaudeHook, CodexHook, CursorHook, PiHook, WorkBuddyHook};

use crate::app_state::AppState;
use crate::gate::{request_gate_middleware, request_timing_middleware};

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/", get(routes_core::get_root))
        .route("/panel", get(routes_core::get_panel_root))
        .route("/panel/", get(routes_core::get_panel_root))
        .route("/panel/{*file}", get(routes_core::get_panel_file))
        .route("/favicon.ico", get(routes_core::get_favicon))
        .route("/logo.svg", get(routes_core::get_logo))
        .route("/icon.png", get(routes_core::get_icon))
        .route("/api/info", get(routes_core::get_info))
        .route("/api/catalog", get(routes_core::get_catalog))
        .route("/api/latency", get(routes_core::get_latency))
        .route("/api/config", get(routes_core::get_config))
        .route(
            "/api/settings",
            get(routes_core::get_settings).put(routes_core::put_settings),
        )
        .route(
            "/api/settings/wallpaper",
            post(routes_core::post_settings_wallpaper)
                .delete(routes_core::delete_settings_wallpaper),
        )
        .route("/api/wallpaper", get(routes_core::get_wallpaper))
        .route(
            "/api/settings/avatar/character",
            post(routes_avatar::post_avatar_character).delete(routes_avatar::delete_avatar_character),
        )
        .route(
            "/api/settings/avatar/background",
            post(routes_avatar::post_avatar_background).delete(routes_avatar::delete_avatar_background),
        )
        .route("/api/avatar/character", get(routes_avatar::get_avatar_character))
        .route("/api/avatar/background", get(routes_avatar::get_avatar_background))
        .route("/api/shortcuts/icon", get(routes_core::get_shortcut_icon))
        .route(
            "/api/settings/shortcut-icon",
            post(routes_core::post_settings_shortcut_icon)
                .delete(routes_core::delete_settings_shortcut_icon),
        )
        .route(
            "/api/widget/{pageId}/{widgetId}/note",
            post(routes_core::post_widget_note),
        )
        .route("/api/phones", get(routes_core::get_phones))
        .route("/api/phone/battery", post(routes_core::post_phone_battery))
        .route("/api/phone/open", post(routes_core::post_phone_open))
        .route("/api/phone/install", post(routes_core::post_phone_install))
        .route("/api/state", get(routes_core::get_state))
        .route("/api/stream", get(sse::get_stream))
        .route(
            "/api/push",
            get(routes_push::get_push_all).delete(routes_push::delete_push_all),
        )
        .route(
            "/api/push/{key}",
            get(routes_push::get_push_key)
                .post(routes_push::set_push_key)
                .put(routes_push::set_push_key)
                .delete(routes_push::delete_push_key),
        )
        .route("/api/notify", post(routes_push::post_notify))
        .route("/api/goto/next", post(routes_push::post_goto_next))
        .route("/api/goto/prev", post(routes_push::post_goto_prev))
        .route("/api/goto/{page}", post(routes_push::post_goto_page))
        .route("/api/refresh", post(routes_push::post_refresh))
        .route("/api/pair", get(routes_core::get_pair))
        .route("/api/pair/start", post(routes_core::post_pair_start))
        .route("/api/pair/cancel", post(routes_core::post_pair_cancel))
        .route("/api/pair/status", get(routes_core::get_pair_status))
        .route("/api/pair/claim", post(routes_core::post_pair_claim))
        .route("/api/lan", get(routes_core::get_lan))
        .route("/api/wake/macs", get(routes_core::get_wake_macs))
        .route("/api/update", get(routes_core::get_update))
        .route("/api/update/check", post(routes_core::post_update_check))
        .route("/api/update/apply", post(routes_core::post_update_apply))
        .route("/api/restart", post(routes_core::post_restart))
        .route("/api/proxy", get(proxy::handle_proxy))
        // Phase 2 native macOS routes (hyperdeck-macos)
        .route("/api/procs", get(routes_macos::get_procs))
        .route("/api/procs/icon", get(routes_macos::get_procs_icon))
        .route("/api/procs/detail", get(routes_macos::get_procs_detail))
        .route("/api/procs/kill", post(routes_macos::post_procs_kill))
        .route("/api/apps", get(routes_macos::get_apps))
        .route("/api/apps/icon", get(routes_macos::get_apps_icon))
        .route("/api/apps/open", post(routes_macos::post_apps_open))
        .route("/api/dock", get(routes_macos::get_dock))
        .route("/api/dock/{action}", post(routes_macos::post_dock_action))
        .route("/api/volume", post(routes_macos::post_volume))
        .route("/api/run/{id}", post(routes_macos::post_run_shortcut))
        .route("/api/shortcuts/test", post(routes_macos::post_shortcuts_test))
        .route("/api/dictate", post(routes_macos::post_dictate))
        .route(
            "/api/widget/{page}/{widget}",
            get(routes_macos::get_widget_command),
        )
        .route(
            "/api/network/adapters",
            get(routes_macos::get_network_adapters),
        )
        .route(
            "/api/trackpad",
            get(routes_macos::ws_trackpad).post(routes_macos::post_trackpad),
        )
        // Phase 3 integration routes (hyperdeck-integrations)
        .route("/api/discord", get(routes_integrations::get_discord))
        .route(
            "/api/discord/share",
            get(routes_integrations::get_discord_share),
        )
        .route(
            "/api/discord/share/{action}",
            post(routes_integrations::post_discord_share),
        )
        .route(
            "/api/discord/chat",
            get(routes_integrations::get_discord_chat),
        )
        .route(
            "/api/discord/chat/choose",
            post(routes_integrations::post_discord_chat_choose),
        )
        .route(
            "/api/discord/chat/open",
            post(routes_integrations::post_discord_chat_open),
        )
        .route(
            "/api/discord/img",
            get(routes_integrations::get_discord_img),
        )
        .route(
            "/api/discord/{action}",
            post(routes_integrations::post_discord_action),
        )
        .route(
            "/api/widget/{pageId}/{widgetId}/discord-favorite",
            post(routes_integrations::post_widget_discord_favorite),
        )
        .route("/api/work", get(routes_integrations::get_work))
        .route(
            "/api/work/conversation",
            get(routes_integrations::get_work_conversation),
        )
        .route("/api/quotas", get(routes_integrations::get_quotas))
        .route("/api/llamaswap", get(routes_integrations::get_llamaswap))
        .route("/api/approvals", get(routes_integrations::get_approvals))
        .route(
            "/api/approvals/{id}",
            post(routes_integrations::post_approval_decide),
        )
        .route(
            ClaudeHook::ENDPOINT,
            post(routes_integrations::post_hook_claude_permission),
        )
        .route(
            ClaudeHook::STOP_ENDPOINT,
            post(routes_integrations::post_hook_claude_stop),
        )
        .route(
            ClaudeHook::CONTINUED_ENDPOINT,
            post(routes_integrations::post_hook_claude_continued),
        )
        .route(
            "/api/claude/hook",
            get(routes_integrations::get_claude_hook)
                .post(routes_integrations::post_claude_hook)
                .delete(routes_integrations::delete_claude_hook),
        )
        .route(
            CodexHook::ENDPOINT,
            post(routes_integrations::post_hook_codex_permission),
        )
        .route(
            "/api/codex/hook",
            get(routes_integrations::get_codex_hook)
                .post(routes_integrations::post_codex_hook)
                .delete(routes_integrations::delete_codex_hook),
        )
        .route(
            CursorHook::ENDPOINT,
            post(routes_integrations::post_hook_cursor_permission),
        )
        .route(
            "/api/cursor/hook",
            get(routes_integrations::get_cursor_hook)
                .post(routes_integrations::post_cursor_hook)
                .delete(routes_integrations::delete_cursor_hook),
        )
        .route(
            WorkBuddyHook::ENDPOINT,
            post(routes_integrations::post_hook_workbuddy_permission),
        )
        .route(
            "/api/workbuddy/hook",
            get(routes_integrations::get_workbuddy_hook)
                .post(routes_integrations::post_workbuddy_hook)
                .delete(routes_integrations::delete_workbuddy_hook),
        )
        .route(
            PiHook::ENDPOINT,
            post(routes_integrations::post_hook_pi_permission),
        )
        .route(
            "/api/pi/hook",
            get(routes_integrations::get_pi_hook)
                .post(routes_integrations::post_pi_hook)
                .delete(routes_integrations::delete_pi_hook),
        )
        .route("/api/art", get(routes_integrations::get_art))
        .route("/api/media", get(routes_integrations::get_media))
        .route(
            "/api/media/{action}",
            post(routes_integrations::post_media_action),
        )
        .route("/api/lyrics", get(routes_integrations::get_lyrics))
        .route(
            "/api/controls/spotify/state",
            get(routes_integrations::get_spotify_state),
        )
        .route(
            "/api/controls/spotify/action/{action}",
            post(routes_integrations::post_spotify_action),
        )
        .route(
            "/api/controls/spotify/connect",
            get(routes_integrations::get_spotify_connect),
        )
        .route(
            "/api/controls/spotify/disconnect",
            post(routes_integrations::post_spotify_disconnect),
        )
        .route(
            "/api/controls/spotify/callback",
            get(routes_integrations::get_spotify_callback),
        )
        .route(
            "/api/controls/plex/state",
            get(routes_integrations::get_plex_state),
        )
        .route(
            "/api/controls/plex/action/{action}",
            post(routes_integrations::post_plex_action),
        )
        .route(
            "/api/controls/plex/check",
            get(routes_integrations::get_plex_check),
        )
        .route(
            "/api/controls/plex/playlists",
            get(routes_integrations::get_plex_playlists),
        )
        // OpenClaw Gateway & Realtime Voice Talk routes
        .route(
            "/api/openclaw/status",
            get(routes_integrations::get_openclaw_status),
        )
        .route(
            "/api/openclaw/test",
            post(routes_integrations::post_openclaw_test),
        )
        .route(
            "/api/openclaw/reconnect",
            post(routes_integrations::post_openclaw_reconnect),
        )
        .route(
            "/api/openclaw/sessions",
            get(routes_integrations::get_openclaw_sessions),
        )
        .route(
            "/api/openclaw/sessions/transcript",
            get(routes_integrations::get_openclaw_session_transcript),
        )
        .route(
            "/api/openclaw/chat/send",
            post(routes_integrations::post_openclaw_chat_send),
        )
        .route(
            "/api/openclaw/chat/abort",
            post(routes_integrations::post_openclaw_chat_abort),
        )
        .route(
            "/api/openclaw/cron",
            get(routes_integrations::get_openclaw_cron),
        )
        .route(
            "/api/openclaw/cron/run",
            post(routes_integrations::post_openclaw_cron_run),
        )
        .route(
            "/api/openclaw/talk/catalog",
            get(routes_integrations::get_openclaw_talk_catalog),
        )
        .route(
            "/api/openclaw/voice/status",
            get(routes_integrations::get_openclaw_voice_status),
        )
        .route(
            "/api/openclaw/voice/start",
            post(routes_integrations::post_openclaw_voice_start),
        )
        .route(
            "/api/openclaw/voice/stop",
            post(routes_integrations::post_openclaw_voice_stop),
        )
        .route(
            "/api/openclaw/voice/interrupt",
            post(routes_integrations::post_openclaw_voice_interrupt),
        )
        .route(
            "/api/openclaw/voice/steer",
            post(routes_integrations::post_openclaw_voice_steer),
        )
        .route(
            "/api/openclaw/voice/say",
            post(routes_integrations::post_openclaw_voice_say),
        )
        .route(
            "/api/openclaw/voice/mute",
            post(routes_integrations::post_openclaw_voice_mute),
        )
        .route(
            "/api/openclaw/voice/target",
            post(routes_integrations::post_openclaw_voice_target),
        )
        .route(
            "/api/openclaw/voice/ws",
            get(routes_integrations::ws_openclaw_voice),
        )
        .route(
            "/api/hooks/openclaw/event",
            post(routes_integrations::post_hook_openclaw_event),
        )
        // Phase 4 Phone Bridge routes (hyperdeck-bridge)
        .route(
            "/api/bridge/clipboard",
            post(routes_bridge::post_clipboard),
        )
        .route(
            "/api/bridge/notification",
            post(routes_bridge::post_notification),
        )
        .route(
            "/api/bridge/notification/test",
            post(routes_bridge::post_test_notification),
        )
        .route("/api/bridge/stream", get(routes_bridge::get_bridge_stream))
        // Phase 4 Control Deck & Widget Backend routes (hyperdeck-extras)
        .route("/api/controls/state", get(routes_extras::get_controls_state))
        .route(
            "/api/controls/levels",
            get(routes_extras::get_controls_levels),
        )
        .route(
            "/api/controls/command/{kind}",
            post(routes_extras::post_controls_command),
        )
        .route(
            "/api/controls/listen",
            get(routes_extras::get_controls_listen),
        )
        .route(
            "/api/controls/capture",
            post(routes_extras::post_controls_capture),
        )
        .route(
            "/api/controls/task-output/{id}",
            get(routes_extras::get_controls_task_output),
        )
        .route(
            "/api/controls/radio-logo",
            get(routes_extras::get_controls_radio_logo),
        )
        .route(
            "/api/controls/obs",
            get(routes_extras::get_controls_obs),
        )
        .route(
            "/api/controls/obs/{action}",
            post(routes_extras::post_controls_obs),
        )
        .route(
            "/api/controls/radio-directory/countries",
            get(routes_extras::get_radio_countries),
        )
        .route(
            "/api/controls/radio-directory/stations",
            get(routes_extras::get_radio_stations),
        )
        .route(
            "/api/controls/radio-directory/check",
            post(routes_extras::post_radio_check),
        )
        .route("/api/calendar", get(routes_extras::get_calendar))
        .route("/api/feeds", get(routes_extras::get_feeds))
        .route("/api/feeds/open", post(routes_extras::post_feeds_open))
        .route("/api/photos", get(routes_extras::get_photos))
        .route("/api/photos/{id}", get(routes_extras::get_photo_item))
        .route(
            "/api/immich/albums",
            post(routes_extras::post_immich_albums),
        )
        .route("/api/camera", get(routes_extras::get_camera))
        .route("/api/docker", get(routes_extras::get_docker))
        .route(
            "/api/docker/{id}/{action}",
            post(routes_extras::post_docker_act),
        )
        .route("/api/ha/states", get(routes_extras::get_ha_states))
        .route("/api/ha/toggle/{id}", post(routes_extras::post_ha_toggle))
        .route("/api/ha/entities", get(routes_extras::get_ha_entities))
        .route(
            "/api/ha/dashboards",
            get(routes_extras::get_ha_dashboards),
        )
        .route("/api/ha/test", post(routes_extras::post_ha_test))
        .route("/api/mqtt/status", get(routes_extras::get_mqtt_status))
        .route(
            "/api/mqtt/action/{id}",
            post(routes_extras::post_mqtt_action),
        )
        .route("/api/mqtt/test", post(routes_extras::post_mqtt_test))
        .route("/api/obs", get(routes_extras::get_obs))
        .route("/api/obs/{action}", post(routes_extras::post_obs_action))
        .route("/api/obs-test", post(routes_extras::post_obs_test))
        .route("/api/console", get(routes_extras::get_console))
        .route(
            "/api/console/{profile}/{slot}",
            post(routes_extras::post_console_act),
        )
        .route("/api/steam", get(routes_extras::get_steam))
        .route("/api/steam/avatar", get(routes_extras::get_steam_avatar))
        .route("/api/steam/library", get(routes_extras::get_steam_library))
        .route("/api/steam/games", get(routes_extras::get_steam_games))
        .route("/api/steam/cover", get(routes_extras::get_steam_cover))
        .route("/api/steam/launch", post(routes_extras::post_steam_launch))
        .route("/api/slack", get(routes_extras::get_slack))
        .route("/api/slack/scopes", get(routes_extras::get_slack_scopes))
        .route("/api/batteries", get(routes_extras::get_batteries))
        .route("/api/charge", get(routes_extras::get_charge))
        .route("/api/charge/test", post(routes_extras::post_charge_test))
        .route("/api/rules/test", post(routes_extras::post_rules_test))
        .route("/api/rules/pause", post(routes_extras::post_rules_pause))
        .route("/api/stocks", get(routes_extras::get_stocks))
        .route(
            "/api/stocks/minutes",
            get(routes_extras::get_stocks_minutes),
        )
        .route("/api/guba", get(routes_extras::get_guba))
        .route("/api/spectrum", get(routes_extras::get_spectrum))
        .route("/api/phone-mic", get(routes_extras::get_phone_mic))
        .route(
            "/api/phone-mic/mute",
            post(routes_extras::post_phone_mic_mute),
        )
        .route(
            "/api/phone-mic/setup",
            post(routes_extras::post_phone_mic_setup),
        )
        .route("/api/phone-mic/ws", get(routes_extras::ws_phone_mic))
        // Smart Devices (BLE LED lighting)
        .route(
            "/api/smart-devices/status",
            get(routes_smart_devices::get_status),
        )
        .route(
            "/api/smart-devices/ble/status",
            get(routes_smart_devices::get_status),
        )
        .route(
            "/api/smart-devices/audio/status",
            get(routes_smart_devices::get_audio_status),
        )
        .route(
            "/api/smart-devices/scan",
            post(routes_smart_devices::post_scan),
        )
        .route(
            "/api/smart-devices/ble/scan",
            post(routes_smart_devices::post_scan),
        )
        .route(
            "/api/smart-devices/lights",
            get(routes_smart_devices::get_lights),
        )
        .route(
            "/api/smart-devices/modes",
            get(routes_smart_devices::get_modes),
        )
        .route(
            "/api/smart-devices/lights/{id}/connect",
            post(routes_smart_devices::post_connect),
        )
        .route(
            "/api/smart-devices/lights/{id}/disconnect",
            post(routes_smart_devices::post_disconnect),
        )
        .route(
            "/api/smart-devices/lights/{id}/command",
            post(routes_smart_devices::post_command),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            request_timing_middleware,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            request_gate_middleware,
        ))
        .with_state(state)
}

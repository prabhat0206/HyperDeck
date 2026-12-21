use axum::http::StatusCode;
use hyperdeck_adb::AdbReverse;
use hyperdeck_bridge::bridge_stream::BridgeStream;
use hyperdeck_bridge::clipboard_bridge::ClipboardBridge;
use hyperdeck_bridge::mac_notifier::MacNotifier;
use hyperdeck_bridge::notification_bridge::NotificationBridge;
use hyperdeck_core::config::{
    normalize_config, parse_config_jsonc, ConfigStore, PageConfig, Shortcut, ShortcutValue,
    WidgetConfig,
};
use hyperdeck_core::helpers::ValueRateGate;
use hyperdeck_core::media_stores::{ShortcutIconUploads, WallpaperStore};
use hyperdeck_core::pairing::PairingCodes;
use hyperdeck_core::paths::{now_unix_ms, write_private_atomic, AppPaths};
use hyperdeck_core::push::{PushStore, WakeSignal};
use hyperdeck_core::security::{LanCertificate, UsbLink};
use hyperdeck_core::state::{
    BatteryTracker, PhonePresence, PhoneRegistry, StateFrameCache, StateSignal,
};
use hyperdeck_core::traits::{IdleSecondsProvider, TextPasteboard};
use hyperdeck_extras::batteries::BatteryMonitor;
use hyperdeck_extras::calendar::CalendarMonitor;
use hyperdeck_extras::cameras::CameraFeeds;
use hyperdeck_extras::charge_guard::ChargeGuard;
use hyperdeck_extras::console::{AppConsole, PhoneMic, SpectrumAnalyzer};
use hyperdeck_extras::control_deck::ControlDeck;
use hyperdeck_extras::docker::DockerMonitor;
use hyperdeck_extras::feeds::FeedMonitor;
use hyperdeck_extras::home_assistant::HomeAssistant;
use hyperdeck_extras::mqtt::{MqttActions, MqttConnection, MqttFeed};
use hyperdeck_extras::obs::ObsMonitor;
use hyperdeck_extras::photos::PhotoFrame;
use hyperdeck_extras::rule_engine::RuleEngine;
use hyperdeck_extras::slack::SlackMonitor;
use hyperdeck_extras::smart_lights::{MockAudioTapSource, MockBleTransport, SmartLightsManager};
use hyperdeck_extras::steam::{SteamLibrary, SteamMonitor};
use hyperdeck_extras::stocks::{GubaFeed, StockService};
use hyperdeck_integrations::approvals::ApprovalStore;
use hyperdeck_integrations::discord::DiscordMonitor;
use hyperdeck_integrations::github::GitHubMonitor;
use hyperdeck_integrations::llamaswap::LlamaSwapMonitor;
use hyperdeck_integrations::lyrics::LyricsService;
use hyperdeck_integrations::media::MediaMonitor;
use hyperdeck_integrations::openclaw::OpenClawClient;
use hyperdeck_integrations::openclaw_voice::OpenClawVoiceEngine;
use hyperdeck_integrations::plex::PlexControl;
use hyperdeck_integrations::quotas::QuotaMonitor;
use hyperdeck_integrations::sessions::SessionMonitor;
use hyperdeck_integrations::spotify::SpotifyControl;
use hyperdeck_macos::apps::AppCatalog;
use hyperdeck_macos::audio::AudioControl;
use hyperdeck_macos::command_runner::CommandRunner;
use hyperdeck_macos::dictation::Dictation;
use hyperdeck_macos::privacy::PrivacyMonitor;
use hyperdeck_macos::processes::ProcessMonitor;
use hyperdeck_macos::shortcuts::ShortcutRunner;
use hyperdeck_macos::system::{PingMonitor, SystemMonitor};
use hyperdeck_macos::MacTelemetryProvider;
use hyperdeck_server::app_state::{AppState, RequestTimings};
use hyperdeck_server::build_router;
use hyperdeck_server::listeners::{
    bind_lan_https, bind_local_http, bind_usb_https, make_lan_meta, make_local_meta,
    make_usb_meta, serve_http, serve_https,
};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

struct TestPasteboard {
    text: Mutex<Option<String>>,
    count: AtomicI64,
}
impl Default for TestPasteboard {
    fn default() -> Self {
        Self {
            text: Mutex::new(None),
            count: AtomicI64::new(0),
        }
    }
}
impl TextPasteboard for TestPasteboard {
    fn change_count(&self) -> Result<i64, String> {
        Ok(self.count.load(Ordering::Acquire))
    }
    fn read_shareable_text(&self, _max_bytes: usize) -> Result<Option<String>, String> {
        Ok(self.text.lock().unwrap().clone())
    }
    fn can_share(&self, _change_count: i64) -> Result<bool, String> {
        Ok(true)
    }
    fn last_read_refused(&self) -> bool {
        false
    }
    fn access_denied(&self) -> bool {
        false
    }
    fn write_text(&self, text: &str) -> Option<i64> {
        *self.text.lock().unwrap() = Some(text.to_string());
        Some(self.count.fetch_add(1, Ordering::AcqRel) + 1)
    }
}

struct TestNotifier;
impl MacNotifier for TestNotifier {
    fn post_async<'a>(
        &'a self,
        _title: &'a str,
        _subtitle: &'a str,
        _body: &'a str,
        _icon_png: Option<&'a [u8]>,
        _replace_id: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async { true })
    }
}

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

struct TestFixture {
    dir: PathBuf,
    state: AppState,
    local_port: u16,
    usb_port: u16,
    lan_port: u16,
}

impl Drop for TestFixture {
    fn drop(&mut self) {
        self.state.apps.stop();
        self.state.openclaw.stop();
        self.state.shutdown_notify.notify_waiters();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn setup_fixture() -> TestFixture {
    let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("pb_srv_it_{}_{}", now_unix_ms(), seq));
    std::fs::create_dir_all(&dir).unwrap();
    let cfg_path = dir.join("config.json");

    let mut cfg = normalize_config(
        parse_config_jsonc(hyperdeck_core::paths::DEFAULT_MACOS_CONFIG).unwrap(),
        None,
    );
    cfg.lan.enabled = true;
    cfg.lan.token = Some("phone-test-token-1234567890abcdef".to_string());
    cfg.lan.webhook_token = Some("webhook-test-token-1234567890abcd".to_string());
    cfg.steam.api_key = Some("steam-secret-xyz".to_string());
    cfg.mqtt.host = Some("broker.local".to_string());
    cfg.mqtt.password = Some("mqtt-secret-xyz".to_string());
    cfg.slack.token = Some("xoxp-secret-xyz".to_string());
    cfg.pages.push(PageConfig {
        id: "notes".to_string(),
        title: "Notes".to_string(),
        enabled: true,
        widgets: Some(vec![
            WidgetConfig {
                id: "n1".to_string(),
                widget_type: "note".to_string(),
                w: 4,
                h: 3,
                ..Default::default()
            },
            WidgetConfig {
                id: "c1".to_string(),
                widget_type: "command".to_string(),
                x: 4,
                w: 4,
                h: 3,
                options: Some(HashMap::from([(
                    "command".to_string(),
                    Value::String("echo hello-phase2".to_string()),
                )])),
                ..Default::default()
            },
            WidgetConfig {
                id: "d1".to_string(),
                widget_type: "dictate".to_string(),
                x: 8,
                w: 4,
                h: 3,
                options: Some(HashMap::from([(
                    "control".to_string(),
                    Value::Bool(false),
                )])),
                ..Default::default()
            },
        ]),
        ..Default::default()
    });
    cfg.shortcuts.push(Shortcut {
        id: "toggle-test".to_string(),
        label: "Toggle Test".to_string(),
        cmd: "/usr/bin/true".to_string(),
        toggle: true,
        ..Default::default()
    });
    cfg.shortcuts.push(Shortcut {
        id: "echo-val".to_string(),
        label: "Echo Val".to_string(),
        cmd: "/bin/echo".to_string(),
        args: Some("{value}".to_string()),
        value: Some(ShortcutValue {
            min: 0.0,
            max: 100.0,
            step: 5.0,
        }),
        ..Default::default()
    });
    cfg.shortcuts.push(Shortcut {
        id: "cycle-test".to_string(),
        label: "Cycle Test".to_string(),
        cmd: "builtin:cycle".to_string(),
        cycle: Some(vec!["toggle-test".to_string()]),
        ..Default::default()
    });
    write_private_atomic(
        &cfg_path,
        serde_json::to_string_pretty(&cfg).unwrap().as_bytes(),
    )
    .unwrap();

    let paths = AppPaths {
        config_dir: dir.clone(),
        local_dir: dir.clone(),
        config_path: cfg_path.clone(),
        log_path: dir.join("agent.log"),
        install_dir: dir.join("app"),
    };

    let cfg_store = ConfigStore::new(cfg_path);
    let cert = LanCertificate::load_or_create(&dir).unwrap();
    let tls_cfg = cert.rustls_config().unwrap();

    let local_l = bind_local_http(0).await.unwrap();
    let local_port = local_l.local_addr().unwrap().port();
    let usb_l = bind_usb_https(0).await.unwrap();
    let usb_port = usb_l.local_addr().unwrap().port();
    let lan_l = bind_lan_https(0).await.unwrap();
    let lan_port = lan_l.local_addr().unwrap().port();

    let usb = Arc::new(UsbLink::new(usb_port, cert.fingerprint.clone()));
    usb.set_key("test-serial", "usb-test-key-1234567890abcdef123456");

    let push = PushStore::new(paths.data_path());
    let wake = WakeSignal::new();
    let state_signal = StateSignal::new();
    let presence = Arc::new(PhonePresence::default());
    let batteries = Arc::new(BatteryTracker::default());
    let adb = Arc::new(AdbReverse::new(
        cfg_store.clone(),
        usb.clone(),
        presence.clone(),
        batteries.clone(),
        None,
    ));
    let shutdown_notify = Arc::new(Notify::new());

    struct TestIdle;
    impl IdleSecondsProvider for TestIdle {
        fn idle_seconds(&self) -> f64 {
            120.0
        }
    }
    let idle: Arc<dyn IdleSecondsProvider> = Arc::new(TestIdle);

    let system_monitor = SystemMonitor::new(cfg_store.clone());
    let ping_monitor = PingMonitor::new(cfg_store.clone());
    let audio_control = AudioControl::new(state_signal.clone());
    let privacy_monitor = Arc::new(PrivacyMonitor::new(cfg_store.clone()));
    let procs = ProcessMonitor::new();
    let apps = AppCatalog::new(cfg_store.clone());
    apps.set_warm_icons(false);
    let shortcuts = Arc::new(ShortcutRunner::default());
    let command_runner = CommandRunner::new(cfg_store.clone());
    let dictation = Dictation::new(cfg_store.clone());
    let discord = DiscordMonitor::new(cfg_store.clone());
    let sessions = SessionMonitor::new(cfg_store.clone());
    procs.set_session_lookup(sessions.clone());
    let github = GitHubMonitor::new(wake.clone());
    let quotas = QuotaMonitor::new(cfg_store.clone(), wake.clone(), paths.local_dir.clone());
    let llamaswap = LlamaSwapMonitor::new(cfg_store.clone());
    let approvals = ApprovalStore::new(push.clone());
    approvals.set_phone_connected_for_test(Some(true));
    let openclaw = OpenClawClient::new(
        &paths,
        cfg_store.clone(),
        approvals.clone(),
        push.clone(),
        idle.clone(),
    );
    sessions.set_openclaw(openclaw.clone());
    let openclaw_voice =
        OpenClawVoiceEngine::new(cfg_store.clone(), openclaw.clone(), push.clone());
    let media = MediaMonitor::new(state_signal.clone());
    let lyrics = LyricsService::new(cfg_store.clone());
    let spotify = SpotifyControl::new(cfg_store.clone(), local_port);
    let plex = PlexControl::new(cfg_store.clone());

    let telemetry: Arc<dyn hyperdeck_core::traits::SystemTelemetryProvider> = Arc::new(MacTelemetryProvider {
        system: system_monitor,
        ping: ping_monitor,
        audio: audio_control.clone(),
        privacy: privacy_monitor,
    });

    let phones = Arc::new(PhoneRegistry::default());
    let bridge_stream = BridgeStream::new();
    let clipboard_bridge = ClipboardBridge::new(
        Arc::new(TestPasteboard::default()),
        cfg_store.clone(),
        bridge_stream.clone(),
    );
    let notification_bridge = NotificationBridge::new(
        Arc::new(TestNotifier),
        cfg_store.clone(),
        Some(clipboard_bridge.clone()),
        phones.clone(),
    );

    let docker = DockerMonitor::new(cfg_store.clone());
    let ha = HomeAssistant::new(cfg_store.clone());
    let obs = ObsMonitor::new(cfg_store.clone());
    let mqtt_feed = MqttFeed::new(push.clone());
    let mqtt_conn = MqttConnection::new(cfg_store.clone(), mqtt_feed.clone());
    let mqtt_actions = MqttActions::new(cfg_store.clone(), push.clone(), mqtt_conn.clone());
    let noop_shortcut: hyperdeck_extras::charge_guard::RunShortcutFn = Arc::new(|_, _| Ok(()));
    let charge_guard = ChargeGuard::new(
        cfg_store.clone(),
        ha.clone(),
        batteries.clone(),
        push.clone(),
        noop_shortcut.clone(),
    );
    let control_deck = ControlDeck::new(
        cfg_store.clone(),
        audio_control.clone(),
        apps.clone(),
        media.clone(),
        spotify.clone(),
        plex.clone(),
        obs.clone(),
        push.clone(),
        noop_shortcut.clone(),
        Arc::new(|_, _| Ok(())),
        Arc::new(|_| Ok(())),
        Arc::new(|_| Ok(())),
    );
    let calendar = CalendarMonitor::new(cfg_store.clone());
    let feeds = FeedMonitor::new(cfg_store.clone());
    let photos = PhotoFrame::new(cfg_store.clone());
    let cameras = CameraFeeds::new(cfg_store.clone());
    let steam = SteamMonitor::new(cfg_store.clone());
    let steam_library = SteamLibrary::new(cfg_store.clone());
    let slack = SlackMonitor::new(cfg_store.clone());
    let device_batteries = BatteryMonitor::new(cfg_store.clone());
    let app_console = AppConsole::new(cfg_store.clone());
    let stocks = StockService::new(cfg_store.clone());
    let guba = Arc::new(GubaFeed::new());
    let spectrum = SpectrumAnalyzer::new(cfg_store.clone());
    let phone_mic = PhoneMic::new(cfg_store.clone());
    let smart_lights = SmartLightsManager::with_transport_and_audio(
        MockBleTransport::new(),
        MockAudioTapSource::new(),
        cfg_store.get().smart_devices.clone(),
        Duration::from_millis(5),
        Duration::from_millis(0),
    );
    let rule_engine = RuleEngine::new(
        cfg_store.clone(),
        push.clone(),
        sessions.clone(),
        media.clone(),
        telemetry.clone(),
        calendar.clone(),
        obs.clone(),
        quotas.clone(),
        github.clone(),
        device_batteries.clone(),
        batteries.clone(),
        Arc::new(|| 0.0),
        Arc::new(HashSet::new),
        Arc::new(|| None),
        noop_shortcut,
        Arc::new(|_, _| None),
    );

    let state = AppState {
        local_port,
        same_origins: vec![
            format!("http://127.0.0.1:{}", local_port),
            format!("http://localhost:{}", local_port),
        ],
        paths: paths.clone(),
        cfg: cfg_store,
        push,
        wake,
        usb,
        cert,
        active_lan_port: Some(lan_port),
        lan_port_bound: lan_port,
        lan_port_problem: None,
        pairing: Arc::new(PairingCodes::new()),
        presence,
        phones,
        batteries,
        wallpaper: Arc::new(WallpaperStore::new(dir.clone())),
        avatars: Arc::new(hyperdeck_core::avatar_store::AvatarStore::new(dir.join("avatars"))),
        icons: Arc::new(ShortcutIconUploads::new(dir.join("icons"))),
        state_signal,
        state_frames: Arc::new(StateFrameCache::new(100)),
        ios_state_frames: Arc::new(StateFrameCache::new(100)),
        adb,
        telemetry,
        audio: audio_control,
        procs,
        apps,
        shortcuts,
        command_runner,
        dictation,
        value_rate_gate: Arc::new(ValueRateGate::default()),
        discord,
        sessions,
        github,
        quotas,
        llamaswap,
        openclaw,
        openclaw_voice,
        approvals,
        media,
        lyrics,
        spotify,
        plex,
        idle,
        bridge_stream,
        clipboard_bridge,
        notification_bridge,
        docker,
        ha,
        obs,
        mqtt_feed,
        mqtt_conn,
        mqtt_actions,
        charge_guard,
        control_deck,
        rule_engine,
        calendar,
        feeds,
        photos,
        cameras,
        steam,
        steam_library,
        slack,
        device_batteries,
        app_console,
        stocks,
        guba,
        spectrum,
        phone_mic,
        smart_lights,
        timings: Arc::new(RequestTimings::default()),
        icon_commit: Arc::new(Mutex::new(())),
        shutdown_notify: shutdown_notify.clone(),
        restart_requested: Arc::new(AtomicBool::new(false)),
        http_client: reqwest::Client::new(),
    };

    let router = build_router(state.clone());
    tokio::spawn(serve_http(
        local_l,
        router.clone(),
        make_local_meta(local_port),
        shutdown_notify.clone(),
    ));
    tokio::spawn(serve_https(
        usb_l,
        router.clone(),
        make_usb_meta(usb_port),
        tls_cfg.clone(),
        shutdown_notify.clone(),
    ));
    tokio::spawn(serve_https(
        lan_l,
        router,
        make_lan_meta(lan_port),
        tls_cfg,
        shutdown_notify,
    ));

    TestFixture {
        dir,
        state,
        local_port,
        usb_port,
        lan_port,
    }
}

fn tls_client() -> reqwest::Client {
    reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

#[tokio::test]
async fn local_usb_lan_security_gates_and_routes() {
    let fx = setup_fixture().await;
    let client = tls_client();

    // 1. Local HTTP routes & assets
    let root_resp = client
        .get(format!("http://127.0.0.1:{}/", fx.local_port))
        .send()
        .await
        .unwrap();
    assert_eq!(root_resp.status(), StatusCode::OK);
    assert!(root_resp.text().await.unwrap().contains("HyperDeck"));

    let panel_resp = client
        .get(format!("http://127.0.0.1:{}/panel/", fx.local_port))
        .send()
        .await
        .unwrap();
    assert_eq!(panel_resp.status(), StatusCode::OK);
    assert_eq!(
        panel_resp
            .headers()
            .get("x-frame-options")
            .unwrap()
            .to_str()
            .unwrap(),
        "SAMEORIGIN"
    );

    // /agent/api rewrite works on local listener
    let rewrite_resp = client
        .get(format!(
            "http://127.0.0.1:{}/agent/api/catalog",
            fx.local_port
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(rewrite_resp.status(), StatusCode::OK);
    let cat: Value = rewrite_resp.json().await.unwrap();
    assert_eq!(cat["cols"], 12);

    // Local blocks DNS rebinding Host, foreign Origin, cross-site fetch, and /api/bridge/clipboard
    let bad_host = client
        .get(format!("http://127.0.0.1:{}/api/info", fx.local_port))
        .header("Host", "evil.example:8765")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_host.status(), StatusCode::FORBIDDEN);

    let csrf_origin = client
        .post(format!("http://127.0.0.1:{}/api/notify", fx.local_port))
        .header("Origin", "http://evil.com")
        .body("hi")
        .send()
        .await
        .unwrap();
    assert_eq!(csrf_origin.status(), StatusCode::FORBIDDEN);

    let cross_site = client
        .get(format!("http://127.0.0.1:{}/api/info", fx.local_port))
        .header("Sec-Fetch-Site", "cross-site")
        .send()
        .await
        .unwrap();
    assert_eq!(cross_site.status(), StatusCode::FORBIDDEN);

    let bridge_local = client
        .get(format!(
            "http://127.0.0.1:{}/api/bridge/clipboard",
            fx.local_port
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(bridge_local.status(), StatusCode::FORBIDDEN);

    // 2. USB HTTPS listener tests
    let usb_unauth = client
        .get(format!("https://127.0.0.1:{}/api/config", fx.usb_port))
        .send()
        .await
        .unwrap();
    assert_eq!(usb_unauth.status(), StatusCode::UNAUTHORIZED);

    let usb_settings_forbidden = client
        .get(format!("https://127.0.0.1:{}/api/settings", fx.usb_port))
        .header(
            "Authorization",
            "Bearer usb-test-key-1234567890abcdef123456",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(usb_settings_forbidden.status(), StatusCode::FORBIDDEN);

    let usb_pair = client
        .get(format!("https://127.0.0.1:{}/api/pair", fx.usb_port))
        .header(
            "Authorization",
            "Bearer usb-test-key-1234567890abcdef123456",
        )
        .header("X-PhoneBox-App", "0.10.4")
        .header("X-PhoneBox-Device", "dev123")
        .header("X-PhoneBox-Model", "Samsung SM-A715F")
        .send()
        .await
        .unwrap();
    assert_eq!(usb_pair.status(), StatusCode::OK);
    let pair_json: Value = usb_pair.json().await.unwrap();
    assert_eq!(pair_json["enabled"], true);
    assert_eq!(pair_json["fingerprint"], fx.state.cert.fingerprint);

    // 3. LAN HTTPS listener + QR pairing claim + webhook token
    let pair_start: Value = client
        .post(format!("http://127.0.0.1:{}/api/pair/start", fx.local_port))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let link = pair_start["link"].as_str().unwrap();
    let code = link.split("&c=").nth(1).unwrap();
    assert!(pair_start["qr"].as_str().unwrap().contains("<svg"));

    let claim_ok = client
        .post(format!("https://127.0.0.1:{}/api/pair/claim", fx.lan_port))
        .json(&serde_json::json!({ "code": code }))
        .send()
        .await
        .unwrap();
    assert_eq!(claim_ok.status(), StatusCode::OK);

    // Code is single-use
    let claim_replay = client
        .post(format!("https://127.0.0.1:{}/api/pair/claim", fx.lan_port))
        .json(&serde_json::json!({ "code": code }))
        .send()
        .await
        .unwrap();
    assert_eq!(claim_replay.status(), StatusCode::FORBIDDEN);

    // Webhook token allowed on /api/push, denied on /api/state
    let webhook_push = client
        .post(format!(
            "https://127.0.0.1:{}/api/push/build?token=webhook-test-token-1234567890abcd",
            fx.lan_port
        ))
        .body("passed")
        .send()
        .await
        .unwrap();
    assert_eq!(webhook_push.status(), StatusCode::OK);

    let webhook_state_denied = client
        .get(format!("https://127.0.0.1:{}/api/state", fx.lan_port))
        .header(
            "Authorization",
            "Bearer webhook-test-token-1234567890abcd",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(webhook_state_denied.status(), StatusCode::FORBIDDEN);

    // Pinned update stub
    let upd: Value = client
        .get(format!("http://127.0.0.1:{}/api/update", fx.local_port))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(upd["status"]["agentUpdate"], false);
    assert_eq!(upd["status"]["appUpdate"], false);
    assert_eq!(upd["status"]["latest"], "0.10.4");
}

#[tokio::test]
async fn settings_redaction_conflict_note_push_and_sse_stream() {
    let fx = setup_fixture().await;
    let client = tls_client();

    // Non-CORS local fetch redacts steam.apiKey, mqtt.password, slack.token
    let settings_res = client
        .get(format!("http://127.0.0.1:{}/api/settings", fx.local_port))
        .send()
        .await
        .unwrap();
    let ver = settings_res
        .headers()
        .get("x-config-version")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let mut settings: Value = settings_res.json().await.unwrap();
    assert!(settings["steam"]["apiKey"].is_null());
    assert!(settings["mqtt"]["password"].is_null());
    assert_eq!(settings["mqtt"]["passwordSet"], true);
    assert!(settings["slack"]["token"].is_null());
    assert_eq!(settings["slack"]["tokenSet"], true);

    // PUT /api/settings preserves stored secrets & bumps version
    settings["weather"]["city"] = Value::String("Istanbul".to_string());
    let put_ok = client
        .put(format!("http://127.0.0.1:{}/api/settings", fx.local_port))
        .header("X-Config-Version", &ver)
        .json(&settings)
        .send()
        .await
        .unwrap();
    assert_eq!(put_ok.status(), StatusCode::OK);
    assert_eq!(
        fx.state.cfg.get().steam.api_key.as_deref(),
        Some("steam-secret-xyz")
    );
    assert_eq!(
        fx.state.cfg.get().mqtt.password.as_deref(),
        Some("mqtt-secret-xyz")
    );
    assert_eq!(
        fx.state.cfg.get().slack.token.as_deref(),
        Some("xoxp-secret-xyz")
    );

    // Stale version -> 409
    let put_stale = client
        .put(format!("http://127.0.0.1:{}/api/settings", fx.local_port))
        .header("X-Config-Version", &ver)
        .json(&settings)
        .send()
        .await
        .unwrap();
    assert_eq!(put_stale.status(), StatusCode::CONFLICT);

    // Note edit updates note widget and rejects stale version
    let new_ver = fx.state.cfg.version_text();
    let note_ok = client
        .post(format!(
            "http://127.0.0.1:{}/api/widget/notes/n1/note?text=Buy%20milk&version={}",
            fx.local_port, new_ver
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(note_ok.status(), StatusCode::OK);

    // SSE /api/stream delivers state frame and event frame
    let mut sse_resp = client
        .get(format!("https://127.0.0.1:{}/api/stream", fx.usb_port))
        .header(
            "Authorization",
            "Bearer usb-test-key-1234567890abcdef123456",
        )
        .header("X-PhoneBox-App", "0.10.4")
        .send()
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);

    let first_chunk = tokio::time::timeout(Duration::from_secs(3), sse_resp.chunk())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let first_text = String::from_utf8_lossy(&first_chunk);
    assert!(first_text.contains("event: state"));
    assert!(first_text.contains("\"cfgVersion\""));

    // Emit notify event and confirm immediate SSE delivery
    let notify_res = client
        .post(format!("http://127.0.0.1:{}/api/notify", fx.local_port))
        .json(&serde_json::json!({ "title": "Test", "text": "Hello" }))
        .send()
        .await
        .unwrap();
    assert_eq!(notify_res.status(), StatusCode::OK);

    let mut got_event = false;
    for _ in 0..4 {
        if let Ok(Ok(Some(chunk))) = tokio::time::timeout(Duration::from_secs(2), sse_resp.chunk()).await {
            let s = String::from_utf8_lossy(&chunk);
            if s.contains("event: event") && s.contains("Hello") {
                got_event = true;
                break;
            }
        }
    }
    assert!(got_event, "expected SSE event: event frame for /api/notify");
}

#[test]
fn sample_jsonc_config_and_cert_compatibility_check() {
    let raw = r#"// user comments allowed
    {
      "discord": { "enabled": true, },
      "claude": { "shareSessionTitles": true },
      "gentleShell": { "sessions": true },
      "display": { "theme": "amoled" },
      "shortcuts": [
        { "id": "warp", "label": "Warp", "cmd": "open", "args": "-a Warp.app" }
      ],
    }"#;
    let parsed = parse_config_jsonc(raw).unwrap();
    let norm = normalize_config(parsed, None);
    assert!(norm.discord.enabled);
    assert!(norm.claude.share_session_titles);
    assert!(norm.gentle_shell.sessions);
    assert_eq!(norm.display.theme, "amoled");
    assert!(norm
        .shortcuts
        .iter()
        .any(|s| s.args.as_deref() == Some("-a Warp.app")));

    let cert = LanCertificate::generate_self_signed().unwrap();
    let pfx = cert.to_pkcs12().unwrap();
    let loaded = LanCertificate::from_pkcs12(&pfx).unwrap();
    assert_eq!(loaded.fingerprint, cert.fingerprint);
    assert!(loaded.rustls_config().is_ok());
}

#[tokio::test]
async fn phase2_macos_routes_shortcuts_commands_dictation_and_trackpad() {
    let fx = setup_fixture().await;
    let client = tls_client();

    // 1. /api/network/adapters & /api/apps
    let adapters: Value = client
        .get(format!("http://127.0.0.1:{}/api/network/adapters", fx.local_port))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(adapters.as_array().is_some());

    let apps: Value = client
        .get(format!("http://127.0.0.1:{}/api/apps", fx.local_port))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(apps["supported"], true);
    assert!(!apps["apps"].as_array().unwrap().is_empty());

    // 2. /api/procs & kill gate (409 for protected/missing pid when enabled, 403 when allowKill is off)
    let procs: Value = client
        .get(format!("http://127.0.0.1:{}/api/procs", fx.local_port))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(procs["groups"].is_array());

    let kill_missing = client
        .post(format!(
            "http://127.0.0.1:{}/api/procs/kill?pid=999999",
            fx.local_port
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(kill_missing.status(), StatusCode::CONFLICT);

    let kill_protected = client
        .post(format!(
            "http://127.0.0.1:{}/api/procs/kill?pid=0",
            fx.local_port
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(kill_protected.status(), StatusCode::CONFLICT);

    // Disable processes page -> allow_kill becomes false -> 403 Forbidden
    let mut cfg_no_kill = fx.state.cfg.get();
    for p in &mut cfg_no_kill.pages {
        if p.id == "procs" {
            p.enabled = false;
        }
    }
    fx.state
        .cfg
        .save(&serde_json::to_string(&cfg_no_kill).unwrap(), None)
        .unwrap();
    let kill_forbidden = client
        .post(format!(
            "http://127.0.0.1:{}/api/procs/kill?pid=999999",
            fx.local_port
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(kill_forbidden.status(), StatusCode::FORBIDDEN);

    // 3. /api/widget/{page}/{widget} runs command and caches output
    let cmd_first: Value = client
        .get(format!(
            "http://127.0.0.1:{}/api/widget/notes/c1",
            fx.local_port
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cmd_first["ok"], true);

    let mut cmd_output = String::new();
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let v: Value = client
            .get(format!(
                "http://127.0.0.1:{}/api/widget/notes/c1",
                fx.local_port
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if let Some(s) = v["output"].as_str() {
            if s.contains("hello-phase2") {
                cmd_output = s.to_string();
                break;
            }
        }
    }
    assert!(
        cmd_output.contains("hello-phase2"),
        "expected command widget output, got {:?}",
        cmd_output
    );

    // 4. /api/dictate and /api/trackpad fail closed (403) when widget control is false/absent
    let dictate_off = client
        .post(format!(
            "http://127.0.0.1:{}/api/dictate?widget=notes%2Fd1&text=hi",
            fx.local_port
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(dictate_off.status(), StatusCode::FORBIDDEN);

    let trackpad_off = client
        .post(format!("http://127.0.0.1:{}/api/trackpad", fx.local_port))
        .json(&serde_json::json!({ "type": "move", "dx": 5, "dy": 5 }))
        .send()
        .await
        .unwrap();
    assert_eq!(trackpad_off.status(), StatusCode::FORBIDDEN);

    // 5. /api/run/{id} toggle, cycle, value validation, and 4/sec rate gate
    let toggle_run = client
        .post(format!(
            "http://127.0.0.1:{}/api/run/toggle-test",
            fx.local_port
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(toggle_run.status(), StatusCode::OK);

    let state_after_toggle: Value = client
        .get(format!("http://127.0.0.1:{}/api/state", fx.local_port))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(state_after_toggle["toggles"]["toggle-test"], true);

    let cycle_run = client
        .post(format!(
            "http://127.0.0.1:{}/api/run/cycle-test",
            fx.local_port
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(cycle_run.status(), StatusCode::OK);
    let state_after_cycle: Value = client
        .get(format!("http://127.0.0.1:{}/api/state", fx.local_port))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(state_after_cycle["cycles"]["cycle-test"], "toggle-test");

    // Step validation (step=5): 27 rejected (400), 25 accepted (200), 5th within 1s -> 429
    let bad_step = client
        .post(format!(
            "http://127.0.0.1:{}/api/run/echo-val?value=27",
            fx.local_port
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_step.status(), StatusCode::BAD_REQUEST);

    for _ in 0..4 {
        let ok = client
            .post(format!(
                "http://127.0.0.1:{}/api/run/echo-val?value=25",
                fx.local_port
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
    }
    let rate_limited = client
        .post(format!(
            "http://127.0.0.1:{}/api/run/echo-val?value=25",
            fx.local_port
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(rate_limited.status(), StatusCode::TOO_MANY_REQUESTS);

    // 6. /api/shortcuts/test is local-only (forbidden on USB/LAN)
    let usb_test_forbidden = client
        .post(format!(
            "https://127.0.0.1:{}/api/shortcuts/test",
            fx.usb_port
        ))
        .header(
            "Authorization",
            "Bearer usb-test-key-1234567890abcdef123456",
        )
        .json(&serde_json::json!({ "label": "x", "cmd": "/usr/bin/true" }))
        .send()
        .await
        .unwrap();
    assert_eq!(usb_test_forbidden.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn phase3_integrations_routes_approvals_llamaswap_discord_and_spotify_gate() {
    let fx = setup_fixture().await;
    let client = tls_client();

    // 1. /api/work, /api/quotas, /api/discord, /api/media, /api/controls/plex/state, /api/controls/spotify/state
    for path in [
        "/api/work",
        "/api/quotas",
        "/api/discord",
        "/api/media",
        "/api/controls/plex/state",
        "/api/controls/spotify/state",
    ] {
        let r = client
            .get(format!("http://127.0.0.1:{}{}", fx.local_port, path))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "GET {}", path);
    }

    // POST /api/media/playpause must never deadlock on ControlDeck::focus_gate.
    let media_ctrl = tokio::time::timeout(
        Duration::from_secs(6),
        client
            .post(format!("http://127.0.0.1:{}/api/media/playpause", fx.local_port))
            .send(),
    )
    .await
    .expect("POST /api/media/playpause timed out")
    .unwrap();
    assert!(
        media_ctrl.status() == StatusCode::OK || media_ctrl.status() == StatusCode::BAD_REQUEST,
        "unexpected /api/media/playpause status: {}",
        media_ctrl.status()
    );

    // 2. /api/llamaswap returns inflightView without path/respBytes
    fx.state.llamaswap.set_url_override_for_test(Some("http://127.0.0.1:9999".to_string()));
    let ls_loading: Value = client
        .get(format!("http://127.0.0.1:{}/api/llamaswap", fx.local_port))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ls_loading["configured"], true);
    assert_eq!(ls_loading["connected"], false);

    // 3. Claude hook PermissionRequest -> /api/approvals -> Decide -> hook returns allow
    let port = fx.local_port;
    let hook_client = client.clone();
    let hook_task = tokio::spawn(async move {
        hook_client
            .post(format!(
                "http://127.0.0.1:{}/api/hooks/claude/permission",
                port
            ))
            .json(&serde_json::json!({
                "session_id": "sess-1",
                "cwd": "/tmp/demo",
                "tool_name": "Bash",
                "tool_input": { "command": "ls -la" }
            }))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    });

    let mut approval_id = String::new();
    for _ in 0..40 {
        let list: Value = client
            .get(format!("http://127.0.0.1:{}/api/approvals", fx.local_port))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if let Some(first) = list["items"].as_array().and_then(|a| a.first()) {
            approval_id = first["id"].as_str().unwrap().to_string();
            assert_eq!(first["highRisk"], true);
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(!approval_id.is_empty(), "expected pending approval card");

    let decide = client
        .post(format!(
            "http://127.0.0.1:{}/api/approvals/{}?decision=allow",
            fx.local_port, approval_id
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(decide.status(), StatusCode::OK);
    let hook_out = hook_task.await.unwrap();
    assert_eq!(
        hook_out["hookSpecificOutput"]["decision"]["behavior"],
        "allow"
    );

    // 4. Hook endpoints (/api/hooks/*) are blocked over LAN/USB
    let usb_hook = client
        .post(format!(
            "https://127.0.0.1:{}/api/hooks/claude/permission",
            fx.usb_port
        ))
        .header(
            "Authorization",
            "Bearer usb-test-key-1234567890abcdef123456",
        )
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(usb_hook.status(), StatusCode::FORBIDDEN);

    // 5. Foreign cross-site callback without valid pending PKCE state is blocked (403)
    let foreign_sp_cb = client
        .get(format!(
            "http://127.0.0.1:{}/api/controls/spotify/callback?state=bogus&code=abc",
            fx.local_port
        ))
        .header("Sec-Fetch-Site", "cross-site")
        .header("Sec-Fetch-Mode", "navigate")
        .send()
        .await
        .unwrap();
    assert_eq!(foreign_sp_cb.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn phase4_bridge_controls_rules_and_extras_routes() {
    let fx = setup_fixture().await;
    let client = tls_client();

    // 1. Phone Bridge security gates: local-blocked for phone endpoints, USB-allowed when enabled, test local-only
    for path in ["/api/bridge/clipboard", "/api/bridge/notification", "/api/bridge/stream"] {
        let r = client
            .post(format!("http://127.0.0.1:{}{}", fx.local_port, path))
            .json(&serde_json::json!({ "text": "hello" }))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "local {}", path);
    }

    // Off by default -> 403 over USB
    let usb_off = client
        .post(format!(
            "https://127.0.0.1:{}/api/bridge/clipboard",
            fx.usb_port
        ))
        .header(
            "Authorization",
            "Bearer usb-test-key-1234567890abcdef123456",
        )
        .json(&serde_json::json!({ "text": "from-phone" }))
        .send()
        .await
        .unwrap();
    assert_eq!(usb_off.status(), StatusCode::FORBIDDEN);

    // Enable clipboard + notifications via config save
    let mut cfg = fx.state.cfg.get();
    cfg.bridge.clipboard = true;
    cfg.bridge.notifications = true;
    cfg.bridge.copy_codes = true;
    let ver = fx.state.cfg.version();
    fx.state
        .cfg
        .save(&serde_json::to_string_pretty(&cfg).unwrap(), Some(ver))
        .unwrap();

    // Clipboard + notification succeed over USB once enabled
    let cb_ok = client
        .post(format!(
            "https://127.0.0.1:{}/api/bridge/clipboard",
            fx.usb_port
        ))
        .header(
            "Authorization",
            "Bearer usb-test-key-1234567890abcdef123456",
        )
        .header("X-PhoneBox-Device", "devA71")
        .json(&serde_json::json!({ "text": "from-phone" }))
        .send()
        .await
        .unwrap();
    assert_eq!(cb_ok.status(), StatusCode::OK);

    let notif_ok = client
        .post(format!(
            "https://127.0.0.1:{}/api/bridge/notification",
            fx.usb_port
        ))
        .header(
            "Authorization",
            "Bearer usb-test-key-1234567890abcdef123456",
        )
        .header("X-PhoneBox-Device", "devA71")
        .json(&serde_json::json!({
            "key": "n-otp",
            "app": "Messages",
            "title": "Code",
            "text": "Your verification code is 492811"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(notif_ok.status(), StatusCode::OK);

    // Notification test is local-only (200 local, 403 over LAN)
    let local_test_notif = client
        .post(format!(
            "http://127.0.0.1:{}/api/bridge/notification/test",
            fx.local_port
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(local_test_notif.status(), StatusCode::OK);

    let lan_test_notif = client
        .post(format!(
            "https://127.0.0.1:{}/api/bridge/notification/test",
            fx.lan_port
        ))
        .header(
            "Authorization",
            "Bearer phone-test-token-1234567890abcdef",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(lan_test_notif.status(), StatusCode::FORBIDDEN);

    // Bridge SSE stream sends : ping and replays events for other devices while suppressing echo
    let mut sse = client
        .get(format!(
            "https://127.0.0.1:{}/api/bridge/stream",
            fx.usb_port
        ))
        .header(
            "Authorization",
            "Bearer usb-test-key-1234567890abcdef123456",
        )
        .header("X-PhoneBox-Device", "devOther")
        .header("Last-Event-ID", "0")
        .send()
        .await
        .unwrap();
    assert_eq!(sse.status(), StatusCode::OK);
    let first_chunk = tokio::time::timeout(Duration::from_secs(2), sse.chunk())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let second_chunk = tokio::time::timeout(Duration::from_secs(2), sse.chunk())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&first_chunk),
        String::from_utf8_lossy(&second_chunk)
    );
    assert!(combined.contains(": ping"));
    assert!(combined.contains("event: clipboard"));
    assert!(combined.contains("from-phone"));

    // 2. Control Deck & extras read endpoints
    for path in [
        "/api/controls/state",
        "/api/controls/levels",
        "/api/controls/obs",
        "/api/calendar",
        "/api/feeds",
        "/api/photos",
        "/api/docker",
        "/api/obs",
        "/api/mqtt/status",
        "/api/steam",
        "/api/steam/library",
        "/api/steam/games",
        "/api/slack",
        "/api/slack/scopes",
        "/api/batteries",
        "/api/charge",
        "/api/spectrum",
        "/api/phone-mic",
    ] {
        let r = client
            .get(format!("http://127.0.0.1:{}{}", fx.local_port, path))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "GET {}", path);
    }

    // 3. Rule test + pause reflected in /api/state
    let rule_bad = client
        .post(format!("http://127.0.0.1:{}/api/rules/test", fx.local_port))
        .json(&serde_json::json!({ "when": "idle", "then": "night" }))
        .send()
        .await
        .unwrap();
    assert_eq!(rule_bad.status(), StatusCode::BAD_REQUEST);

    let rule_ok = client
        .post(format!("http://127.0.0.1:{}/api/rules/test", fx.local_port))
        .json(&serde_json::json!({ "when": "idle", "then": "notify", "text": "Break time" }))
        .send()
        .await
        .unwrap();
    assert_eq!(rule_ok.status(), StatusCode::OK);

    let pause: Value = client
        .post(format!(
            "http://127.0.0.1:{}/api/rules/pause?minutes=15",
            fx.local_port
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(pause["pausedUntil"].as_i64().is_some());

    let state_val: Value = client
        .get(format!("http://127.0.0.1:{}/api/state", fx.local_port))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(state_val["rulesPaused"], pause["pausedUntil"]);

    // 4. MQTT action refuses unknown/disallowed widget with 403
    let mqtt_act = client
        .post(format!(
            "http://127.0.0.1:{}/api/mqtt/action/lamp?widget=missing",
            fx.local_port
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(mqtt_act.status(), StatusCode::FORBIDDEN);

    // 5. Phone mic setup & charge test validation
    let mic_setup: Value = client
        .post(format!(
            "http://127.0.0.1:{}/api/phone-mic/setup",
            fx.local_port
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(mic_setup["ok"].is_boolean());
    assert!(mic_setup["message"].is_string());

    let charge_bad = client
        .post(format!(
            "http://127.0.0.1:{}/api/charge/test?action=bogus",
            fx.local_port
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(charge_bad.status(), StatusCode::BAD_REQUEST);

    // 6. macOS Dock snapshot & control gating + audio default direction validation
    let dock_snap: Value = client
        .get(format!("http://127.0.0.1:{}/api/dock", fx.local_port))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(dock_snap["supported"], true);
    assert_eq!(dock_snap["control"], false);

    let dock_forbidden = client
        .post(format!(
            "http://127.0.0.1:{}/api/dock/autohide",
            fx.local_port
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(dock_forbidden.status(), StatusCode::FORBIDDEN);

    let default_bad: Value = client
        .post(format!(
            "http://127.0.0.1:{}/api/controls/command/default?id=nonexistent&direction=input",
            fx.local_port
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(default_bad["ok"], false);

    let default_prefixed_bad: Value = client
        .post(format!(
            "http://127.0.0.1:{}/api/controls/command/default?id=in:nonexistent&op=all",
            fx.local_port
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(default_prefixed_bad["ok"], false);

    let dock_act_gated: Value = client
        .post(format!(
            "http://127.0.0.1:{}/api/controls/command/action?id=dock:autohide&op=focus",
            fx.local_port
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(dock_act_gated["ok"], false);
}

#[tokio::test]
async fn settings_html_and_macos_theme_api_info() {
    let fx = setup_fixture().await;
    let client = tls_client();

    let info: Value = client
        .get(format!("http://127.0.0.1:{}/api/info", fx.local_port))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    #[cfg(target_os = "macos")]
    {
        assert_eq!(info["os"], "macos");
        let theme = &info["macosTheme"];
        assert!(theme.is_object(), "expected macosTheme on macOS: {info}");
        let app = theme["appearance"].as_str().unwrap();
        assert!(app == "dark" || app == "light", "unexpected appearance: {app}");
        let hex = theme["accentHex"].as_str().unwrap();
        assert!(hex.starts_with('#') && hex.len() == 7, "unexpected hex: {hex}");
        assert!(theme["accentName"].as_str().is_some_and(|s| !s.is_empty()));
        assert!(theme["isGraphite"].is_boolean());
        assert!(theme["reduceTransparency"].is_boolean());
    }
    #[cfg(not(target_os = "macos"))]
    {
        assert!(info["macosTheme"].is_null());
    }

    let root = client
        .get(format!("http://127.0.0.1:{}/", fx.local_port))
        .send()
        .await
        .unwrap();
    assert_eq!(root.status(), StatusCode::OK);
    let html = root.text().await.unwrap();
    assert!(html.contains("id=\"macThemeCtrl\" hidden"));
    // the agent writes its system (and on macOS its theme) into the page, ahead of the page's own scripts
    let boot_at = html.find("window.__HD_BOOT = ").expect("boot data in the page");
    assert!(boot_at < html.find("<style>").unwrap());
    #[cfg(target_os = "macos")]
    assert!(html.contains("window.__HD_BOOT = {\"macosTheme\":{"), "{}", &html[boot_at..boot_at + 200]);
    assert!(html.contains("const isMac = osName === 'macos';"));
    assert!(html.contains("html.mac-ui.mac-glass"));
    assert!(html.contains("id=\"overviewBar\""));
    assert!(html.contains("id: 'wbInspectorPane'"));
    assert!(html.contains("id=\"palCats\""));
    assert!(html.contains("id=\"widgetGallery\""));
    assert!(html.contains("id=\"navToggleBtn\""));
    assert!(html.contains("idx-title-btn"));
    assert!(html.contains("id=\"deckSearch\""));
    assert!(html.contains("const STATUS_VALUES = ['weather.city']"));
    assert!(html.contains("id=\"openclawCard\""));
}

#[tokio::test]
async fn openclaw_settings_redaction_routes_and_voice_endpoints() {
    let fx = setup_fixture().await;
    let client = tls_client();

    let mut cfg = fx.state.cfg.get();
    cfg.open_claw.enabled = true;
    cfg.open_claw.token = Some("oc-secret-tok".into());
    cfg.open_claw.password = Some("oc-secret-pw".into());
    cfg.open_claw.voice.enabled = true;
    cfg.open_claw.voice.playback_target = "phone".into();
    let ver = fx.state.cfg.version();
    fx.state
        .cfg
        .save(&serde_json::to_string_pretty(&cfg).unwrap(), Some(ver))
        .unwrap();

    // /api/settings redacts openclaw token/password and exposes tokenSet/passwordSet
    let settings_raw = client
        .get(format!("http://127.0.0.1:{}/api/settings", fx.local_port))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!settings_raw.contains("oc-secret-tok"));
    assert!(!settings_raw.contains("oc-secret-pw"));
    let settings_json: Value = serde_json::from_str(&settings_raw).unwrap();
    assert_eq!(settings_json["openclaw"]["tokenSet"], true);
    assert_eq!(settings_json["openclaw"]["passwordSet"], true);

    // /api/config exposes safe public subset only
    let phone_cfg_raw = client
        .get(format!("http://127.0.0.1:{}/api/config", fx.local_port))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!phone_cfg_raw.contains("oc-secret-tok"));
    assert!(!phone_cfg_raw.contains("oc-secret-pw"));
    let phone_cfg: Value = serde_json::from_str(&phone_cfg_raw).unwrap();
    assert_eq!(phone_cfg["config"]["openclaw"]["enabled"], true);
    assert_eq!(phone_cfg["config"]["openclaw"]["playbackTarget"], "phone");

    // OpenClaw status, voice status, mute, and target endpoints respond cleanly
    let oc_status: Value = client
        .get(format!("http://127.0.0.1:{}/api/openclaw/status", fx.local_port))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(oc_status["gateway"]["enabled"], true);
    assert_eq!(oc_status["voice"]["state"], "idle");

    let muted: Value = client
        .post(format!(
            "http://127.0.0.1:{}/api/openclaw/voice/mute?muted=true",
            fx.local_port
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(muted["muted"], true);

    let target: Value = client
        .post(format!(
            "http://127.0.0.1:{}/api/openclaw/voice/target?target=both",
            fx.local_port
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(target["playbackTarget"], "both");

    let target_bad = client
        .post(format!(
            "http://127.0.0.1:{}/api/openclaw/voice/target?target=invalid",
            fx.local_port
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(target_bad.status(), StatusCode::BAD_REQUEST);

    // Hook / test / reconnect / phone-mic setup endpoints remain blocked over USB/LAN,
    // while phone-facing OpenClaw & PhoneMic endpoints are allowed over USB/LAN.
    let hook_usb = client
        .post(format!(
            "https://127.0.0.1:{}/api/hooks/openclaw/event",
            fx.usb_port
        ))
        .header(
            "Authorization",
            "Bearer usb-test-key-1234567890abcdef123456",
        )
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(hook_usb.status(), StatusCode::FORBIDDEN);

    let test_usb = client
        .post(format!(
            "https://127.0.0.1:{}/api/openclaw/test",
            fx.usb_port
        ))
        .header(
            "Authorization",
            "Bearer usb-test-key-1234567890abcdef123456",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(test_usb.status(), StatusCode::FORBIDDEN);

    let setup_usb = client
        .post(format!(
            "https://127.0.0.1:{}/api/phone-mic/setup",
            fx.usb_port
        ))
        .header(
            "Authorization",
            "Bearer usb-test-key-1234567890abcdef123456",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(setup_usb.status(), StatusCode::FORBIDDEN);

    for phone_path in [
        "/api/openclaw/status",
        "/api/openclaw/sessions",
        "/api/openclaw/voice/status",
        "/api/phone-mic",
    ] {
        let r_usb = client
            .get(format!("https://127.0.0.1:{}{}", fx.usb_port, phone_path))
            .header(
                "Authorization",
                "Bearer usb-test-key-1234567890abcdef123456",
            )
            .send()
            .await
            .unwrap();
        assert_eq!(r_usb.status(), StatusCode::OK, "USB GET {}", phone_path);

        let r_lan = client
            .get(format!("https://127.0.0.1:{}{}", fx.lan_port, phone_path))
            .header(
                "Authorization",
                "Bearer phone-test-token-1234567890abcdef",
            )
            .send()
            .await
            .unwrap();
        assert_eq!(r_lan.status(), StatusCode::OK, "LAN GET {}", phone_path);
    }
}

#[tokio::test]
async fn smart_devices_catalog_widgets_json_parity_and_settings_ui() {
    let core_widgets = std::fs::read(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../hyperdeck-core/assets/widgets.json"),
    )
    .unwrap();
    let server_widgets = std::fs::read(
        concat!(env!("CARGO_MANIFEST_DIR"), "/assets/widgets.json"),
    )
    .unwrap();
    assert_eq!(
        core_widgets, server_widgets,
        "hyperdeck-core and hyperdeck-server widgets.json copies must stay identical"
    );

    let fx = setup_fixture().await;
    let client = tls_client();

    let catalog: Value = client
        .get(format!("http://127.0.0.1:{}/api/catalog", fx.local_port))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let widgets = catalog["widgets"].as_array().unwrap();
    assert!(
        widgets.iter().any(|w| w["type"] == "smart-light" && w["category"] == "Smart Devices"),
        "smart-light missing from /api/catalog"
    );

    let js = client
        .get(format!("http://127.0.0.1:{}/panel/widgets/smart-light.js", fx.local_port))
        .send()
        .await
        .unwrap();
    assert_eq!(js.status(), StatusCode::OK);
    assert!(js.text().await.unwrap().contains("W['smart-light']"));

    let html = client
        .get(format!("http://127.0.0.1:{}/", fx.local_port))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(html.contains("id=\"bleLightingCard\""));
    assert!(html.contains("data-area=\"smart\""));
    assert!(html.contains("s.area.smart"));
    assert!(html.contains("const STATUS_VALUES = ['weather.city']"));
}

#[tokio::test]
async fn smart_devices_routes_security_redaction_and_control_gate() {
    let fx = setup_fixture().await;
    let client = tls_client();

    let peripheral_uuid = "11111111-2222-3333-4444-555555555555";
    let mut cfg = fx.state.cfg.get();
    cfg.smart_devices.enabled = false;
    cfg.smart_devices.lights = vec![hyperdeck_core::config::SmartLightConfig {
        id: "desk-strip".to_string(),
        name: "Desk Strip".to_string(),
        peripheral_id: peripheral_uuid.to_string(),
        ble_name: "LEDDMX-03-BDE8".to_string(),
        family: "auto".to_string(),
        auto_connect: false,
        spi_chip: 1,
        spi_pixels: 300,
        spi_order: 1,
        ..Default::default()
    }];
    cfg.pages.push(PageConfig {
        id: "lights".to_string(),
        title: "Lights".to_string(),
        enabled: true,
        widgets: Some(vec![WidgetConfig {
            id: "sl1".to_string(),
            widget_type: "smart-light".to_string(),
            w: 4,
            h: 4,
            options: Some(HashMap::from([
                ("lightId".to_string(), Value::String("desk-strip".to_string())),
                ("control".to_string(), Value::Bool(false)),
            ])),
            ..Default::default()
        }]),
        ..Default::default()
    });
    let ver = fx.state.cfg.version();
    let res = client
        .put(format!("http://127.0.0.1:{}/api/settings", fx.local_port))
        .header("X-Config-Version", ver.to_string())
        .json(&cfg)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // /api/config must omit raw peripheralId while keeping safe metadata
    let public_raw = client
        .get(format!("http://127.0.0.1:{}/api/config", fx.local_port))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!public_raw.contains(peripheral_uuid));
    let public_cfg: Value = serde_json::from_str(&public_raw).unwrap();
    assert_eq!(public_cfg["config"]["smartDevices"]["lights"][0]["id"], "desk-strip");

    // Localhost-only BLE routes succeed locally and are blocked on LAN/USB
    let local_status = client
        .get(format!("http://127.0.0.1:{}/api/smart-devices/ble/status", fx.local_port))
        .send()
        .await
        .unwrap();
    assert_eq!(local_status.status(), StatusCode::OK);
    let local_scan = client
        .post(format!("http://127.0.0.1:{}/api/smart-devices/ble/scan", fx.local_port))
        .json(&serde_json::json!({ "timeoutSec": 1.0 }))
        .send()
        .await
        .unwrap();
    assert_eq!(local_scan.status(), StatusCode::OK);
    let scan_json: Value = local_scan.json().await.unwrap();
    assert_eq!(scan_json["devices"][0]["detectedFamily"], "LEDDMX-03-");

    for blocked_path in [
        "/api/smart-devices/status",
        "/api/smart-devices/ble/status",
        "/api/smart-devices/audio/status",
        "/api/smart-devices/scan",
        "/api/smart-devices/ble/scan",
        "/api/smart-devices/lights/desk-strip/connect",
        "/api/smart-devices/lights/desk-strip/disconnect",
    ] {
        let method = if blocked_path.ends_with("status") {
            reqwest::Method::GET
        } else {
            reqwest::Method::POST
        };
        let r_lan = client
            .request(
                method.clone(),
                format!("https://127.0.0.1:{}{}", fx.lan_port, blocked_path),
            )
            .header("Authorization", "Bearer phone-test-token-1234567890abcdef")
            .send()
            .await
            .unwrap();
        assert_eq!(r_lan.status(), StatusCode::FORBIDDEN, "LAN {}", blocked_path);

        let r_usb = client
            .request(
                method,
                format!("https://127.0.0.1:{}{}", fx.usb_port, blocked_path),
            )
            .header("Authorization", "Bearer usb-test-key-1234567890abcdef123456")
            .send()
            .await
            .unwrap();
        assert_eq!(r_usb.status(), StatusCode::FORBIDDEN, "USB {}", blocked_path);
    }

    // Non-loopback command rejects when smartDevices.enabled is false
    let cmd_disabled = client
        .post(format!(
            "https://127.0.0.1:{}/api/smart-devices/lights/desk-strip/command",
            fx.lan_port
        ))
        .header("Authorization", "Bearer phone-test-token-1234567890abcdef")
        .json(&serde_json::json!({ "action": "power", "on": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(cmd_disabled.status(), StatusCode::FORBIDDEN);

    // Enable smartDevices, keep widget control=false -> still 403 over LAN, unknown id -> 404
    let mut cfg = fx.state.cfg.get();
    cfg.smart_devices.enabled = true;
    let ver = fx.state.cfg.version();
    assert_eq!(
        client
            .put(format!("http://127.0.0.1:{}/api/settings", fx.local_port))
            .header("X-Config-Version", ver.to_string())
            .json(&cfg)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    let cmd_unknown = client
        .post(format!(
            "https://127.0.0.1:{}/api/smart-devices/lights/missing-id/command",
            fx.lan_port
        ))
        .header("Authorization", "Bearer phone-test-token-1234567890abcdef")
        .json(&serde_json::json!({ "action": "power", "on": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(cmd_unknown.status(), StatusCode::NOT_FOUND);

    let cmd_no_opt_in = client
        .post(format!(
            "https://127.0.0.1:{}/api/smart-devices/lights/desk-strip/command",
            fx.lan_port
        ))
        .header("Authorization", "Bearer phone-test-token-1234567890abcdef")
        .json(&serde_json::json!({ "action": "power", "on": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(cmd_no_opt_in.status(), StatusCode::FORBIDDEN);

    // Turn control=true on widget -> succeeds over LAN & USB with MockBleTransport
    let mut cfg = fx.state.cfg.get();
    cfg.pages
        .iter_mut()
        .find(|p| p.id == "lights")
        .unwrap()
        .widgets
        .as_mut()
        .unwrap()[0]
        .set_opt("control", Value::Bool(true));
    let ver = fx.state.cfg.version();
    assert_eq!(
        client
            .put(format!("http://127.0.0.1:{}/api/settings", fx.local_port))
            .header("X-Config-Version", ver.to_string())
            .json(&cfg)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    let cmd_ok = client
        .post(format!(
            "https://127.0.0.1:{}/api/smart-devices/lights/desk-strip/command",
            fx.lan_port
        ))
        .header("Authorization", "Bearer phone-test-token-1234567890abcdef")
        .json(&serde_json::json!({ "action": "color", "r": 12, "g": 34, "b": 200 }))
        .send()
        .await
        .unwrap();
    assert_eq!(cmd_ok.status(), StatusCode::OK);
    let body: Value = cmd_ok.json().await.unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(body["light"]["connected"], true);
    assert_eq!(body["light"]["state"]["power"], true);
    assert_eq!(body["light"]["state"]["r"], 12);
    assert_eq!(body["light"]["state"]["g"], 34);
    assert_eq!(body["light"]["state"]["b"], 200);

    // Query-parameter command (empty POST body, as sent by Android WebView proxy) also succeeds
    let cmd_query_ok = client
        .post(format!(
            "https://127.0.0.1:{}/api/smart-devices/lights/desk-strip/command?action=brightness&value=42",
            fx.usb_port
        ))
        .header("Authorization", "Bearer usb-test-key-1234567890abcdef123456")
        .send()
        .await
        .unwrap();
    assert_eq!(cmd_query_ok.status(), StatusCode::OK);
    let q_body: Value = cmd_query_ok.json().await.unwrap();
    assert_eq!(q_body["ok"], true);
    assert_eq!(q_body["light"]["state"]["brightness"], 42);

    let usb_lights = client
        .get(format!("https://127.0.0.1:{}/api/smart-devices/lights", fx.usb_port))
        .header("Authorization", "Bearer usb-test-key-1234567890abcdef123456")
        .send()
        .await
        .unwrap();
    assert_eq!(usb_lights.status(), StatusCode::OK);
    let lights_json: Value = usb_lights.json().await.unwrap();
    assert_eq!(lights_json["enabled"], true);
    assert_eq!(lights_json["control"], true);
    assert_eq!(lights_json["lights"][0]["id"], "desk-strip");

    let modes_res = client
        .get(format!(
            "https://127.0.0.1:{}/api/smart-devices/modes?lightId=desk-strip",
            fx.lan_port
        ))
        .header("Authorization", "Bearer phone-test-token-1234567890abcdef")
        .send()
        .await
        .unwrap();
    assert_eq!(modes_res.status(), StatusCode::OK);
    let modes_json: Value = modes_res.json().await.unwrap();
    assert_eq!(modes_json["family"], "LEDDMX-03-");
    assert!(!modes_json["modes"].as_array().unwrap().is_empty());

    // Localhost-only audio status endpoint succeeds locally
    let audio_status = client
        .get(format!("http://127.0.0.1:{}/api/smart-devices/audio/status", fx.local_port))
        .send()
        .await
        .unwrap();
    assert_eq!(audio_status.status(), StatusCode::OK);
    let audio_json: Value = audio_status.json().await.unwrap();
    assert_eq!(audio_json["supported"], true);

    // Phone/Android query-parameter musicSyncStart / musicSyncConfig / musicSyncStop over USB
    let ms_start = client
        .post(format!(
            "https://127.0.0.1:{}/api/smart-devices/lights/desk-strip/command?action=musicSyncStart&mode=beatCycle&palette=ff2a6d,00f5d4&delayMs=180&autoDelay=false",
            fx.usb_port
        ))
        .header("Authorization", "Bearer usb-test-key-1234567890abcdef123456")
        .send()
        .await
        .unwrap();
    assert_eq!(ms_start.status(), StatusCode::OK);
    let ms_start_json: Value = ms_start.json().await.unwrap();
    assert_eq!(ms_start_json["light"]["state"]["musicSync"]["active"], true);
    assert_eq!(ms_start_json["light"]["state"]["musicSync"]["config"]["mode"], "beatCycle");
    assert_eq!(ms_start_json["light"]["state"]["musicSync"]["effectiveDelayMs"], 180);

    let ms_cfg = client
        .post(format!(
            "https://127.0.0.1:{}/api/smart-devices/lights/desk-strip/command?action=musicSyncConfig&mode=singleDynamic&primaryColor=38bdf8&beatPunch=85",
            fx.usb_port
        ))
        .header("Authorization", "Bearer usb-test-key-1234567890abcdef123456")
        .send()
        .await
        .unwrap();
    assert_eq!(ms_cfg.status(), StatusCode::OK);
    let ms_cfg_json: Value = ms_cfg.json().await.unwrap();
    assert_eq!(ms_cfg_json["light"]["state"]["musicSync"]["config"]["mode"], "singleDynamic");
    assert_eq!(ms_cfg_json["light"]["state"]["musicSync"]["config"]["primaryColor"], "#38bdf8");
    assert_eq!(ms_cfg_json["light"]["state"]["musicSync"]["config"]["beatPunch"], 85);

    let ms_stop = client
        .post(format!(
            "https://127.0.0.1:{}/api/smart-devices/lights/desk-strip/command?action=musicSyncStop",
            fx.usb_port
        ))
        .header("Authorization", "Bearer usb-test-key-1234567890abcdef123456")
        .send()
        .await
        .unwrap();
    assert_eq!(ms_stop.status(), StatusCode::OK);
    let ms_stop_json: Value = ms_stop.json().await.unwrap();
    assert_eq!(ms_stop_json["light"]["state"]["musicSync"]["active"], false);

    fx.state.smart_lights.shutdown().await;
}

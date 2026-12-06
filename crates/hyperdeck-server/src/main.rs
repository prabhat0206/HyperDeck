use hyperdeck_adb::AdbReverse;
use hyperdeck_bridge::bridge_stream::BridgeStream;
use hyperdeck_bridge::clipboard_bridge::ClipboardBridge;
use hyperdeck_bridge::mac_notifier::{FallbackNotifier, MacAppNotifier, MacNotifier, OsaScriptNotifier};
use hyperdeck_bridge::notification_bridge::NotificationBridge;
use hyperdeck_core::config::{AgentConfig, ConfigStore, Shortcut};
use hyperdeck_core::helpers::ValueRateGate;
use hyperdeck_core::avatar_store::AvatarStore;
use hyperdeck_core::media_stores::{ShortcutIconUploads, WallpaperStore};
use hyperdeck_core::pairing::PairingCodes;
use hyperdeck_core::paths::{try_write_ignored_usb, AppPaths, VERSION};
use hyperdeck_core::push::{PushStore, WakeSignal};
use hyperdeck_core::security::{free_loopback_port, port_problem, LanCertificate, UsbLink};
use hyperdeck_core::state::{
    BatteryTracker, PhonePresence, PhoneRegistry, StateFrameCache, StateSignal,
};
use hyperdeck_core::traits::{IdleSecondsProvider, TextPasteboard};
use hyperdeck_extras::batteries::BatteryMonitor;
use hyperdeck_extras::calendar::CalendarMonitor;
use hyperdeck_extras::cameras::CameraFeeds;
use hyperdeck_extras::charge_guard::{ChargeGuard, RunShortcutFn};
use hyperdeck_extras::console::{AppConsole, PhoneMic, SpectrumAnalyzer};
use hyperdeck_extras::control_deck::{BuiltinCmdFn, ControlDeck, KeysFn, ShortcutRunFn, TextFn};
use hyperdeck_extras::docker::DockerMonitor;
use hyperdeck_extras::feeds::FeedMonitor;
use hyperdeck_extras::home_assistant::HomeAssistant;
use hyperdeck_extras::mqtt::{MqttActions, MqttConnection, MqttFeed};
use hyperdeck_extras::obs::ObsMonitor;
use hyperdeck_extras::photos::PhotoFrame;
use hyperdeck_extras::rule_engine::{
    FrontAppFn, IdleSecFn, ProcessSetFn, RuleEngine, RuleShortcutRunFn, RuleShortcutStateFn,
};
use hyperdeck_extras::slack::SlackMonitor;
use hyperdeck_extras::steam::{SteamLibrary, SteamMonitor};
use hyperdeck_extras::stocks::{GubaFeed, StockService};
use hyperdeck_integrations::approvals::ApprovalStore;
use hyperdeck_integrations::discord::DiscordMonitor;
use hyperdeck_integrations::github::GitHubMonitor;
use hyperdeck_integrations::llamaswap::LlamaSwapMonitor;
use hyperdeck_integrations::lyrics::LyricsService;
use hyperdeck_integrations::media::MediaMonitor;
use hyperdeck_integrations::openclaw::OpenClawClient;
use hyperdeck_integrations::openclaw_voice::{OpenClawVoiceEngine, VoiceStartOptions};
use hyperdeck_integrations::opencode_approvals::OpenCodeApprovals;
use hyperdeck_integrations::plex::PlexControl;
use hyperdeck_integrations::quotas::QuotaMonitor;
use hyperdeck_integrations::sessions::SessionMonitor;
use hyperdeck_integrations::spotify::SpotifyControl;
use hyperdeck_macos::apps::AppCatalog;
use hyperdeck_macos::audio::AudioControl;
use hyperdeck_macos::command_runner::CommandRunner;
use hyperdeck_macos::dictation::Dictation;
use hyperdeck_macos::input::{KeySender, MacKeyboard};
use hyperdeck_macos::lock::{MacIdleProvider, MacSessionLock};
use hyperdeck_macos::launch_agent;
use hyperdeck_macos::menubar::{
    bundle_agent_status, can_run_menu_bar, first_launch_action, menu_bar_wanted,
    open_login_items_settings, request_menu_bar_stop, run_menu_bar, unregister_bundle_agent,
    AgentStatus, FirstLaunch,
};
use hyperdeck_macos::pasteboard::LazyPasteboard;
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
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tracing_subscriber::fmt::writer::MakeWriter;

const SERVICE_RESTART_CODE: i32 = 75;

#[derive(Clone)]
struct DualWriter {
    file: Arc<Mutex<Option<File>>>,
}

impl DualWriter {
    fn open(log_path: &Path) -> Self {
        if let Some(p) = log_path.parent() {
            let _ = std::fs::create_dir_all(p);
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)
            .ok();
        Self {
            file: Arc::new(Mutex::new(file)),
        }
    }
}

struct DualHandle {
    file: Arc<Mutex<Option<File>>>,
}

impl Write for DualHandle {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let _ = std::io::stdout().write_all(buf);
        if let Ok(mut guard) = self.file.lock() {
            if let Some(ref mut f) = *guard {
                let _ = f.write_all(buf);
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let _ = std::io::stdout().flush();
        if let Ok(mut guard) = self.file.lock() {
            if let Some(ref mut f) = *guard {
                let _ = f.flush();
            }
        }
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for DualWriter {
    type Writer = DualHandle;

    fn make_writer(&'a self) -> Self::Writer {
        DualHandle {
            file: self.file.clone(),
        }
    }
}

struct CliArgs {
    port: u16,
    config_path: Option<PathBuf>,
    print_install_dir: bool,
    write_ignored_usb: Option<PathBuf>,
    restart_wait: bool,
    register_agent: Option<String>,
    unregister_agent: Option<String>,
    /// `--setup-agent`: (re-)register the bundled agent and wait until it serves (installers).
    setup_agent: bool,
    raw_args: Vec<String>,
}

fn parse_cli() -> Result<CliArgs, String> {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let mut port: u16 = 8765;
    let mut port_seen = false;
    let mut config_path: Option<PathBuf> = None;
    let mut print_install_dir = false;
    let mut write_ignored_usb: Option<PathBuf> = None;
    let mut restart_wait = false;
    let mut register_agent: Option<String> = None;
    let mut unregister_agent: Option<String> = None;
    let mut setup_agent = false;

    let mut i = 0;
    while i < raw_args.len() {
        match raw_args[i].as_str() {
            "--port" => {
                if port_seen || i + 1 >= raw_args.len() {
                    return Err("--port requires one integer between 1024 and 65535".to_string());
                }
                let p: u16 = raw_args[i + 1]
                    .parse()
                    .map_err(|_| "--port requires one integer between 1024 and 65535".to_string())?;
                if p < 1024 {
                    return Err("--port requires one integer between 1024 and 65535".to_string());
                }
                port = p;
                port_seen = true;
                i += 2;
            }
            "--config" => {
                if i + 1 >= raw_args.len() {
                    return Err("--config requires a path".to_string());
                }
                config_path = Some(PathBuf::from(&raw_args[i + 1]));
                i += 2;
            }
            "--print-install-dir" => {
                print_install_dir = true;
                i += 1;
            }
            "--write-ignored-usb" => {
                if i + 1 >= raw_args.len() {
                    return Err("--write-ignored-usb requires an output path".to_string());
                }
                write_ignored_usb = Some(PathBuf::from(&raw_args[i + 1]));
                i += 2;
            }
            "--restart" => {
                restart_wait = true;
                i += 1;
            }
            "--register-agent" => {
                let name = raw_args
                    .get(i + 1)
                    .filter(|s| !s.starts_with("--"))
                    .cloned()
                    .unwrap_or_else(|| "com.prabhat.hyperdeck.agent.plist".to_string());
                i += if raw_args.get(i + 1).is_some_and(|s| !s.starts_with("--")) {
                    2
                } else {
                    1
                };
                register_agent = Some(name);
            }
            "--unregister-agent" => {
                let name = raw_args
                    .get(i + 1)
                    .filter(|s| !s.starts_with("--"))
                    .cloned()
                    .unwrap_or_else(|| "com.prabhat.hyperdeck.agent.plist".to_string());
                i += if raw_args.get(i + 1).is_some_and(|s| !s.starts_with("--")) {
                    2
                } else {
                    1
                };
                unregister_agent = Some(name);
            }
            "--setup-agent" => {
                setup_agent = true;
                i += 1;
            }
            _ => {
                i += 1;
            }
        }
    }

    Ok(CliArgs {
        port,
        config_path,
        print_install_dir,
        write_ignored_usb,
        restart_wait,
        register_agent,
        unregister_agent,
        setup_agent,
        raw_args,
    })
}

fn runs_under_launchd() -> bool {
    #[cfg(target_os = "macos")]
    {
        let xpc = std::env::var("XPC_SERVICE_NAME").unwrap_or_default();
        let ppid = unsafe { libc::getppid() };
        !xpc.is_empty() && xpc != "0" && ppid == 1
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// The LaunchAgent plist shipped in `Contents/Library/LaunchAgents` (see scripts/package-macos.sh).
const AGENT_PLIST_NAME: &str = "com.prabhat.hyperdeck.agent.plist";
const AGENT_LABEL: &str = "com.prabhat.hyperdeck.agent";

/// True when this process is the background agent started by launchd. `runs_under_launchd()` is
/// not enough: Finder/Dock opens also have launchd as parent and an `application.*` XPC name.
fn launched_as_agent() -> bool {
    std::env::var("HYPERDECK_LAUNCHD").as_deref() == Ok("1")
        || std::env::var("XPC_SERVICE_NAME").as_deref() == Ok(AGENT_LABEL)
}

fn wait_for_port(port: u16, within: Duration) -> bool {
    let addr = std::net::SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    false
}

/// Show Settings: the bundled native window (HyperDeck Settings.app) or, without it, the browser.
/// Blocking: some callers exit right after this, which would cancel a background launch.
fn open_settings(port: u16) {
    hyperdeck_macos::settings_window::open_blocking(port);
}

enum SetupOutcome {
    Running,
    NeedsApproval,
    Failed(String),
}

/// Install the per-user LaunchAgent for this binary and wait until it serves on `port`. Also used
/// after an update: reloading the job restarts it on the new binary. Older installs registered the
/// agent through SMAppService; that registration is removed first so only one agent runs.
fn setup_agent(port: u16) -> SetupOutcome {
    let Ok(exe) = std::env::current_exe() else {
        return SetupOutcome::Failed("cannot locate the HyperDeck binary".into());
    };
    let exe = exe.canonicalize().unwrap_or(exe);
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return SetupOutcome::Failed("HOME is not set".into());
    };
    if matches!(bundle_agent_status(AGENT_PLIST_NAME), AgentStatus::Enabled | AgentStatus::RequiresApproval) {
        let _ = unregister_bundle_agent(AGENT_PLIST_NAME);
        std::thread::sleep(Duration::from_secs(1));
    }
    if let Err(e) = launch_agent::install(&exe, &home) {
        // A LaunchAgent switched off in System Settings > General > Login Items refuses to load.
        if e.contains("not permitted") || e.contains("disabled") {
            return SetupOutcome::NeedsApproval;
        }
        return SetupOutcome::Failed(e);
    }
    if wait_for_port(port, Duration::from_secs(20)) {
        SetupOutcome::Running
    } else {
        SetupOutcome::Failed("the agent did not answer on the local port".into())
    }
}

/// Stop and remove the background agent (both the LaunchAgent and any old SMAppService entry).
fn remove_agent() {
    let _ = unregister_bundle_agent(AGENT_PLIST_NAME);
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        launch_agent::remove(&home);
    }
}

/// A plain open of HyperDeck.app from Finder/Dock sets up or starts the background agent itself, so
/// a downloaded app needs no Terminal step. Returns true when this process should exit afterwards
/// (the launchd-managed agent takes over).
fn handle_first_launch(cli: &CliArgs) -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let exe = exe.canonicalize().unwrap_or(exe);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let installed = home.as_deref().is_some_and(|h| launch_agent::installed_for(&exe, h));
    match first_launch_action(installed, &exe, home.as_deref(), launched_as_agent(), cli.raw_args.is_empty()) {
        FirstLaunch::RunHere => false,
        FirstLaunch::RunInPlace => {
            eprintln!("HyperDeck is running from {}; move HyperDeck.app to Applications so it can start in the background.", exe.display());
            false
        }
        FirstLaunch::StartAgent => {
            if !wait_for_port(cli.port, Duration::from_millis(500)) {
                let _ = launch_agent::kickstart();
            }
            if wait_for_port(cli.port, Duration::from_secs(10)) {
                open_settings(cli.port);
                return true;
            }
            finish_setup(cli.port)
        }
        FirstLaunch::SetupAgent => finish_setup(cli.port),
    }
}

fn finish_setup(port: u16) -> bool {
    match setup_agent(port) {
        SetupOutcome::Running => {
            open_settings(port);
            true
        }
        SetupOutcome::NeedsApproval => {
            open_login_items_settings();
            true
        }
        SetupOutcome::Failed(e) => {
            eprintln!("HyperDeck background agent did not start ({}); running in this window instead", e);
            false
        }
    }
}

fn acquire_single_instance_lock(lock_dir: &Path, port: u16, wait_restart: bool) -> Option<File> {
    let _ = std::fs::create_dir_all(lock_dir);
    let lock_path = lock_dir.join(format!("hyperdeck-{}.lock", port));
    let Ok(file) = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(&lock_path)
    else {
        return None;
    };
    let deadline = if wait_restart {
        Instant::now() + Duration::from_secs(15)
    } else {
        Instant::now()
    };
    loop {
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Some(file);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn read_frontmost_app() -> Option<String> {
    let out = std::process::Command::new("/usr/bin/osascript")
        .args([
            "-e",
            r#"tell application "System Events" to get name of first process whose frontmost is true"#,
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!name.is_empty()).then_some(name)
}

struct RunningAgent {
    state: AppState,
    opencode_approvals: Arc<OpenCodeApprovals>,
    menu_stopped: Arc<AtomicBool>,
    local_handle: tokio::task::JoinHandle<()>,
    usb_handle: tokio::task::JoinHandle<()>,
    lan_handle: Option<tokio::task::JoinHandle<()>>,
}

async fn start_agent(cli: &CliArgs, paths: &AppPaths) -> RunningAgent {
    let cfg_store = ConfigStore::new(paths.config_path.clone());
    cfg_store.persist_generated();

    let lan_cfg = cfg_store.get().lan;
    let lan_port_bound = lan_cfg.port.clamp(1024, 65535) as u16;
    let lan_port_problem = if lan_cfg.enabled && lan_port_bound != cli.port {
        port_problem(lan_port_bound, IpAddr::V4(Ipv4Addr::UNSPECIFIED)).map(str::to_string)
    } else {
        None
    };
    let active_lan_port =
        if lan_cfg.enabled && lan_port_bound != cli.port && lan_port_problem.is_none() {
            Some(lan_port_bound)
        } else {
            None
        };

    let cert = match LanCertificate::load_or_create(&paths.config_dir) {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("failed to load or generate TLS certificate: {}", e);
            std::process::exit(1);
        }
    };
    let tls_cfg = match cert.rustls_config() {
        Ok(t) => t,
        Err(e) => {
            tracing::error!("failed to initialize rustls server config: {}", e);
            std::process::exit(1);
        }
    };

    let usb_port = match free_loopback_port() {
        Ok(p) => p,
        Err(e) => {
            tracing::error!("failed to allocate USB loopback port: {}", e);
            std::process::exit(1);
        }
    };
    let usb = Arc::new(UsbLink::new(usb_port, cert.fingerprint.clone()));

    if let Some(problem) = port_problem(cli.port, IpAddr::V4(Ipv4Addr::LOCALHOST)) {
        tracing::error!(
            "HyperDeck can't start: local port {} is {} (close the program holding it and retry)",
            cli.port,
            problem
        );
        if !runs_under_launchd() {
            std::process::exit(1);
        }
        while port_problem(cli.port, IpAddr::V4(Ipv4Addr::LOCALHOST)).is_some() {
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        tracing::info!("port {} is free again: starting", cli.port);
    }

    let push = PushStore::new(paths.data_path());
    let _push_saver = push.spawn_saver();
    let state_signal = StateSignal::new();
    let presence = Arc::new(PhonePresence::default());
    let phones = Arc::new(PhoneRegistry::default());
    let batteries = Arc::new(BatteryTracker::default());
    let lock_provider = Arc::new(MacSessionLock);
    let adb = Arc::new(AdbReverse::new(
        cfg_store.clone(),
        usb.clone(),
        presence.clone(),
        batteries.clone(),
        Some(lock_provider),
    ));

    let system_monitor = SystemMonitor::new(cfg_store.clone());
    let ping_monitor = PingMonitor::new(cfg_store.clone());
    let audio_control = AudioControl::new(state_signal.clone());
    let privacy_monitor = Arc::new(PrivacyMonitor::new(cfg_store.clone()));
    let procs = ProcessMonitor::new();
    let apps = AppCatalog::new(cfg_store.clone());
    let shortcuts = Arc::new(ShortcutRunner::default());
    let command_runner = CommandRunner::new(cfg_store.clone());
    let dictation = Dictation::new(cfg_store.clone());

    let wake = WakeSignal::new();
    let idle: Arc<dyn IdleSecondsProvider> = Arc::new(MacIdleProvider);
    let discord = DiscordMonitor::new(cfg_store.clone());
    let sessions = SessionMonitor::new(cfg_store.clone());
    procs.set_session_lookup(sessions.clone());
    let github = GitHubMonitor::new(wake.clone());
    let quotas = QuotaMonitor::new(cfg_store.clone(), wake.clone(), paths.local_dir.clone());
    let llamaswap = LlamaSwapMonitor::new(cfg_store.clone());
    let approvals = ApprovalStore::new(push.clone());
    let openclaw = OpenClawClient::new(
        paths,
        cfg_store.clone(),
        approvals.clone(),
        push.clone(),
        idle.clone(),
    );
    sessions.set_openclaw(openclaw.clone());
    let openclaw_voice =
        OpenClawVoiceEngine::new(cfg_store.clone(), openclaw.clone(), push.clone());
    let opencode_approvals =
        OpenCodeApprovals::new(approvals.clone(), Some(cfg_store.clone()), idle.clone());
    let media = MediaMonitor::new(state_signal.clone());
    let lyrics = LyricsService::new(cfg_store.clone());
    let spotify = SpotifyControl::new(cfg_store.clone(), cli.port);
    let plex = PlexControl::new(cfg_store.clone());

    let telemetry = Arc::new(MacTelemetryProvider {
        system: system_monitor.clone(),
        ping: ping_monitor.clone(),
        audio: audio_control.clone(),
        privacy: privacy_monitor.clone(),
    });

    // Phase 4 Phone Bridge (hyperdeck-bridge)
    let bridge_stream = BridgeStream::new();
    let pasteboard: Arc<dyn TextPasteboard> = Arc::new(LazyPasteboard::new());
    let clipboard_bridge =
        ClipboardBridge::new(pasteboard, cfg_store.clone(), bridge_stream.clone());
    let notifier: Arc<dyn MacNotifier> = FallbackNotifier::new(
        Arc::new(MacAppNotifier::new(paths.config_dir.join("notifier"))),
        Arc::new(OsaScriptNotifier),
    );
    let notification_bridge = NotificationBridge::new(
        notifier,
        cfg_store.clone(),
        Some(clipboard_bridge.clone()),
        phones.clone(),
    );

    // Phase 4 Extras (hyperdeck-extras)
    let docker = DockerMonitor::new(cfg_store.clone());
    let ha = HomeAssistant::new(cfg_store.clone());
    let obs = ObsMonitor::new(cfg_store.clone());
    let mqtt_feed = MqttFeed::new(push.clone());
    let mqtt_conn = MqttConnection::new(cfg_store.clone(), mqtt_feed.clone());
    let mqtt_actions = MqttActions::new(cfg_store.clone(), push.clone(), mqtt_conn.clone());

    let phone_mic = PhoneMic::new(cfg_store.clone());

    let run_shortcut_fn: RunShortcutFn = {
        let sc_runner = shortcuts.clone();
        let p_store = push.clone();
        let a_ctrl = audio_control.clone();
        let proc_mon = procs.clone();
        let adb_ref = adb.clone();
        let pm_ref = phone_mic.clone();
        let ocv_ref = openclaw_voice.clone();
        Arc::new(move |cfg: &AgentConfig, id: &str| {
            if let Some(sc) = cfg.shortcuts.iter().find(|s| s.id == id) {
                if sc.cmd == "builtin:phone-mic" {
                    match sc.args.as_deref().unwrap_or("").trim().to_ascii_lowercase().as_str() {
                        "mute" => pm_ref.set_muted(true),
                        "unmute" => pm_ref.set_muted(false),
                        _ => {
                            pm_ref.toggle();
                        }
                    }
                    return Ok(());
                }
                if sc.cmd == "builtin:openclaw-talk" {
                    let arg = sc.args.as_deref().unwrap_or("").trim().to_ascii_lowercase();
                    let v_ref = ocv_ref.clone();
                    if let Ok(h) = tokio::runtime::Handle::try_current() {
                        h.spawn(async move {
                            let cur = v_ref.status()["state"].as_str().unwrap_or("idle").to_string();
                            let _ = match arg.as_str() {
                                "start" => v_ref.start_session(VoiceStartOptions::default()).await,
                                "stop" => v_ref.stop_session(Some("detach")).await,
                                "interrupt" => v_ref.interrupt(Some("shortcut")).await,
                                _ if cur == "idle" || cur == "error" => {
                                    v_ref.start_session(VoiceStartOptions::default()).await
                                }
                                _ if cur == "speaking" => v_ref.interrupt(Some("shortcut")).await,
                                _ => v_ref.stop_session(Some("detach")).await,
                            };
                        });
                    }
                    return Ok(());
                }
                if sc.cmd == "builtin:openclaw-say" {
                    let text = sc.args.as_deref().unwrap_or("").trim().to_string();
                    let v_ref = ocv_ref.clone();
                    if let Ok(h) = tokio::runtime::Handle::try_current() {
                        h.spawn(async move {
                            let _ = v_ref.speak_text(&text, None).await;
                        });
                    }
                    return Ok(());
                }
            }
            let sleep_flag = cfg.display.lock_phone_with_shortcut;
            let adb_inner = adb_ref.clone();
            let on_locked = move || {
                if sleep_flag {
                    if let Ok(h) = tokio::runtime::Handle::try_current() {
                        let a = adb_inner.clone();
                        h.spawn(async move {
                            a.sleep_phones().await;
                        });
                    }
                }
            };
            sc_runner.run(
                cfg,
                id,
                &p_store,
                &a_ctrl,
                Some(&proc_mon),
                false,
                None,
                Some(&on_locked),
            )
        })
    };

    let run_builtin_fn: BuiltinCmdFn = {
        let sc_runner = shortcuts.clone();
        let p_store = push.clone();
        let a_ctrl = audio_control.clone();
        let proc_mon = procs.clone();
        let adb_ref = adb.clone();
        let pm_ref = phone_mic.clone();
        let ocv_ref = openclaw_voice.clone();
        Arc::new(move |cfg: &AgentConfig, cmd: &str| {
            if cmd == "builtin:phone-mic" {
                pm_ref.toggle();
                return Ok(());
            }
            if cmd == "builtin:openclaw-talk" {
                let v_ref = ocv_ref.clone();
                if let Ok(h) = tokio::runtime::Handle::try_current() {
                    h.spawn(async move {
                        let cur = v_ref.status()["state"].as_str().unwrap_or("idle").to_string();
                        let _ = if cur == "idle" || cur == "error" {
                            v_ref.start_session(VoiceStartOptions::default()).await
                        } else if cur == "speaking" {
                            v_ref.interrupt(Some("builtin")).await
                        } else {
                            v_ref.stop_session(Some("detach")).await
                        };
                    });
                }
                return Ok(());
            }
            let sc = Shortcut {
                label: cmd.to_string(),
                cmd: cmd.to_string(),
                ..Default::default()
            };
            let sleep_flag = cfg.display.lock_phone_with_shortcut;
            let adb_inner = adb_ref.clone();
            let on_locked = move || {
                if sleep_flag {
                    if let Ok(h) = tokio::runtime::Handle::try_current() {
                        let a = adb_inner.clone();
                        h.spawn(async move {
                            a.sleep_phones().await;
                        });
                    }
                }
            };
            sc_runner.execute(
                &sc,
                Some(cfg),
                0,
                &p_store,
                &a_ctrl,
                Some(&proc_mon),
                None,
                Some(&on_locked),
            )
        })
    };

    let send_keys_fn: KeysFn = Arc::new(|spec: &str| KeySender::send_keys(spec));
    let type_text_fn: TextFn = Arc::new(|text: &str| MacKeyboard::type_text(text));

    let charge_guard = ChargeGuard::new(
        cfg_store.clone(),
        ha.clone(),
        batteries.clone(),
        push.clone(),
        run_shortcut_fn.clone(),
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
        run_shortcut_fn.clone() as ShortcutRunFn,
        run_builtin_fn,
        send_keys_fn,
        type_text_fn,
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

    let idle_fn: IdleSecFn = {
        let i = idle.clone();
        Arc::new(move || i.idle_seconds())
    };
    let procs_fn: ProcessSetFn = {
        let p = procs.clone();
        Arc::new(move || p.process_names())
    };
    let front_fn: FrontAppFn = Arc::new(read_frontmost_app);
    let rule_shortcut_run: RuleShortcutRunFn = run_shortcut_fn;
    let rule_shortcut_state: RuleShortcutStateFn = {
        let sc_runner = shortcuts.clone();
        let p_store = push.clone();
        let a_ctrl = audio_control.clone();
        Arc::new(move |cfg: &AgentConfig, id: &str| {
            sc_runner
                .states(cfg, &p_store, Some(&a_ctrl))
                .and_then(|m| m.get(id).copied())
        })
    };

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
        idle_fn,
        procs_fn,
        front_fn,
        rule_shortcut_run,
        rule_shortcut_state,
    );

    let http_client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .expect("reqwest client");

    let same_origins = vec![
        format!("http://127.0.0.1:{}", cli.port),
        format!("http://localhost:{}", cli.port),
    ];

    let shutdown_notify = Arc::new(Notify::new());
    let restart_requested = Arc::new(AtomicBool::new(false));
    let menu_stopped = Arc::new(AtomicBool::new(false));

    let state = AppState {
        local_port: cli.port,
        same_origins,
        paths: paths.clone(),
        cfg: cfg_store.clone(),
        push: push.clone(),
        wake,
        usb: usb.clone(),
        cert,
        active_lan_port,
        lan_port_bound,
        lan_port_problem: lan_port_problem.clone(),
        pairing: Arc::new(PairingCodes::new()),
        presence,
        phones,
        batteries,
        wallpaper: Arc::new(WallpaperStore::new(paths.config_dir.clone())),
        mac_look: Arc::new(hyperdeck_server::mac_look::MacLook::default()),
        avatars: Arc::new(AvatarStore::new(paths.config_dir.join("avatars"))),
        icons: Arc::new(ShortcutIconUploads::new(paths.icons_dir())),
        state_signal,
        state_frames: Arc::new(StateFrameCache::new(100)),
        ios_state_frames: Arc::new(StateFrameCache::new(100)),
        adb: adb.clone(),
        telemetry,
        audio: audio_control.clone(),
        procs: procs.clone(),
        apps,
        shortcuts,
        command_runner,
        dictation,
        value_rate_gate: Arc::new(ValueRateGate::default()),
        discord: discord.clone(),
        sessions: sessions.clone(),
        github: github.clone(),
        quotas: quotas.clone(),
        llamaswap: llamaswap.clone(),
        openclaw: openclaw.clone(),
        openclaw_voice: openclaw_voice.clone(),
        approvals: approvals.clone(),
        media: media.clone(),
        lyrics,
        spotify,
        plex,
        idle,
        bridge_stream,
        clipboard_bridge: clipboard_bridge.clone(),
        notification_bridge: notification_bridge.clone(),
        docker: docker.clone(),
        ha,
        obs: obs.clone(),
        mqtt_feed,
        mqtt_conn: mqtt_conn.clone(),
        mqtt_actions,
        charge_guard: charge_guard.clone(),
        control_deck: control_deck.clone(),
        rule_engine: rule_engine.clone(),
        calendar: calendar.clone(),
        feeds: feeds.clone(),
        photos,
        cameras: cameras.clone(),
        steam: steam.clone(),
        steam_library,
        slack: slack.clone(),
        device_batteries: device_batteries.clone(),
        app_console,
        stocks,
        guba,
        spectrum,
        phone_mic,
        timings: Arc::new(RequestTimings::default()),
        icon_commit: Arc::new(Mutex::new(())),
        shutdown_notify: shutdown_notify.clone(),
        restart_requested: restart_requested.clone(),
        http_client,
    };

    let local_listener = match bind_local_http(cli.port).await {
        Ok(l) => l,
        Err(e) => {
            tracing::error!("failed to bind local port {}: {}", cli.port, e);
            std::process::exit(1);
        }
    };
    let usb_listener = match bind_usb_https(usb_port).await {
        Ok(l) => l,
        Err(e) => {
            tracing::error!("failed to bind USB port {}: {}", usb_port, e);
            std::process::exit(1);
        }
    };
    let lan_listener = if let Some(lp) = active_lan_port {
        match bind_lan_https(lp).await {
            Ok(l) => Some(l),
            Err(e) => {
                tracing::warn!("Wi-Fi listener disabled on port {}: {}", lp, e);
                None
            }
        }
    } else {
        None
    };

    let router = build_router(state.clone());

    let local_handle = tokio::spawn(serve_http(
        local_listener,
        router.clone(),
        make_local_meta(cli.port),
        shutdown_notify.clone(),
    ));
    let usb_handle = tokio::spawn(serve_https(
        usb_listener,
        router.clone(),
        make_usb_meta(usb_port),
        tls_cfg.clone(),
        shutdown_notify.clone(),
    ));
    let lan_handle = lan_listener.map(|l| {
        tokio::spawn(serve_https(
            l,
            router.clone(),
            make_lan_meta(lan_port_bound),
            tls_cfg.clone(),
            shutdown_notify.clone(),
        ))
    });

    let _adb_handle = adb.clone().spawn();
    let _sys_handle = system_monitor.spawn();
    let _ping_handle = ping_monitor.spawn();
    let _audio_handle = audio_control.spawn();
    let _privacy_handle = privacy_monitor.spawn();
    let _procs_handle = procs.spawn();
    let _discord_handle = discord.clone().spawn();
    let _sessions_handle = sessions.clone().spawn();
    let _github_handle = github.clone().spawn();
    let _quotas_handles = quotas.clone().spawn();
    let _llamaswap_handles = llamaswap.clone().spawn();
    let _openclaw_handle = openclaw.clone().spawn();
    let _opencode_handle = opencode_approvals.clone().spawn();
    let _media_handle = media.clone().spawn();

    // Phase 4 background loops
    let _cb_handle = clipboard_bridge.clone().spawn();
    let _nb_handle = notification_bridge.clone().spawn();
    let _docker_handle = docker.clone().spawn();
    let _obs_handle = obs.clone().spawn();
    let _mqtt_handle = mqtt_conn.clone().spawn();
    let _charge_handle = charge_guard.clone().spawn();
    let _deck_handle = control_deck.clone().spawn();
    let _rules_handle = rule_engine.clone().spawn();
    let _cal_handle = calendar.clone().spawn();
    let _feeds_handle = feeds.clone().spawn();
    let _cam_handle = cameras.clone().spawn();
    let _steam_handle = steam.clone().spawn();
    let _slack_handle = slack.clone().spawn();
    let _bat_handle = device_batteries.clone().spawn();

    // SessionLockMonitor (1 Hz CGSession sync when followComputerLock is true)
    let lock_cfg = cfg_store.clone();
    let lock_adb = adb.clone();
    let lock_sd = shutdown_notify.clone();
    let _lock_handle = tokio::spawn(async move {
        let mut warned = false;
        let mut purge_ticks: u32 = 50; // trigger first malloc zone relief ~10s after boot, then every 60s
        loop {
            if lock_cfg.get_arc().display.follow_computer_lock {
                let available = lock_adb.sync_session(false).await;
                if !available && !warned {
                    tracing::warn!(
                        "Lock sync is unavailable; start the agent in the macOS GUI session"
                    );
                }
                warned = !available;
            } else {
                lock_adb.reset_session();
                warned = false;
            }
            purge_ticks = purge_ticks.saturating_add(1);
            if purge_ticks >= 60 {
                purge_ticks = 0;
                hyperdeck_macos::purge_unused_memory();
            }
            tokio::select! {
                _ = lock_sd.notified() => break,
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
        }
    });

    tracing::info!(
        "HyperDeck agent {} ready on http://127.0.0.1:{}, phone USB port {} (config: {})",
        VERSION,
        cli.port,
        usb_port,
        paths.config_path.display()
    );
    if let Some(ref prob) = lan_port_problem {
        tracing::warn!(
            "Wi-Fi is off: port {} could not be opened ({}). Choose another port in Settings › Wi-Fi",
            lan_port_bound,
            prob
        );
    }

    // The Mac's look (appearance, accent, desktop picture) for a panel that follows it: read every 3 s off the
    // runtime, and a change goes out with the next state frame. Stops with this agent (a restart starts a new one).
    let look_state = state.clone();
    let look_stopped = menu_stopped.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(3));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            if look_stopped.load(Ordering::Acquire) {
                break;
            }
            let st = look_state.clone();
            let changed = tokio::task::spawn_blocking(move || {
                let want_wallpaper = st.cfg.get().display.wallpaper.source == "mac";
                st.mac_look.refresh(want_wallpaper)
            })
            .await
            .unwrap_or(false);
            if changed {
                look_state.state_signal.poke();
            }
        }
    });

    // Wait for SIGINT, SIGTERM, or /api/restart shutdown
    let sd_sig = shutdown_notify.clone();
    let ms_sig = menu_stopped.clone();
    tokio::spawn(async move {
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = sigterm.recv() => {}
        }
        ms_sig.store(true, Ordering::Release);
        sd_sig.notify_waiters();
    });

    // Also mirror shutdown_notify (e.g. POST /api/restart) into menu_stopped and wake AppKit run loop
    let sd_watch = shutdown_notify.clone();
    let ms_watch = menu_stopped.clone();
    tokio::spawn(async move {
        sd_watch.notified().await;
        ms_watch.store(true, Ordering::Release);
        request_menu_bar_stop();
    });

    RunningAgent {
        state,
        opencode_approvals,
        menu_stopped,
        local_handle,
        usb_handle,
        lan_handle,
    }
}

async fn stop_agent(running: RunningAgent) {
    let state = running.state;
    // Remove adb reverse rules BEFORE tearing down listeners, matching AdbReverse.RemoveBeforeThePortCloses
    tokio::time::timeout(Duration::from_secs(4), state.adb.remove_own_rules_on_stop())
        .await
        .ok();
    state.push.flush_now();

    let _ = tokio::time::timeout(Duration::from_secs(2), running.local_handle).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), running.usb_handle).await;
    if let Some(h) = running.lan_handle {
        let _ = tokio::time::timeout(Duration::from_secs(2), h).await;
    }

    state.apps.stop();
    state.discord.stop();
    state.sessions.stop();
    state.github.stop();
    state.quotas.stop();
    state.llamaswap.stop();
    state.openclaw.stop();
    running.opencode_approvals.stop();
    state.media.stop();
    state.clipboard_bridge.stop();
    state.notification_bridge.stop();
    state.docker.stop();
    state.obs.stop();
    state.mqtt_conn.stop();
    state.charge_guard.stop();
    state.control_deck.stop();
    state.rule_engine.stop();
    state.calendar.stop();
    state.feeds.stop();
    state.cameras.stop();
    state.steam.stop();
    state.slack.stop();
    state.device_batteries.stop();
}

fn main() {
    let cli = match parse_cli() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {}", e);
            std::process::exit(2);
        }
    };

    if cli.setup_agent || cli.register_agent.is_some() {
        match setup_agent(cli.port) {
            SetupOutcome::Running => return,
            SetupOutcome::NeedsApproval => {
                eprintln!("HyperDeck needs your approval: allow it in System Settings > General > Login Items");
                open_login_items_settings();
                std::process::exit(3);
            }
            SetupOutcome::Failed(e) => {
                eprintln!("could not start HyperDeck background agent: {}", e);
                std::process::exit(1);
            }
        }
    }
    if cli.unregister_agent.is_some() {
        remove_agent();
        return;
    }

    let paths = AppPaths::resolve(cli.config_path.as_deref());

    if cli.print_install_dir {
        if let Some(ref out_path) = cli.write_ignored_usb {
            if !try_write_ignored_usb(out_path, &paths.config_path) {
                std::process::exit(1);
            }
        }
        println!("{}", paths.install_dir.display());
        return;
    }

    if handle_first_launch(&cli) {
        return;
    }

    let lock_dir = std::env::temp_dir();
    let Some(_instance_lock) =
        acquire_single_instance_lock(&lock_dir, cli.port, cli.restart_wait)
    else {
        let url = format!("http://127.0.0.1:{}/", cli.port);
        let _ = std::process::Command::new("open").arg(&url).spawn();
        return;
    };

    if cli.config_path.is_none() {
        if let Err(e) = paths.migrate_legacy_phonebox() {
            eprintln!("could not migrate legacy PhoneBox config: {}", e);
        }
        if let Err(e) = paths.ensure_default_config() {
            eprintln!("could not initialize default config: {}", e);
        }
    }
    paths.restrict_config();

    let writer = DualWriter::open(&paths.log_path);
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(writer)
        .with_ansi(false)
        .with_target(true)
        .compact()
        .init();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");

    let running = rt.block_on(start_agent(&cli, &paths));
    let restart_requested = running.state.restart_requested.clone();

    if menu_bar_wanted(&cli.raw_args) && can_run_menu_bar() {
        let adb_conn = running.state.adb.clone();
        let pres_conn = running.state.presence.clone();
        let stopped = running.menu_stopped.clone();
        let sd_restart = running.state.shutdown_notify.clone();
        let rr_restart = running.state.restart_requested.clone();
        let sd_quit = running.state.shutdown_notify.clone();
        let stopped_r = running.menu_stopped.clone();
        let stopped_q = running.menu_stopped.clone();

        run_menu_bar(
            VERSION,
            format!("http://127.0.0.1:{}/", cli.port),
            paths.log_path.to_string_lossy().into_owned(),
            paths.config_dir.to_string_lossy().into_owned(),
            move || adb_conn.connected() || pres_conn.is_connected(),
            move || stopped.load(Ordering::Acquire),
            move || {
                rr_restart.store(true, Ordering::Release);
                stopped_r.store(true, Ordering::Release);
                sd_restart.notify_waiters();
            },
            move || {
                stopped_q.store(true, Ordering::Release);
                sd_quit.notify_waiters();
            },
        );
    } else {
        let sd = running.state.shutdown_notify.clone();
        let ms = running.menu_stopped.clone();
        rt.block_on(async move {
            let fut = sd.notified();
            tokio::pin!(fut);
            fut.as_mut().enable();
            if !ms.load(Ordering::Acquire) {
                fut.await;
            }
        });
    }

    rt.block_on(stop_agent(running));

    if restart_requested.load(Ordering::Acquire) {
        if runs_under_launchd() {
            std::process::exit(SERVICE_RESTART_CODE);
        } else if let Ok(exe) = std::env::current_exe() {
            let raw_args: Vec<String> = std::env::args().skip(1).filter(|a| a != "--restart").collect();
            let mut cmd = std::process::Command::new(exe);
            cmd.args(&raw_args).arg("--restart");
            let _ = cmd.spawn();
        }
    }
}

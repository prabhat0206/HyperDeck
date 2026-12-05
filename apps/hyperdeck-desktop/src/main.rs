//! HyperDeck Settings window.
//!
//! A thin Tauri shell bundled inside HyperDeck.app (`Contents/Helpers/HyperDeck Settings.app`). The
//! background agent (`Contents/MacOS/hyperdeck`, a LaunchAgent with only a menu bar icon) launches it
//! from "Open Settings". The window shows the agent's own Settings page (`http://127.0.0.1:<port>/`),
//! so the page, its same-origin checks and its APIs are unchanged. While the window is open HyperDeck
//! has a Dock icon; closing the window (or ⌘Q) quits this helper only, so the Dock icon goes away and
//! the agent keeps running behind its menu bar icon.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use tauri::menu::{Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::utils::config::WindowEffectsConfig;
use tauri::webview::NewWindowResponse;
use tauri::window::{Effect, EffectState};
use tauri::{
    AppHandle, LogicalPosition, Manager, RunEvent, TitleBarStyle, WebviewUrl, WebviewWindow, WebviewWindowBuilder,
    WindowEvent,
};
use tauri_plugin_window_state::{AppHandleExt, StateFlags};

const DEFAULT_PORT: u16 = 8765;
const WINDOW: &str = "main";

/// `--port N` / `--port=N`, as passed by the agent; anything invalid falls back to the default.
fn parse_port<I: IntoIterator<Item = String>>(args: I) -> u16 {
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        let v = if a == "--port" { it.next() } else { a.strip_prefix("--port=").map(str::to_string) };
        if let Some(p) = v.and_then(|s| s.parse::<u16>().ok()).filter(|p| *p >= 1024) {
            return p;
        }
    }
    DEFAULT_PORT
}

fn settings_url(port: u16) -> url::Url {
    // `app=1` lets the page adapt to the native window (ignored by pages that do not care).
    url::Url::parse(&format!("http://127.0.0.1:{port}/?app=1")).expect("static URL")
}

/// Pages the window may show itself: the agent's Settings origin and the bundled startup screen.
/// Everything else (docs, GitHub, store links) opens in the user's browser.
fn stays_in_window(url: &url::Url, port: u16) -> bool {
    match url.scheme() {
        "tauri" | "about" | "data" => true,
        "http" => matches!(url.host_str(), Some("127.0.0.1") | Some("localhost")) && url.port() == Some(port),
        // The startup screen is served from the app's own origin on some platforms.
        "https" | "asset" => url.host_str() == Some("tauri.localhost"),
        _ => false,
    }
}

/// Hand a link the window does not show itself to the user's default browser (or mail app).
fn open_externally(url: &url::Url) {
    if matches!(url.scheme(), "http" | "https" | "mailto") {
        let _ = Command::new("/usr/bin/open").arg(url.as_str()).spawn();
    }
}

fn port_open(port: u16, within: Duration) -> bool {
    TcpStream::connect_timeout(&SocketAddr::from((Ipv4Addr::LOCALHOST, port)), within).is_ok()
}

/// The agent binary next to this helper: `HyperDeck.app/Contents/Helpers/HyperDeck Settings.app/
/// Contents/MacOS/hyperdeck-settings` -> `HyperDeck.app/Contents/MacOS/hyperdeck`.
fn agent_binary(helper_exe: &Path) -> Option<PathBuf> {
    let outer_contents = helper_exe.ancestors().nth(5)?; // [0] is the exe itself
    let agent = outer_contents.join("MacOS").join("hyperdeck");
    agent.is_file().then_some(agent)
}

fn show_status(window: &WebviewWindow, text: &str, is_error: bool) {
    let msg = text.replace('\\', "\\\\").replace('\'', "\\'");
    let _ = window.eval(format!("window.hdStatus && window.hdStatus('{msg}', {is_error})"));
}

/// Wait for the agent (starting it if needed), then open its Settings page in the window.
fn connect(window: WebviewWindow, port: u16) {
    std::thread::spawn(move || {
        if !port_open(port, Duration::from_millis(400)) {
            show_status(&window, "Starting the background agent…", false);
            let agent = std::env::current_exe().ok().and_then(|exe| agent_binary(&exe.canonicalize().unwrap_or(exe)));
            match agent {
                Some(bin) => {
                    let status = Command::new(&bin).args(["--setup-agent", "--port", &port.to_string()]).status();
                    match status.map(|s| s.code()) {
                        Ok(Some(0)) => {}
                        Ok(Some(3)) => show_status(
                            &window,
                            "HyperDeck needs your OK to run in the background: allow it in System Settings › General › Login Items. This window connects as soon as it is running.",
                            true,
                        ),
                        _ => show_status(
                            &window,
                            "The background agent did not start. This window keeps trying; you can also quit and reopen HyperDeck from Applications.",
                            true,
                        ),
                    }
                }
                None => show_status(&window, "Waiting for the HyperDeck agent…", false),
            }
            let started = Instant::now();
            while !port_open(port, Duration::from_millis(300)) {
                std::thread::sleep(Duration::from_millis(700));
                if started.elapsed() > Duration::from_secs(25) && started.elapsed() < Duration::from_secs(26) {
                    show_status(&window, "Still waiting for the HyperDeck agent…", true);
                }
            }
        }
        let _ = window.navigate(settings_url(port));
    });
}

/// Close the window and quit this helper (the agent and its menu bar icon keep running).
fn close_window(app: &AppHandle) {
    let _ = app.save_window_state(StateFlags::all());
    app.exit(0);
}

fn build_menu(app: &AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    let close_q = MenuItem::with_id(app, "close", "Close HyperDeck Window", true, Some("CmdOrCtrl+Q"))?;
    let close_w = MenuItem::with_id(app, "close", "Close Window", true, Some("CmdOrCtrl+W"))?;
    let reload = MenuItem::with_id(app, "reload", "Reload", true, Some("CmdOrCtrl+R"))?;
    let app_menu = Submenu::with_items(
        app,
        "HyperDeck",
        true,
        &[
            &PredefinedMenuItem::about(app, Some("About HyperDeck"), None)?,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::hide(app, None)?,
            &PredefinedMenuItem::hide_others(app, None)?,
            &PredefinedMenuItem::show_all(app, None)?,
            &PredefinedMenuItem::separator(app)?,
            &close_q,
        ],
    )?;
    let edit = Submenu::with_items(
        app,
        "Edit",
        true,
        &[
            &PredefinedMenuItem::undo(app, None)?,
            &PredefinedMenuItem::redo(app, None)?,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::cut(app, None)?,
            &PredefinedMenuItem::copy(app, None)?,
            &PredefinedMenuItem::paste(app, None)?,
            &PredefinedMenuItem::select_all(app, None)?,
        ],
    )?;
    let view = Submenu::with_items(app, "View", true, &[&reload, &PredefinedMenuItem::fullscreen(app, None)?])?;
    let window = Submenu::with_items(app, "Window", true, &[&PredefinedMenuItem::minimize(app, None)?, &close_w])?;
    Menu::with_items(app, &[&app_menu, &edit, &view, &window])
}

fn main() {
    let port = parse_port(std::env::args().skip(1));
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_window_state::Builder::default().build())
        .menu(build_menu)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "close" => close_window(app),
            "reload" => {
                if let Some(w) = app.get_webview_window(WINDOW) {
                    let _ = w.eval("location.reload()");
                }
            }
            _ => {}
        })
        .setup(move |app| {
            let window = WebviewWindowBuilder::new(app, WINDOW, WebviewUrl::App("index.html".into()))
                .title("HyperDeck")
                .inner_size(1200.0, 820.0)
                .min_inner_size(880.0, 600.0)
                .center()
                // Real macOS glass behind the page: the webview is transparent and the window carries
                // the system's window-background material, which follows Light/Dark and Reduce
                // Transparency by itself. The Settings page drops its own backdrop to show it
                // (`html.mac-app`, only when its appearance matches the system's).
                .transparent(true)
                .effects(WindowEffectsConfig {
                    effects: vec![Effect::UnderWindowBackground],
                    state: Some(EffectState::FollowsWindowActiveState),
                    radius: None,
                    color: None,
                    interactive: false,
                })
                // Unified title bar (like System Settings): the page's own header is the title bar.
                // The page reserves room for the traffic lights and marks the header as a drag
                // region (see capabilities/default.json and settings.html `html.in-app`).
                .title_bar_style(TitleBarStyle::Overlay)
                .hidden_title(true)
                .traffic_light_position(LogicalPosition::new(20.0, 27.0))
                .on_navigation(move |url| {
                    if stays_in_window(url, port) {
                        return true;
                    }
                    open_externally(url);
                    false
                })
                // `target="_blank"` links and window.open(): the browser, never a second window.
                .on_new_window(|url, _features| {
                    open_externally(&url);
                    NewWindowResponse::Deny
                })
                .build()?;
            connect(window, port);
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("failed to start the HyperDeck Settings window");

    app.run(|app, event| {
        if let RunEvent::WindowEvent { event: WindowEvent::CloseRequested { .. }, .. } = event {
            close_window(app);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn port_comes_from_args_or_defaults() {
        assert_eq!(parse_port(args(&["--port", "9001"])), 9001);
        assert_eq!(parse_port(args(&["--port=9002"])), 9002);
        assert_eq!(parse_port(args(&[])), DEFAULT_PORT);
        assert_eq!(parse_port(args(&["--port", "80"])), DEFAULT_PORT, "privileged ports are refused");
        assert_eq!(parse_port(args(&["--port", "nope"])), DEFAULT_PORT);
        assert_eq!(parse_port(args(&["-psn_0_12345", "--port", "8800"])), 8800, "Finder's -psn arg is ignored");
    }

    #[test]
    fn only_the_agent_origin_stays_in_the_window() {
        let ok = |s: &str| stays_in_window(&url::Url::parse(s).unwrap(), 8765);
        assert!(ok("http://127.0.0.1:8765/"));
        assert!(ok("http://localhost:8765/settings#general"));
        assert!(ok("tauri://localhost/index.html"));
        assert!(!ok("http://127.0.0.1:9999/"), "other local ports open in the browser");
        assert!(!ok("https://github.com/prabhat0206/HyperDeck"));
        assert!(!ok("http://example.com:8765/"));
        assert!(!ok("file:///etc/passwd"));
    }

    #[test]
    fn agent_binary_is_found_next_to_the_helper() {
        let root = std::env::temp_dir().join(format!("hd-helper-test-{}", std::process::id()));
        let helper = root.join("HyperDeck.app/Contents/Helpers/HyperDeck Settings.app/Contents/MacOS/hyperdeck-settings");
        let agent = root.join("HyperDeck.app/Contents/MacOS/hyperdeck");
        std::fs::create_dir_all(helper.parent().unwrap()).unwrap();
        std::fs::create_dir_all(agent.parent().unwrap()).unwrap();
        assert_eq!(agent_binary(&helper), None, "no agent file yet");
        std::fs::write(&agent, b"").unwrap();
        assert_eq!(agent_binary(&helper), Some(agent));
        let _ = std::fs::remove_dir_all(root);
    }
}

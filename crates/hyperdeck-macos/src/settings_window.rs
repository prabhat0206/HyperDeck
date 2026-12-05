//! Opening HyperDeck Settings.
//!
//! A packaged HyperDeck.app carries a native Settings window helper at
//! `Contents/Helpers/HyperDeck Settings.app` (apps/hyperdeck-desktop). The agent itself has no Dock
//! icon; the helper shows one while its window is open and quits when the window closes, so the
//! agent keeps running behind its menu bar icon. Without the helper (a dev build, `cargo run`), the
//! Settings page opens in the default browser as before.

use std::path::{Path, PathBuf};
use std::process::Command;

pub const HELPER_APP: &str = "HyperDeck Settings.app";

/// `HyperDeck.app/Contents/MacOS/hyperdeck` -> `HyperDeck.app/Contents/Helpers/HyperDeck Settings.app`.
pub fn helper_for(agent_exe: &Path) -> Option<PathBuf> {
    let contents = agent_exe.parent()?.parent()?;
    let helper = contents.join("Helpers").join(HELPER_APP);
    helper.join("Contents/MacOS").is_dir().then_some(helper)
}

fn helper_app() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    helper_for(&exe.canonicalize().unwrap_or(exe))
}

/// The port of a `http://127.0.0.1:<port>/...` Settings URL.
pub fn port_of(settings_url: &str) -> Option<u16> {
    let rest = settings_url.strip_prefix("http://")?;
    let host_port = rest.split('/').next()?;
    host_port.rsplit_once(':')?.1.parse().ok()
}

/// Show Settings and wait until it has been handed to LaunchServices: focus or launch the native
/// window, or fall back to the browser. For callers that exit right afterwards.
pub fn open_blocking(port: u16) {
    if let Some(app) = helper_app() {
        // LaunchServices activates the running window instead of starting a second one.
        let launched = Command::new("/usr/bin/open")
            .arg("-a")
            .arg(&app)
            .args(["--args", "--port", &port.to_string()])
            .status()
            .is_ok_and(|s| s.success());
        if launched {
            return;
        }
    }
    let _ = Command::new("/usr/bin/open").arg(format!("http://127.0.0.1:{port}/")).status();
}

/// `open_blocking` without blocking: for the menu bar's main-thread click handler.
pub fn open(port: u16) {
    std::thread::spawn(move || open_blocking(port));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helper_is_found_inside_the_app_bundle_only() {
        let root = std::env::temp_dir().join(format!("hd-settings-window-{}", std::process::id()));
        let agent = root.join("HyperDeck.app/Contents/MacOS/hyperdeck");
        std::fs::create_dir_all(agent.parent().unwrap()).unwrap();
        assert_eq!(helper_for(&agent), None, "no helper bundled: browser fallback");
        let helper = root.join("HyperDeck.app/Contents/Helpers/HyperDeck Settings.app");
        std::fs::create_dir_all(helper.join("Contents/MacOS")).unwrap();
        assert_eq!(helper_for(&agent), Some(helper));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn port_is_read_from_the_settings_url() {
        assert_eq!(port_of("http://127.0.0.1:8765/"), Some(8765));
        assert_eq!(port_of("http://127.0.0.1:9001"), Some(9001));
        assert_eq!(port_of("https://127.0.0.1:8765/"), None);
        assert_eq!(port_of("not a url"), None);
    }
}

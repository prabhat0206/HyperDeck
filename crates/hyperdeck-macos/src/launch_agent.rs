//! The HyperDeck background agent as a per-user LaunchAgent (`~/Library/LaunchAgents`).
//!
//! HyperDeck used `SMAppService` login items before. macOS ties those to a code-hash requirement
//! (LWCR) taken from the app's first build unless the app has an Apple Team ID, so for self-signed or
//! ad-hoc builds every update left launchd unable to start the agent (exit 78) until the user reset
//! Background Task Management. A classic LaunchAgent points at the binary by path, so an update is
//! "replace the app, restart the job".

use std::path::{Path, PathBuf};
use std::process::Command;

pub const LABEL: &str = "com.prabhat.hyperdeck.agent";

pub fn plist_path(home: &Path) -> PathBuf {
    home.join("Library/LaunchAgents").join(format!("{LABEL}.plist"))
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// The LaunchAgent definition for `exe`: start at login, restart after a crash (not after Quit),
/// and mark the process as the launchd-run agent (`HYPERDECK_LAUNCHD=1`).
pub fn plist_xml(exe: &Path) -> String {
    let exe = xml_escape(&exe.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{LABEL}</string>
	<key>ProgramArguments</key>
	<array>
		<string>{exe}</string>
	</array>
	<key>RunAtLoad</key>
	<true/>
	<key>KeepAlive</key>
	<dict>
		<key>SuccessfulExit</key>
		<false/>
	</dict>
	<key>ProcessType</key>
	<string>Interactive</string>
	<key>EnvironmentVariables</key>
	<dict>
		<key>PATH</key>
		<string>/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin</string>
		<key>HYPERDECK_LAUNCHD</key>
		<string>1</string>
	</dict>
</dict>
</plist>
"#
    )
}

/// True when the LaunchAgent exists and starts exactly this binary.
pub fn installed_for(exe: &Path, home: &Path) -> bool {
    std::fs::read_to_string(plist_path(home))
        .map(|s| s == plist_xml(exe))
        .unwrap_or(false)
}

fn gui_domain() -> String {
    format!("gui/{}", unsafe { libc::getuid() })
}

fn launchctl(args: &[&str]) -> Result<(), String> {
    let out = Command::new("/bin/launchctl").args(args).output().map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        let msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if msg.is_empty() { format!("launchctl {} failed", args[0]) } else { msg })
    }
}

/// Write the LaunchAgent for `exe` and (re)load it, which also restarts a running agent on the new
/// binary after an update.
pub fn install(exe: &Path, home: &Path) -> Result<(), String> {
    let path = plist_path(home);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    std::fs::write(&path, plist_xml(exe)).map_err(|e| e.to_string())?;
    let domain = gui_domain();
    let _ = launchctl(&["bootout", &format!("{domain}/{LABEL}")]);
    // bootout returns before the old job is fully gone; bootstrap can briefly report "in progress".
    let mut last = String::new();
    for _ in 0..10 {
        match launchctl(&["bootstrap", &domain, &path.to_string_lossy()]) {
            Ok(()) => return Ok(()),
            Err(e) => last = e,
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
    Err(last)
}

/// Start (or restart) the loaded agent.
pub fn kickstart() -> Result<(), String> {
    launchctl(&["kickstart", "-k", &format!("{}/{LABEL}", gui_domain())])
}

/// Stop the agent and delete its LaunchAgent plist.
pub fn remove(home: &Path) {
    let _ = launchctl(&["bootout", &format!("{}/{LABEL}", gui_domain())]);
    let _ = std::fs::remove_file(plist_path(home));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_escapes_the_path_and_detects_this_binary() {
        let exe = Path::new("/Applications/Tom & Jerry <x>.app/Contents/MacOS/hyperdeck");
        let xml = plist_xml(exe);
        assert!(xml.contains("<string>/Applications/Tom &amp; Jerry &lt;x&gt;.app/Contents/MacOS/hyperdeck</string>"));
        assert!(xml.contains("<key>HYPERDECK_LAUNCHD</key>"));

        let home = std::env::temp_dir().join(format!("hd-la-test-{}", std::process::id()));
        assert!(!installed_for(exe, &home));
        std::fs::create_dir_all(plist_path(&home).parent().unwrap()).unwrap();
        std::fs::write(plist_path(&home), plist_xml(exe)).unwrap();
        assert!(installed_for(exe, &home));
        assert!(!installed_for(Path::new("/Applications/Other.app/Contents/MacOS/hyperdeck"), &home));
        let _ = std::fs::remove_dir_all(&home);
    }
}

#![cfg(target_os = "macos")]

use std::ffi::{c_char, c_int, c_void, CString};

type MenuCb = extern "C" fn(tag: c_int, ctx: *mut c_void);
type PollCb = extern "C" fn(out_connected: *mut c_int, ctx: *mut c_void) -> c_int;

unsafe extern "C" {
    fn pb_menubar_can_run() -> c_int;
    fn pb_menubar_stop();
    fn pb_malloc_trim() -> usize;
    fn pb_menubar_run(
        version_utf8: *const c_char,
        callback: MenuCb,
        poll_fn: PollCb,
        ctx: *mut c_void,
    );
    fn pb_service_register_agent(
        plist_name_utf8: *const c_char,
        err_buf: *mut c_char,
        err_len: usize,
    ) -> c_int;
    fn pb_service_unregister_agent(
        plist_name_utf8: *const c_char,
        err_buf: *mut c_char,
        err_len: usize,
    ) -> c_int;
    fn pb_service_status(plist_name_utf8: *const c_char) -> c_int;
    fn pb_service_open_login_items();
}

struct MenuCtx {
    settings_url: String,
    log_path: String,
    config_dir: String,
    is_connected: Box<dyn Fn() -> bool + Send + Sync>,
    is_stopped: Box<dyn Fn() -> bool + Send + Sync>,
    on_restart: Box<dyn Fn() + Send + Sync>,
    on_quit: Box<dyn Fn() + Send + Sync>,
}

extern "C" fn on_menu_click(tag: c_int, raw: *mut c_void) {
    if raw.is_null() {
        return;
    }
    let ctx = unsafe { &*(raw as *const MenuCtx) };
    match tag {
        1 => {
            // The native Settings window when bundled (it quits on close; this agent keeps running).
            match crate::settings_window::port_of(&ctx.settings_url) {
                Some(port) => crate::settings_window::open(port),
                None => {
                    let _ = std::process::Command::new("/usr/bin/open").arg(&ctx.settings_url).spawn();
                }
            }
        }
        2 => (ctx.on_restart)(),
        3 => {
            let _ = std::process::Command::new("/usr/bin/open")
                .arg(&ctx.log_path)
                .spawn();
        }
        4 => {
            let _ = std::process::Command::new("/usr/bin/open")
                .arg(&ctx.config_dir)
                .spawn();
        }
        5 => (ctx.on_quit)(),
        _ => {}
    }
}

extern "C" fn on_poll(out_connected: *mut c_int, raw: *mut c_void) -> c_int {
    if raw.is_null() {
        return 1;
    }
    let ctx = unsafe { &*(raw as *const MenuCtx) };
    if !out_connected.is_null() {
        unsafe { *out_connected = if (ctx.is_connected)() { 1 } else { 0 } };
    }
    if (ctx.is_stopped)() { 1 } else { 0 }
}

pub fn menu_bar_wanted(args: &[String]) -> bool {
    let no_flag = args.iter().any(|a| a == "--no-menu-bar");
    let no_env = std::env::var("HYPERDECK_NO_MENU_BAR")
        .or_else(|_| std::env::var("DESKBOX_NO_MENU_BAR"))
        .or_else(|_| std::env::var("PHONEBOX_NO_MENU_BAR"))
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    let yes_flag = args.iter().any(|a| a == "--menu-bar");
    let in_bundle = std::env::current_exe()
        .ok()
        .is_some_and(|p| p.to_string_lossy().contains(".app/Contents/MacOS/"));
    !no_flag && !no_env && (in_bundle || yes_flag)
}

pub fn can_run_menu_bar() -> bool {
    unsafe { pb_menubar_can_run() != 0 }
}

pub fn request_menu_bar_stop() {
    unsafe { pb_menubar_stop() }
}

pub fn purge_unused_memory() -> usize {
    unsafe { pb_malloc_trim() }
}

#[allow(clippy::too_many_arguments)]
pub fn run_menu_bar(
    version: &str,
    settings_url: String,
    log_path: String,
    config_dir: String,
    is_connected: impl Fn() -> bool + Send + Sync + 'static,
    is_stopped: impl Fn() -> bool + Send + Sync + 'static,
    on_restart: impl Fn() + Send + Sync + 'static,
    on_quit: impl Fn() + Send + Sync + 'static,
) {
    let c_ver = CString::new(version).unwrap_or_else(|_| CString::new("").unwrap());
    let ctx = Box::new(MenuCtx {
        settings_url,
        log_path,
        config_dir,
        is_connected: Box::new(is_connected),
        is_stopped: Box::new(is_stopped),
        on_restart: Box::new(on_restart),
        on_quit: Box::new(on_quit),
    });
    let raw = Box::into_raw(ctx).cast::<c_void>();
    unsafe {
        pb_menubar_run(c_ver.as_ptr(), on_menu_click, on_poll, raw);
        let _ = Box::from_raw(raw.cast::<MenuCtx>());
    }
}

pub fn register_bundle_agent(plist_name: &str) -> Result<(), String> {
    let c_name = CString::new(plist_name).map_err(|e| e.to_string())?;
    let mut err_buf = [0u8; 512];
    let rc = unsafe {
        pb_service_register_agent(
            c_name.as_ptr(),
            err_buf.as_mut_ptr().cast::<c_char>(),
            err_buf.len(),
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        let end = err_buf.iter().position(|&b| b == 0).unwrap_or(err_buf.len());
        Err(String::from_utf8_lossy(&err_buf[..end]).into_owned())
    }
}

/// `SMAppService.status` of the agent plist bundled in `Contents/Library/LaunchAgents`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentStatus {
    NotRegistered,
    Enabled,
    /// Registered, but the user must allow it in System Settings > General > Login Items.
    RequiresApproval,
    /// Not known to Background Task Management yet. A never-registered agent reports this (not
    /// `NotRegistered`) on a fresh login-items database.
    NotFound,
    Unknown,
}

pub fn bundle_agent_status(plist_name: &str) -> AgentStatus {
    let Ok(c_name) = CString::new(plist_name) else {
        return AgentStatus::Unknown;
    };
    match unsafe { pb_service_status(c_name.as_ptr()) } {
        0 => AgentStatus::NotRegistered,
        1 => AgentStatus::Enabled,
        2 => AgentStatus::RequiresApproval,
        3 => AgentStatus::NotFound,
        _ => AgentStatus::Unknown,
    }
}

pub fn open_login_items_settings() {
    unsafe { pb_service_open_login_items() }
}

/// What a launch of the HyperDeck binary should do about the background agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirstLaunch {
    /// Start the agent in this process (launchd start, or a command-line / development run).
    RunHere,
    /// Opened from Applications without a LaunchAgent for this binary: install it, let launchd run it.
    SetupAgent,
    /// The LaunchAgent exists for this binary: make sure it runs, then just show Settings.
    StartAgent,
    /// Opened from a DMG, Downloads or a translocated copy: run for now, don't install this path.
    RunInPlace,
}

/// True for a HyperDeck.app installed in /Applications or ~/Applications (not a DMG/translocated copy).
pub fn is_installed_app(exe: &std::path::Path, home: Option<&std::path::Path>) -> bool {
    let s = exe.to_string_lossy();
    if !s.contains(".app/Contents/MacOS/") || s.contains("/AppTranslocation/") {
        return false;
    }
    if s.starts_with("/Applications/") {
        return true;
    }
    home.is_some_and(|h| exe.starts_with(h.join("Applications")))
}

/// Decide how a launch should treat the background agent; pure so it can be unit-tested.
/// `plain_launch` is true when there are no command-line arguments (a Finder/Dock open), and
/// `agent_installed` when the LaunchAgent already starts exactly this binary.
pub fn first_launch_action(
    agent_installed: bool,
    exe: &std::path::Path,
    home: Option<&std::path::Path>,
    as_agent: bool,
    plain_launch: bool,
) -> FirstLaunch {
    if as_agent || !plain_launch || !exe.to_string_lossy().contains(".app/Contents/MacOS/") {
        return FirstLaunch::RunHere;
    }
    if !is_installed_app(exe, home) {
        return FirstLaunch::RunInPlace;
    }
    if agent_installed {
        FirstLaunch::StartAgent
    } else {
        FirstLaunch::SetupAgent
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn menubar_stop_and_purge_are_safe_when_idle() {
        request_menu_bar_stop();
        let _ = purge_unused_memory();
    }

    #[test]
    fn first_launch_sets_up_only_for_plain_opens_of_an_installed_app() {
        let app = Path::new("/Applications/HyperDeck.app/Contents/MacOS/hyperdeck");
        let home = Path::new("/Users/me");
        let user_app = Path::new("/Users/me/Applications/HyperDeck.app/Contents/MacOS/hyperdeck");
        let dmg = Path::new("/Volumes/HyperDeck/HyperDeck.app/Contents/MacOS/hyperdeck");
        let moved = Path::new("/private/var/folders/x/AppTranslocation/AB12/d/HyperDeck.app/Contents/MacOS/hyperdeck");
        let dev = Path::new("/Users/me/src/HyperDeck/target/release/hyperdeck");
        use FirstLaunch::*;

        assert_eq!(first_launch_action(false, app, Some(home), false, true), SetupAgent);
        assert_eq!(first_launch_action(false, user_app, Some(home), false, true), SetupAgent);
        assert_eq!(first_launch_action(true, app, Some(home), false, true), StartAgent);
        // launchd starts and command-line runs never touch the agent
        assert_eq!(first_launch_action(false, app, Some(home), true, true), RunHere);
        assert_eq!(first_launch_action(false, app, Some(home), false, false), RunHere);
        assert_eq!(first_launch_action(false, dev, Some(home), false, true), RunHere);
        // a DMG or a translocated quarantine copy runs without installing its throwaway path
        assert_eq!(first_launch_action(false, dmg, Some(home), false, true), RunInPlace);
        assert_eq!(first_launch_action(false, moved, Some(home), false, true), RunInPlace);
        assert!(!is_installed_app(user_app, None));
    }
}

pub fn unregister_bundle_agent(plist_name: &str) -> Result<(), String> {
    let c_name = CString::new(plist_name).map_err(|e| e.to_string())?;
    let mut err_buf = [0u8; 512];
    let rc = unsafe {
        pb_service_unregister_agent(
            c_name.as_ptr(),
            err_buf.as_mut_ptr().cast::<c_char>(),
            err_buf.len(),
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        let end = err_buf.iter().position(|&b| b == 0).unwrap_or(err_buf.len());
        Err(String::from_utf8_lossy(&err_buf[..end]).into_owned())
    }
}

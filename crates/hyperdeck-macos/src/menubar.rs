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
            let _ = std::process::Command::new("/usr/bin/open")
                .arg(&ctx.settings_url)
                .spawn();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menubar_stop_and_purge_are_safe_when_idle() {
        request_menu_bar_stop();
        let _ = purge_unused_memory();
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

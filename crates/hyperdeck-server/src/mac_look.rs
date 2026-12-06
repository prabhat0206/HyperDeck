//! The Mac's look for the phone panel: its Light/Dark appearance, accent colour and Reduce Transparency setting, and
//! its desktop picture. The panel can follow the first three ("Follow Mac" colours and theme) and show the picture
//! behind its widgets (Settings › Display › Background: Mac desktop). A background loop calls `refresh` every few
//! seconds; the state frame carries `snapshot()`, so a change reaches the phone within a frame, not at the next
//! config read.

use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

/// The longer side of the desktop picture sent to the phone: sharp on a QHD phone in landscape, about 300-600 KB.
pub const WALLPAPER_MAX_PX: i32 = 2560;

#[derive(Default)]
pub struct MacLook {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    theme: Value,
    /// (path, modified time in ms) of the desktop picture last read, so an unchanged picture isn't re-encoded
    wp_key: Option<(String, i64)>,
    wp: Option<Arc<Vec<u8>>>,
    wp_rev: Option<String>,
    /// why there is no picture: "none" (no desktop picture file, e.g. a colour or a rotating folder) or "unreadable"
    wp_problem: Option<&'static str>,
}

impl MacLook {
    /// What the panel needs, for the state frame. `Null` off macOS.
    pub fn snapshot(&self) -> Value {
        let g = self.inner.lock().unwrap();
        if g.theme.is_null() && g.wp_rev.is_none() && g.wp_problem.is_none() {
            return Value::Null;
        }
        json!({
            "appearance": g.theme.get("appearance"),
            "accentHex": g.theme.get("accentHex"),
            "accentInk": g.theme.get("accentInk"),
            "reduceTransparency": g.theme.get("reduceTransparency"),
            "wallpaperRev": g.wp_rev,
            "wallpaperProblem": g.wp_problem,
        })
    }

    /// The desktop picture as JPEG, and its revision, while the Mac-desktop background is in use.
    pub fn wallpaper(&self) -> Option<(Arc<Vec<u8>>, String)> {
        let g = self.inner.lock().unwrap();
        Some((g.wp.clone()?, g.wp_rev.clone()?))
    }

    /// Reads the Mac's appearance and, when `want_wallpaper`, its desktop picture. Returns whether anything the panel
    /// sees changed. Blocking (CoreFoundation preferences, ImageIO): call it off the async runtime.
    pub fn refresh(&self, want_wallpaper: bool) -> bool {
        #[cfg(target_os = "macos")]
        {
            let theme = serde_json::to_value(hyperdeck_macos::theme::read_macos_theme()).unwrap_or(Value::Null);
            let mut changed = false;
            {
                let mut g = self.inner.lock().unwrap();
                if g.theme != theme {
                    g.theme = theme;
                    changed = true;
                }
            }
            if want_wallpaper {
                changed |= self.refresh_wallpaper();
            } else {
                let mut g = self.inner.lock().unwrap();
                // not in use: free the picture (a few hundred KB) and read it afresh when it is turned on again
                if g.wp.is_some() || g.wp_problem.is_some() {
                    *g = Inner { theme: std::mem::take(&mut g.theme), ..Inner::default() };
                    changed = true;
                }
            }
            changed
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = want_wallpaper;
            false
        }
    }

    #[cfg(target_os = "macos")]
    fn refresh_wallpaper(&self) -> bool {
        use hyperdeck_macos::wallpaper::{desktop_picture_jpeg, desktop_picture_path};
        let key = desktop_picture_path().map(|p| {
            let mtime = std::fs::metadata(&p)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_millis() as i64);
            (p, mtime)
        });
        if self.inner.lock().unwrap().wp_key == key && key.is_some() {
            return false;
        }
        let (wp, problem) = match &key {
            None => (None, Some("none")),
            Some((path, _)) => match desktop_picture_jpeg(path, WALLPAPER_MAX_PX) {
                Some(jpeg) => (Some(Arc::new(jpeg)), None),
                None => (None, Some("unreadable")),
            },
        };
        let rev = wp.as_ref().map(|b| hyperdeck_core::media_stores::content_revision(b).to_string());
        let mut g = self.inner.lock().unwrap();
        let changed = g.wp_rev != rev || g.wp_problem != problem;
        g.wp_key = key;
        g.wp = wp;
        g.wp_rev = rev;
        g.wp_problem = problem;
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_is_null_until_something_is_known() {
        assert!(MacLook::default().snapshot().is_null());
        assert!(MacLook::default().wallpaper().is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn refresh_reads_the_theme_and_frees_the_picture_when_off() {
        let look = MacLook::default();
        look.refresh(false);
        let snap = look.snapshot();
        let app = snap["appearance"].as_str().unwrap_or_default();
        assert!(app == "dark" || app == "light", "{snap}");
        assert!(look.wallpaper().is_none());
        assert!(snap["wallpaperRev"].is_null());
    }
}

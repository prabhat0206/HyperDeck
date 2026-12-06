//! The Mac's desktop picture (main screen), for the phone panel's "Mac desktop" background.

use std::ffi::{c_char, c_int, c_uchar, c_void, CStr, CString};

unsafe extern "C" {
    fn pb_wallpaper_path() -> *mut c_char;
    fn pb_wallpaper_jpeg(path: *const c_char, max_px: c_int, out_len: *mut usize) -> *mut c_uchar;
    fn pb_wallpaper_free(p: *mut c_void);
}

/// The file the main screen's desktop picture comes from; `None` without a screen or for a folder/rotation.
pub fn desktop_picture_path() -> Option<String> {
    let ptr = unsafe { pb_wallpaper_path() };
    if ptr.is_null() {
        return None;
    }
    let s = unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
    unsafe { pb_wallpaper_free(ptr.cast()) };
    (!s.is_empty()).then_some(s)
}

/// The picture at `path` as JPEG, its longer side at most `max_px`; `None` if ImageIO can't read it.
pub fn desktop_picture_jpeg(path: &str, max_px: i32) -> Option<Vec<u8>> {
    let c = CString::new(path).ok()?;
    let mut len = 0usize;
    let ptr = unsafe { pb_wallpaper_jpeg(c.as_ptr(), max_px, &mut len) };
    if ptr.is_null() || len == 0 {
        return None;
    }
    let bytes = unsafe { std::slice::from_raw_parts(ptr, len) }.to_vec();
    unsafe { pb_wallpaper_free(ptr.cast()) };
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_desktop_picture_when_there_is_one() {
        // a machine without a window server (CI) has no screen; that is fine, it just returns None
        let Some(path) = desktop_picture_path() else { return };
        if let Some(jpeg) = desktop_picture_jpeg(&path, 800) {
            assert!(jpeg.starts_with(&[0xFF, 0xD8]), "not a JPEG");
        }
    }

    #[test]
    fn encodes_a_built_in_wallpaper_as_jpeg() {
        let dir = std::path::Path::new("/System/Library/Desktop Pictures");
        let Some(pic) = std::fs::read_dir(dir).ok().and_then(|it| {
            it.flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|x| x == "heic" || x == "jpg" || x == "png"))
        }) else { return };
        let jpeg = desktop_picture_jpeg(pic.to_str().unwrap(), 1200).expect("ImageIO reads a built-in wallpaper");
        assert!(jpeg.starts_with(&[0xFF, 0xD8]), "not a JPEG");
        assert!(jpeg.len() < 1_500_000, "a 1200 px JPEG should be well under 1.5 MB, got {}", jpeg.len());
    }
}

#![cfg(target_os = "macos")]

use hyperdeck_core::traits::TextPasteboard;
use std::ffi::{c_char, c_int, c_void, CString};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

unsafe extern "C" {
    fn pb_pasteboard_new(name_utf8: *const c_char) -> *mut c_void;
    fn pb_pasteboard_free(handle: *mut c_void);
    fn pb_pasteboard_release_globally(handle: *mut c_void);
    fn pb_pasteboard_change_count(handle: *mut c_void, out_count: *mut i64) -> c_int;
    fn pb_pasteboard_access_denied(handle: *mut c_void) -> c_int;
    fn pb_pasteboard_read_shareable_text(
        handle: *mut c_void,
        max_bytes: usize,
        out_refused: *mut c_int,
        out_utf8: *mut *mut c_char,
        out_len: *mut usize,
    ) -> c_int;
    fn pb_pasteboard_free_buf(buf: *mut c_void);
    fn pb_pasteboard_can_share(
        handle: *mut c_void,
        expected_count: i64,
        out_can: *mut c_int,
    ) -> c_int;
    fn pb_pasteboard_write_text(
        handle: *mut c_void,
        bytes: *const c_char,
        len: usize,
        out_count: *mut i64,
    ) -> c_int;
    fn pb_pasteboard_declare_extra_type(handle: *mut c_void, uti_utf8: *const c_char) -> c_int;
}

pub struct MacPasteboard {
    handle: *mut c_void,
    gate: Mutex<()>,
    last_refused: AtomicBool,
}

unsafe impl Send for MacPasteboard {}
unsafe impl Sync for MacPasteboard {}

impl MacPasteboard {
    pub fn general() -> Result<Self, String> {
        Self::with_name(None)
    }

    pub fn with_name(name: Option<&str>) -> Result<Self, String> {
        let handle = match name {
            Some(n) => {
                let c = CString::new(n).map_err(|_| "invalid pasteboard name".to_string())?;
                unsafe { pb_pasteboard_new(c.as_ptr()) }
            }
            None => unsafe { pb_pasteboard_new(ptr::null()) },
        };
        if handle.is_null() {
            return Err("NSPasteboard is not available".to_string());
        }
        Ok(Self {
            handle,
            gate: Mutex::new(()),
            last_refused: AtomicBool::new(false),
        })
    }

    pub fn declare_extra_type(&self, uti: &str) -> bool {
        let Ok(c) = CString::new(uti) else {
            return false;
        };
        let _guard = self.gate.lock().unwrap();
        unsafe { pb_pasteboard_declare_extra_type(self.handle, c.as_ptr()) != 0 }
    }

    pub fn release_globally(&self) {
        let _guard = self.gate.lock().unwrap();
        unsafe { pb_pasteboard_release_globally(self.handle) };
    }
}

impl Drop for MacPasteboard {
    fn drop(&mut self) {
        unsafe { pb_pasteboard_free(self.handle) };
        self.handle = ptr::null_mut();
    }
}

impl TextPasteboard for MacPasteboard {
    fn change_count(&self) -> Result<i64, String> {
        let _guard = self.gate.lock().unwrap();
        let mut count = 0i64;
        if unsafe { pb_pasteboard_change_count(self.handle, &mut count) } == 0 {
            return Err("The macOS pasteboard did not complete changeCount".to_string());
        }
        Ok(count)
    }

    fn read_shareable_text(&self, max_bytes: usize) -> Result<Option<String>, String> {
        let _guard = self.gate.lock().unwrap();
        self.last_refused.store(false, Ordering::Release);
        let mut refused: c_int = 0;
        let mut ptr_out: *mut c_char = ptr::null_mut();
        let mut len: usize = 0;
        let ok = unsafe {
            pb_pasteboard_read_shareable_text(
                self.handle,
                max_bytes,
                &mut refused,
                &mut ptr_out,
                &mut len,
            )
        };
        if ok == 0 {
            if !ptr_out.is_null() {
                unsafe { pb_pasteboard_free_buf(ptr_out.cast()) };
            }
            return Err("The macOS pasteboard did not complete read".to_string());
        }
        if refused != 0 {
            self.last_refused.store(true, Ordering::Release);
        }
        if ptr_out.is_null() || len == 0 {
            return Ok(None);
        }
        let bytes = unsafe { std::slice::from_raw_parts(ptr_out.cast::<u8>(), len) };
        let text = String::from_utf8_lossy(bytes).into_owned();
        unsafe { pb_pasteboard_free_buf(ptr_out.cast()) };
        if text.is_empty() {
            Ok(None)
        } else {
            Ok(Some(text))
        }
    }

    fn can_share(&self, change_count: i64) -> Result<bool, String> {
        let _guard = self.gate.lock().unwrap();
        let mut can: c_int = 0;
        if unsafe { pb_pasteboard_can_share(self.handle, change_count, &mut can) } == 0 {
            return Err("The macOS pasteboard did not complete canShare".to_string());
        }
        Ok(can != 0)
    }

    fn last_read_refused(&self) -> bool {
        self.last_refused.load(Ordering::Acquire)
    }

    fn access_denied(&self) -> bool {
        let _guard = self.gate.lock().unwrap();
        unsafe { pb_pasteboard_access_denied(self.handle) != 0 }
    }

    fn write_text(&self, text: &str) -> Option<i64> {
        let _guard = self.gate.lock().unwrap();
        let mut count = 0i64;
        let bytes = text.as_bytes();
        let ptr = if bytes.is_empty() {
            c"".as_ptr()
        } else {
            bytes.as_ptr().cast::<c_char>()
        };
        let ok = unsafe { pb_pasteboard_write_text(self.handle, ptr, bytes.len(), &mut count) };
        (ok != 0).then_some(count)
    }
}

/// Lazily initializes `MacPasteboard::general()` on first access so starting the
/// agent with clipboard sharing off never touches `NSPasteboard`.
#[derive(Default)]
pub struct LazyPasteboard {
    inner: OnceLock<Result<MacPasteboard, String>>,
}

impl LazyPasteboard {
    pub fn new() -> Self {
        Self::default()
    }

    fn get(&self) -> Result<&MacPasteboard, String> {
        self.inner
            .get_or_init(|| {
                let res = MacPasteboard::general();
                if let Err(ref e) = res {
                    tracing::warn!("clipboard bridge: {}", e);
                }
                res
            })
            .as_ref()
            .map_err(Clone::clone)
    }
}

impl TextPasteboard for LazyPasteboard {
    fn change_count(&self) -> Result<i64, String> {
        self.get()?.change_count()
    }

    fn read_shareable_text(&self, max_bytes: usize) -> Result<Option<String>, String> {
        self.get()?.read_shareable_text(max_bytes)
    }

    fn can_share(&self, change_count: i64) -> Result<bool, String> {
        self.get()?.can_share(change_count)
    }

    fn last_read_refused(&self) -> bool {
        self.inner
            .get()
            .and_then(|r| r.as_ref().ok())
            .is_some_and(|p| p.last_read_refused())
    }

    fn access_denied(&self) -> bool {
        self.get().is_ok_and(|p| p.access_denied())
    }

    fn write_text(&self, text: &str) -> Option<i64> {
        self.get().ok()?.write_text(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_pasteboard_read_write_nul_and_concealed_marker() {
        let name = format!("com.prabhat.hyperdeck.test.{}", uuid::Uuid::new_v4());
        let pb = MacPasteboard::with_name(Some(&name)).unwrap();

        let c1 = pb.write_text("hello\0world").unwrap();
        assert_eq!(pb.change_count().unwrap(), c1);
        assert!(pb.can_share(c1).unwrap());
        assert_eq!(
            pb.read_shareable_text(64 * 1024).unwrap().as_deref(),
            Some("hello\0world")
        );

        // Concealed marker blocks reading and sharing without moving changeCount
        assert!(pb.declare_extra_type("org.nspasteboard.ConcealedType"));
        assert!(!pb.can_share(c1).unwrap());
        assert_eq!(pb.read_shareable_text(64 * 1024).unwrap(), None);
        assert!(!pb.last_read_refused());

        pb.release_globally();
    }
}

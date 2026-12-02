#![cfg(target_os = "macos")]

use crate::sys_ffi::{
    cfdict_get_bool, CFRelease, CGEventSourceSecondsSinceLastEventType,
    CGSessionCopyCurrentDictionary, CG_ANY_INPUT_EVENT_TYPE,
    CG_EVENT_SOURCE_STATE_COMBINED_SESSION_STATE,
};
use hyperdeck_core::traits::{IdleSecondsProvider, SessionLockProvider};

#[derive(Default)]
pub struct MacSessionLock;

impl MacSessionLock {
    pub fn read_locked() -> Option<bool> {
        unsafe {
            let session = CGSessionCopyCurrentDictionary();
            if session.is_null() {
                return None;
            }
            let on_console = cfdict_get_bool(session, "kCGSSessionOnConsoleKey");
            let locked = cfdict_get_bool(session, "CGSSessionScreenIsLocked");
            CFRelease(session);
            Some(on_console == Some(false) || locked == Some(true))
        }
    }
}

impl SessionLockProvider for MacSessionLock {
    fn is_locked(&self) -> Option<bool> {
        Self::read_locked()
    }
}

#[derive(Default)]
pub struct MacIdleProvider;

impl MacIdleProvider {
    pub fn read_idle_seconds() -> f64 {
        let secs = unsafe {
            CGEventSourceSecondsSinceLastEventType(
                CG_EVENT_SOURCE_STATE_COMBINED_SESSION_STATE,
                CG_ANY_INPUT_EVENT_TYPE,
            )
        };
        if secs.is_finite() && secs >= 0.0 {
            secs
        } else {
            0.0
        }
    }
}

impl IdleSecondsProvider for MacIdleProvider {
    fn idle_seconds(&self) -> f64 {
        Self::read_idle_seconds()
    }
}

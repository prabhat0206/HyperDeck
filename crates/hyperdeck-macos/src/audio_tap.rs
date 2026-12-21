#![cfg(target_os = "macos")]

use serde::{Deserialize, Serialize};
use std::ffi::{CStr, CString};
use std::os::raw::c_char;

unsafe extern "C" {
    fn pb_audio_tap_free_str(s: *mut c_char);
    fn pb_audio_tap_status_json() -> *mut c_char;
    fn pb_audio_tap_start_json(app_filter_cstr: *const c_char) -> *mut c_char;
    fn pb_audio_tap_stop_json() -> *mut c_char;
    fn pb_audio_tap_drain(
        out_samples: *mut f32,
        max_samples: usize,
        out_sample_rate_hz: *mut u32,
    ) -> usize;
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AudioTapApp {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub bundle_id: String,
    #[serde(default)]
    pub pid: i32,
    #[serde(default)]
    pub running_output: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AudioTapStatus {
    #[serde(default)]
    pub supported: bool,
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub permission: String,
    #[serde(default)]
    pub silent_suspected: bool,
    #[serde(default)]
    pub sample_rate: f64,
    #[serde(default)]
    pub output_name: String,
    #[serde(default)]
    pub output_transport: String,
    #[serde(default)]
    pub output_latency_ms: u32,
    #[serde(default)]
    pub recommended_delay_ms: u32,
    #[serde(default)]
    pub app_filter: String,
    #[serde(default)]
    pub callback_count: u64,
    #[serde(default)]
    pub nonzero_callbacks: u64,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub apps: Vec<AudioTapApp>,
}

impl Default for AudioTapStatus {
    fn default() -> Self {
        Self {
            supported: false,
            running: false,
            permission: "unknown".to_string(),
            silent_suspected: false,
            sample_rate: 48_000.0,
            output_name: String::new(),
            output_transport: "other".to_string(),
            output_latency_ms: 0,
            recommended_delay_ms: 0,
            app_filter: String::new(),
            callback_count: 0,
            nonzero_callbacks: 0,
            last_error: None,
            apps: Vec::new(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTapResp {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(flatten)]
    status: AudioTapStatus,
}

fn take_cstr(ptr: *mut c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    let s = unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned();
    unsafe { pb_audio_tap_free_str(ptr) };
    Some(s)
}

pub fn status() -> AudioTapStatus {
    let raw = take_cstr(unsafe { pb_audio_tap_status_json() });
    match raw {
        Some(s) => serde_json::from_str::<AudioTapStatus>(&s).unwrap_or_else(|err| AudioTapStatus {
            last_error: Some(format!("Audio tap status parse error: {err}")),
            ..Default::default()
        }),
        None => AudioTapStatus {
            last_error: Some("Audio tap status returned null".to_string()),
            ..Default::default()
        },
    }
}

pub fn start(app_filter: Option<&str>) -> Result<AudioTapStatus, String> {
    let c_filter = CString::new(app_filter.unwrap_or("").trim())
        .map_err(|_| "Invalid app filter string".to_string())?;
    let raw = take_cstr(unsafe { pb_audio_tap_start_json(c_filter.as_ptr()) })
        .ok_or_else(|| "Audio tap start returned no response".to_string())?;
    let parsed: RawTapResp = serde_json::from_str(&raw)
        .map_err(|e| format!("Invalid audio tap start payload: {e}"))?;
    if parsed.ok {
        Ok(parsed.status)
    } else {
        Err(parsed
            .error
            .or(parsed.status.last_error)
            .unwrap_or_else(|| "Failed to start macOS audio tap".to_string()))
    }
}

pub fn stop() -> Result<AudioTapStatus, String> {
    let raw = take_cstr(unsafe { pb_audio_tap_stop_json() })
        .ok_or_else(|| "Audio tap stop returned no response".to_string())?;
    let parsed: RawTapResp = serde_json::from_str(&raw)
        .map_err(|e| format!("Invalid audio tap stop payload: {e}"))?;
    if parsed.ok {
        Ok(parsed.status)
    } else {
        Err(parsed
            .error
            .unwrap_or_else(|| "Failed to stop macOS audio tap".to_string()))
    }
}

pub fn drain_samples(out: &mut [f32]) -> (usize, u32) {
    if out.is_empty() {
        return (0, 48_000);
    }
    let mut rate_hz = 48_000u32;
    let n = unsafe { pb_audio_tap_drain(out.as_mut_ptr(), out.len(), &mut rate_hz) };
    (n, if rate_hz > 0 { rate_hz } else { 48_000 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_query_does_not_prompt_or_panic() {
        let st = status();
        assert!(!st.permission.is_empty());
        assert!(st.sample_rate > 0.0);
    }
}

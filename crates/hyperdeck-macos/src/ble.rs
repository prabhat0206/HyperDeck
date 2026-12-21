#![cfg(target_os = "macos")]

use serde::{Deserialize, Serialize};
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int};

unsafe extern "C" {
    fn pb_ble_free_str(s: *mut c_char);
    fn pb_ble_status_json(init_if_needed: c_int) -> *mut c_char;
    fn pb_ble_scan_json(timeout_sec: f64, include_all: c_int) -> *mut c_char;
    fn pb_ble_connect_json(uuid_cstr: *const c_char, timeout_sec: f64) -> *mut c_char;
    fn pb_ble_disconnect_json(uuid_cstr: *const c_char) -> *mut c_char;
    fn pb_ble_is_connected(uuid_cstr: *const c_char) -> c_int;
    fn pb_ble_write_ffe1_json(
        uuid_cstr: *const c_char,
        data: *const u8,
        len: usize,
        with_response: c_int,
        timeout_sec: f64,
    ) -> *mut c_char;
    fn pb_ble_disconnect_all();
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BleAdapterStatus {
    #[serde(default)]
    pub initialized: bool,
    #[serde(default)]
    pub authorization: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub ready: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BleDiscoveredDevice {
    pub peripheral_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub rssi: i32,
    #[serde(default)]
    pub services: Vec<String>,
    #[serde(default)]
    pub has_ffe0: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BleConnectInfo {
    pub write_without_response: bool,
    pub write_with_response: bool,
    pub name: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawScanResp {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    devices: Vec<BleDiscoveredDevice>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawConnectResp {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    write_without_response: bool,
    #[serde(default)]
    write_with_response: bool,
    #[serde(default)]
    name: String,
}

#[derive(Debug, Deserialize)]
struct RawOkResp {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    error: Option<String>,
}

fn take_cstr(ptr: *mut c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    let s = unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned();
    unsafe { pb_ble_free_str(ptr) };
    Some(s)
}

pub fn adapter_status(init_if_needed: bool) -> BleAdapterStatus {
    let raw = take_cstr(unsafe { pb_ble_status_json(if init_if_needed { 1 } else { 0 }) });
    match raw {
        Some(s) => serde_json::from_str::<BleAdapterStatus>(&s).unwrap_or_else(|err| BleAdapterStatus {
            initialized: false,
            authorization: "error".to_string(),
            state: format!("parse_error: {err}"),
            ready: false,
        }),
        None => BleAdapterStatus {
            initialized: false,
            authorization: "unknown".to_string(),
            state: "unknown".to_string(),
            ready: false,
        },
    }
}

pub fn scan_devices(timeout_sec: f64, include_all: bool) -> Result<Vec<BleDiscoveredDevice>, String> {
    let raw = take_cstr(unsafe { pb_ble_scan_json(timeout_sec, if include_all { 1 } else { 0 }) })
        .ok_or_else(|| "BLE scan returned no response".to_string())?;
    let parsed: RawScanResp =
        serde_json::from_str(&raw).map_err(|e| format!("Invalid BLE scan payload: {e}"))?;
    if parsed.ok {
        Ok(parsed.devices)
    } else {
        Err(parsed
            .error
            .unwrap_or_else(|| "BLE scan failed".to_string()))
    }
}

pub fn connect_device(peripheral_id: &str, timeout_sec: f64) -> Result<BleConnectInfo, String> {
    let c_uuid = CString::new(peripheral_id).map_err(|_| "Invalid peripheral UUID".to_string())?;
    let raw = take_cstr(unsafe { pb_ble_connect_json(c_uuid.as_ptr(), timeout_sec) })
        .ok_or_else(|| "BLE connect returned no response".to_string())?;
    let parsed: RawConnectResp =
        serde_json::from_str(&raw).map_err(|e| format!("Invalid BLE connect payload: {e}"))?;
    if parsed.ok {
        Ok(BleConnectInfo {
            write_without_response: parsed.write_without_response,
            write_with_response: parsed.write_with_response,
            name: parsed.name,
        })
    } else {
        Err(parsed
            .error
            .unwrap_or_else(|| "BLE connect failed".to_string()))
    }
}

pub fn disconnect_device(peripheral_id: &str) -> Result<(), String> {
    let c_uuid = CString::new(peripheral_id).map_err(|_| "Invalid peripheral UUID".to_string())?;
    let raw = take_cstr(unsafe { pb_ble_disconnect_json(c_uuid.as_ptr()) })
        .ok_or_else(|| "BLE disconnect returned no response".to_string())?;
    let parsed: RawOkResp =
        serde_json::from_str(&raw).map_err(|e| format!("Invalid BLE disconnect payload: {e}"))?;
    if parsed.ok {
        Ok(())
    } else {
        Err(parsed
            .error
            .unwrap_or_else(|| "BLE disconnect failed".to_string()))
    }
}

pub fn is_connected(peripheral_id: &str) -> bool {
    let Ok(c_uuid) = CString::new(peripheral_id) else {
        return false;
    };
    unsafe { pb_ble_is_connected(c_uuid.as_ptr()) != 0 }
}

pub fn write_ffe1(
    peripheral_id: &str,
    data: &[u8],
    with_response: bool,
    timeout_sec: f64,
) -> Result<(), String> {
    if data.is_empty() {
        return Err("Empty BLE write payload".to_string());
    }
    let c_uuid = CString::new(peripheral_id).map_err(|_| "Invalid peripheral UUID".to_string())?;
    let raw = take_cstr(unsafe {
        pb_ble_write_ffe1_json(
            c_uuid.as_ptr(),
            data.as_ptr(),
            data.len(),
            if with_response { 1 } else { 0 },
            timeout_sec,
        )
    })
    .ok_or_else(|| "BLE write returned no response".to_string())?;
    let parsed: RawOkResp =
        serde_json::from_str(&raw).map_err(|e| format!("Invalid BLE write payload: {e}"))?;
    if parsed.ok {
        Ok(())
    } else {
        Err(parsed
            .error
            .unwrap_or_else(|| "BLE write failed".to_string()))
    }
}

pub fn disconnect_all() {
    unsafe { pb_ble_disconnect_all() };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_query_without_init_does_not_prompt_or_panic() {
        let raw = take_cstr(unsafe { pb_ble_status_json(0) }).expect("status json");
        let st: BleAdapterStatus =
            serde_json::from_str(&raw).expect("status json must parse with strict bools");
        assert!(!st.authorization.is_empty());
        assert!(!st.state.is_empty());
    }
}

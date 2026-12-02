#![cfg(target_os = "macos")]

use serde::{Deserialize, Serialize};
use std::ffi::CStr;
use std::os::raw::c_char;

unsafe extern "C" {
    fn pb_theme_read_json() -> *mut c_char;
    fn pb_theme_free_str(s: *mut c_char);
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MacThemeInfo {
    pub appearance: String,
    pub accent_name: String,
    pub accent_hex: String,
    pub accent_ink: String,
    pub is_graphite: bool,
    pub reduce_transparency: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMacTheme {
    appearance: String,
    has_accent_index: bool,
    accent_index: i32,
    accent_hex: String,
    reduce_transparency: bool,
}

fn take_cstr(ptr: *mut c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    let s = unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned();
    unsafe { pb_theme_free_str(ptr) };
    Some(s)
}

pub fn accent_name_for_index(idx: Option<i32>) -> &'static str {
    match idx {
        None => "multicolor",
        Some(-1) => "graphite",
        Some(0) => "red",
        Some(1) => "orange",
        Some(2) => "yellow",
        Some(3) => "green",
        Some(4) => "blue",
        Some(5) => "purple",
        Some(6) => "pink",
        Some(_) => "blue",
    }
}

pub fn fallback_accent_hex(name: &str, dark: bool) -> &'static str {
    match (name, dark) {
        ("graphite", true) => "#8e8e93",
        ("graphite", false) => "#6e6e73",
        ("red", true) => "#ff453a",
        ("red", false) => "#ff3b30",
        ("orange", true) => "#ff9f0a",
        ("orange", false) => "#ff9500",
        ("yellow", true) => "#ffd60a",
        ("yellow", false) => "#ffcc00",
        ("green", true) => "#32d74b",
        ("green", false) => "#28cd41",
        ("purple", true) => "#bf5af2",
        ("purple", false) => "#af52de",
        ("pink", true) => "#ff375f",
        ("pink", false) => "#ff2d55",
        (_, true) => "#0a84ff",
        (_, false) => "#007aff",
    }
}

pub fn normalize_hex(hex: &str) -> Option<String> {
    let trimmed = hex.trim();
    if trimmed.len() == 7
        && trimmed.starts_with('#')
        && trimmed[1..].bytes().all(|b| b.is_ascii_hexdigit())
    {
        Some(trimmed.to_ascii_lowercase())
    } else {
        None
    }
}

pub fn contrast_ink_for_hex(hex: &str) -> &'static str {
    let Some(clean) = normalize_hex(hex) else {
        return "#ffffff";
    };
    let Ok(r) = u8::from_str_radix(&clean[1..3], 16) else {
        return "#ffffff";
    };
    let Ok(g) = u8::from_str_radix(&clean[3..5], 16) else {
        return "#ffffff";
    };
    let Ok(b) = u8::from_str_radix(&clean[5..7], 16) else {
        return "#ffffff";
    };
    let lin = |c: u8| -> f64 {
        let s = c as f64 / 255.0;
        if s <= 0.03928 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    let lum = 0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b);
    if lum > 0.34 {
        "#0b0d12"
    } else {
        "#ffffff"
    }
}

pub fn build_theme_info(
    appearance: &str,
    accent_index: Option<i32>,
    sampled_hex: Option<&str>,
    reduce_transparency: bool,
) -> MacThemeInfo {
    let dark = appearance.eq_ignore_ascii_case("dark");
    let norm_appearance = if dark { "dark" } else { "light" }.to_string();
    let accent_name = accent_name_for_index(accent_index).to_string();
    let is_graphite = accent_name == "graphite";
    let accent_hex = sampled_hex
        .and_then(normalize_hex)
        .unwrap_or_else(|| fallback_accent_hex(&accent_name, dark).to_string());
    let accent_ink = contrast_ink_for_hex(&accent_hex).to_string();

    MacThemeInfo {
        appearance: norm_appearance,
        accent_name,
        accent_hex,
        accent_ink,
        is_graphite,
        reduce_transparency,
    }
}

pub fn read_macos_theme() -> MacThemeInfo {
    let raw = take_cstr(unsafe { pb_theme_read_json() })
        .and_then(|s| serde_json::from_str::<RawMacTheme>(&s).ok());
    match raw {
        Some(r) => build_theme_info(
            &r.appearance,
            r.has_accent_index.then_some(r.accent_index),
            Some(&r.accent_hex),
            r.reduce_transparency,
        ),
        None => build_theme_info("light", None, None, false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_accent_indices_and_contrast_ink() {
        let g = build_theme_info("dark", Some(-1), Some("#8e8e93"), false);
        assert_eq!(g.appearance, "dark");
        assert_eq!(g.accent_name, "graphite");
        assert!(g.is_graphite);
        assert_eq!(g.accent_hex, "#8e8e93");
        assert_eq!(g.accent_ink, "#ffffff");

        let y = build_theme_info("light", Some(2), None, true);
        assert_eq!(y.accent_name, "yellow");
        assert!(!y.is_graphite);
        assert_eq!(y.accent_hex, "#ffcc00");
        assert_eq!(y.accent_ink, "#0b0d12");
        assert!(y.reduce_transparency);

        let b = build_theme_info("dark", None, Some("invalid"), false);
        assert_eq!(b.accent_name, "multicolor");
        assert_eq!(b.accent_hex, "#0a84ff");
    }

    #[test]
    fn reads_live_macos_theme() {
        let info = read_macos_theme();
        assert!(info.appearance == "dark" || info.appearance == "light");
        assert!(normalize_hex(&info.accent_hex).is_some());
        assert!(info.accent_ink == "#ffffff" || info.accent_ink == "#0b0d12");
    }
}

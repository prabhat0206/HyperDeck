#![cfg(target_os = "macos")]

use crate::sys_ffi::{
    cfstring_new, nfc_utf16, AXIsProcessTrusted, CFRelease, CGDisplayBounds, CGEventCreate,
    CGEventCreateKeyboardEvent, CGEventCreateMouseEvent, CGEventCreateScrollWheelEvent2,
    CGEventGetLocation, CGEventKeyboardSetUnicodeString, CGEventPost, CGEventSetFlags,
    CGEventSetIntegerValueField, CGGetActiveDisplayList, CGPoint, CG_EVENT_FLAG_MASK_ALTERNATE,
    CG_EVENT_FLAG_MASK_COMMAND, CG_EVENT_FLAG_MASK_CONTROL, CG_EVENT_FLAG_MASK_SHIFT,
    CG_EVENT_LEFT_DOWN, CG_EVENT_LEFT_DRAGGED, CG_EVENT_LEFT_UP, CG_EVENT_MOUSE_MOVED,
    CG_EVENT_RIGHT_DOWN, CG_EVENT_RIGHT_UP, CG_FIELD_MOUSE_CLICK_STATE, CG_FIELD_MOUSE_DELTA_X,
    CG_FIELD_MOUSE_DELTA_Y, CG_HID_EVENT_TAP, CG_MOUSE_BUTTON_LEFT, CG_MOUSE_BUTTON_RIGHT,
    CG_SCROLL_EVENT_UNIT_PIXEL, CoreDockSendNotification,
};
use hyperdeck_core::config::AgentConfig;
use regex::Regex;
use serde::Deserialize;
use std::collections::HashMap;
use std::ffi::c_void;
use std::path::Path;
use std::process::Command;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

    pub const ACCESSIBILITY_HINT: &str = "macOS refused: allow HyperDeck in System Settings › Privacy & Security › Accessibility. If it is already listed, remove it there with − and add it again";

const MODIFIERS: [&str; 4] = ["ctrl", "shift", "alt", "win"];

fn is_modifier(k: &str) -> bool {
    MODIFIERS.contains(&k)
}

fn normalize_numpad(k: &str) -> Option<String> {
    const PREFIXES: [&str; 6] = ["numpad_", "numpad", "num_", "num", "kp_", "kp"];
    let prefix = PREFIXES.iter().find(|&&p| k.starts_with(p))?;
    let rest = &k[prefix.len()..];
    let mapped = match rest {
        d if d.len() == 1 && d.as_bytes()[0].is_ascii_digit() => d,
        "enter" | "return" => "enter",
        "add" | "plus" => "add",
        "subtract" | "sub" | "minus" => "subtract",
        "multiply" | "mul" | "times" | "*" => "multiply",
        "divide" | "div" | "slash" | "/" => "divide",
        "decimal" | "dec" | "period" | "dot" | "." | "comma" | "separator" => "decimal",
        _ => return None,
    };
    Some(format!("numpad{}", mapped))
}

fn normalize_key(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    if let Some(np) = normalize_numpad(&lower) {
        return np;
    }
    match lower.as_str() {
        "control" | "ctl" => "ctrl",
        "cmd" | "command" | "super" | "meta" | "windows" | "⌘" => "win",
        "option" | "opt" | "⌥" => "alt",
        "return" => "enter",
        "escape" => "esc",
        "del" => "delete",
        "bksp" => "backspace",
        "pgup" => "pageup",
        "pgdn" | "pagedn" => "pagedown",
        "prtsc" | "print" => "printscreen",
        "play" | "pause" | "play/pause" => "playpause",
        "next" => "nexttrack",
        "prev" | "previous" => "prevtrack",
        "volup" => "volumeup",
        "[" | "openbracket" => "bracketleft",
        "]" | "closebracket" => "bracketright",
        "voldown" => "volumedown",
        other => other,
    }
    .to_string()
}

fn mac_keycode(k: &str) -> Option<i32> {
    let code = match k {
        "a" => 0,
        "s" => 1,
        "d" => 2,
        "f" => 3,
        "h" => 4,
        "g" => 5,
        "z" => 6,
        "x" => 7,
        "c" => 8,
        "v" => 9,
        "b" => 11,
        "q" => 12,
        "w" => 13,
        "e" => 14,
        "r" => 15,
        "y" => 16,
        "t" => 17,
        "1" => 18,
        "2" => 19,
        "3" => 20,
        "4" => 21,
        "6" => 22,
        "5" => 23,
        "equals" => 24,
        "9" => 25,
        "7" => 26,
        "minus" => 27,
        "8" => 28,
        "0" => 29,
        "bracketright" => 30,
        "o" => 31,
        "u" => 32,
        "bracketleft" => 33,
        "i" => 34,
        "p" => 35,
        "enter" => 36,
        "l" => 37,
        "j" => 38,
        "k" => 40,
        "semicolon" => 41,
        "comma" => 43,
        "slash" => 44,
        "n" => 45,
        "m" => 46,
        "period" => 47,
        "tab" => 48,
        "space" => 49,
        "backspace" => 51,
        "esc" => 53,
        "numpaddecimal" => 65,
        "numpadmultiply" => 67,
        "numpadadd" => 69,
        "numpaddivide" => 75,
        "numpadenter" => 76,
        "numpadsubtract" => 78,
        "numpad0" => 82,
        "numpad1" => 83,
        "numpad2" => 84,
        "numpad3" => 85,
        "numpad4" => 86,
        "numpad5" => 87,
        "numpad6" => 88,
        "numpad7" => 89,
        "numpad8" => 91,
        "numpad9" => 92,
        "insert" => 114,
        "home" => 115,
        "pageup" => 116,
        "delete" => 117,
        "end" => 119,
        "pagedown" => 121,
        "left" => 123,
        "right" => 124,
        "down" => 125,
        "up" => 126,
        "printscreen" => 105,
        "f1" => 122,
        "f2" => 120,
        "f3" => 99,
        "f4" => 118,
        "f5" => 96,
        "f6" => 97,
        "f7" => 98,
        "f8" => 100,
        "f9" => 101,
        "f10" => 109,
        "f11" => 103,
        "f12" => 111,
        "f13" => 105,
        "f14" => 107,
        "f15" => 113,
        "f16" => 106,
        "f17" => 64,
        "f18" => 79,
        "f19" => 80,
        "f20" => 90,
        "playpause" | "nexttrack" | "prevtrack" | "mute" | "volumeup" | "volumedown" => -1,
        other if other.starts_with('f') && other.len() <= 3 => {
            if let Ok(n) = other[1..].parse::<u32>() {
                if (21..=24).contains(&n) {
                    return Some(-2); // known key, unsupported on macOS
                }
            }
            return None;
        }
        _ => return None,
    };
    Some(code)
}

pub fn parse_key_spec(spec: &str) -> Result<Vec<Vec<String>>, String> {
    let mut combos = Vec::new();
    for part in spec.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let keys: Vec<String> = part
            .split('+')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(normalize_key)
            .collect();
        if keys.is_empty() {
            continue;
        }
        let non_mods: Vec<&String> = keys.iter().filter(|k| !is_modifier(k)).collect();
        if non_mods.len() > 1 {
            return Err(format!(
                "\"{}\" has more than one key besides Ctrl / Shift / Alt / Win",
                part
            ));
        }
        for k in non_mods {
            if mac_keycode(k).is_none() {
                return Err(format!("unknown key \"{}\"", k));
            }
        }
        combos.push(keys);
    }
    if combos.is_empty() {
        return Err("no keys given".to_string());
    }
    Ok(combos)
}

pub struct KeySender;

impl KeySender {
    pub fn send_keys(spec: &str) -> Result<(), String> {
        let combos = parse_key_spec(spec)?;
        let len = combos.len();
        for combo in combos {
            Self::send_combo(&combo)?;
            if len > 1 {
                std::thread::sleep(Duration::from_millis(60));
            }
        }
        Ok(())
    }

    pub fn send_combo(combo: &[String]) -> Result<(), String> {
        let mut flags = 0u64;
        let mut main_key: Option<&str> = None;
        for k in combo {
            match k.as_str() {
                "win" => flags |= CG_EVENT_FLAG_MASK_COMMAND,
                "ctrl" => flags |= CG_EVENT_FLAG_MASK_CONTROL,
                "alt" => flags |= CG_EVENT_FLAG_MASK_ALTERNATE,
                "shift" => flags |= CG_EVENT_FLAG_MASK_SHIFT,
                other => main_key = Some(other),
            }
        }
        let Some(key) = main_key else {
            return Err("only modifier keys given".to_string());
        };
        let Some(code) = mac_keycode(key) else {
            return Err(format!("unknown key \"{}\"", key));
        };
        if code == -1 {
            if key == "playpause" {
                let _ = Command::new("osascript")
                    .args(["-e", "tell application \"Music\" to playpause"])
                    .output();
                return Ok(());
            }
            return Err(format!("{} cannot be sent on macOS", key));
        }
        if code < 0 {
            return Err(format!("{} cannot be sent on macOS", key));
        }
        Self::send_mac_keycode(code as u16, flags)
    }

    pub fn send_mac_keycode(code: u16, flags: u64) -> Result<(), String> {
        if unsafe { AXIsProcessTrusted() } == 0 {
            return Err(ACCESSIBILITY_HINT.to_string());
        }
        unsafe {
            let down = CGEventCreateKeyboardEvent(std::ptr::null(), code, true);
            if down.is_null() {
                return Err("macOS could not create the keyboard event".to_string());
            }
            CGEventSetFlags(down, flags);
            CGEventPost(CG_HID_EVENT_TAP, down);
            CFRelease(down.cast::<c_void>());

            let up = CGEventCreateKeyboardEvent(std::ptr::null(), code, false);
            if !up.is_null() {
                CGEventSetFlags(up, flags);
                CGEventPost(CG_HID_EVENT_TAP, up);
                CFRelease(up.cast::<c_void>());
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// MacKeyboard (Unicode typing via CGEventKeyboardSetUnicodeString)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyPiece {
    Text(Vec<u16>),
    Key(u16),
}

pub const RETURN_KEY: u16 = 36;
pub const TAB_KEY: u16 = 48;
pub const MAX_UNITS_PER_EVENT: usize = 20;

pub fn keyboard_pieces(text: &str) -> Vec<KeyPiece> {
    let units = nfc_utf16(text);
    let mut pieces = Vec::new();
    let mut run: Vec<u16> = Vec::new();

    let flush = |run: &mut Vec<u16>, pieces: &mut Vec<KeyPiece>| {
        if !run.is_empty() {
            pieces.push(KeyPiece::Text(std::mem::take(run)));
        }
    };

    let mut i = 0;
    while i < units.len() {
        let u = units[i];
        if u == b'\r' as u16 {
            flush(&mut run, &mut pieces);
            pieces.push(KeyPiece::Key(RETURN_KEY));
            if i + 1 < units.len() && units[i + 1] == b'\n' as u16 {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if u == b'\n' as u16 {
            flush(&mut run, &mut pieces);
            pieces.push(KeyPiece::Key(RETURN_KEY));
            i += 1;
            continue;
        }
        if u == b'\t' as u16 {
            flush(&mut run, &mut pieces);
            pieces.push(KeyPiece::Key(TAB_KEY));
            i += 1;
            continue;
        }

        // Keep surrogate pairs (high 0xD800..=0xDBFF + low 0xDC00..=0xDFFF) together
        let step = if (0xD800..=0xDBFF).contains(&u)
            && i + 1 < units.len()
            && (0xDC00..=0xDFFF).contains(&units[i + 1])
        {
            2
        } else {
            1
        };
        if run.len() + step > MAX_UNITS_PER_EVENT {
            flush(&mut run, &mut pieces);
        }
        run.extend_from_slice(&units[i..i + step]);
        i += step;
    }
    flush(&mut run, &mut pieces);
    pieces
}

pub struct MacKeyboard;

impl MacKeyboard {
    pub fn type_text(text: &str) -> Result<(), String> {
        if unsafe { AXIsProcessTrusted() } == 0 {
            return Err(ACCESSIBILITY_HINT.to_string());
        }
        for piece in keyboard_pieces(text) {
            match piece {
                KeyPiece::Key(code) => {
                    post_unicode_key(code, true, None)?;
                    post_unicode_key(code, false, None)?;
                }
                KeyPiece::Text(chars) => {
                    post_unicode_key(0, true, Some(&chars))?;
                    post_unicode_key(0, false, Some(&chars))?;
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        Ok(())
    }
}

fn post_unicode_key(key: u16, down: bool, chars: Option<&[u16]>) -> Result<(), String> {
    unsafe {
        let ev = CGEventCreateKeyboardEvent(std::ptr::null(), key, down);
        if ev.is_null() {
            return Err("macOS could not create the keyboard event".to_string());
        }
        CGEventSetFlags(ev, 0);
        if let Some(c) = chars {
            CGEventKeyboardSetUnicodeString(ev, c.len(), c.as_ptr());
        }
        CGEventPost(CG_HID_EVENT_TAP, ev);
        CFRelease(ev.cast::<c_void>());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// MacMouse (Quartz HID events + multi-display clamping + click count)
// ---------------------------------------------------------------------------

const UNITS_PER_PIXEL: i32 = 3;
const DOUBLE_CLICK_MS: i64 = 500;
const DOUBLE_CLICK_PIXELS: f64 = 5.0;

#[derive(Default)]
struct MouseState {
    left_down: bool,
    clicks: i64,
    last_click_at: i64,
    last_click_x: f64,
    last_click_y: f64,
    scroll_v: i32,
    scroll_h: i32,
}

static MOUSE_STATE: LazyLock<Mutex<MouseState>> = LazyLock::new(|| Mutex::new(MouseState::default()));

pub fn clamp_to_displays(x: f64, y: f64, displays: &[(f64, f64, f64, f64)]) -> (f64, f64) {
    if displays.is_empty() {
        return (x, y);
    }
    let mut best = (x, y);
    let mut best_dist = f64::MAX;
    for &(dx, dy, dw, dh) in displays {
        let cx = x.clamp(dx, dx + (dw - 1.0).max(0.0));
        let cy = y.clamp(dy, dy + (dh - 1.0).max(0.0));
        let dist = (cx - x) * (cx - x) + (cy - y) * (cy - y);
        if dist < best_dist {
            best_dist = dist;
            best = (cx, cy);
        }
        if dist == 0.0 {
            break;
        }
    }
    best
}

pub fn take_scroll_pixels(remainder: &mut i32, delta: i32) -> i32 {
    *remainder += delta;
    let px = *remainder / UNITS_PER_PIXEL;
    *remainder -= px * UNITS_PER_PIXEL;
    px
}

pub fn next_click_count(prev: i64, since_ms: i64, dist: f64) -> i64 {
    if (1..3).contains(&prev) && since_ms <= DOUBLE_CLICK_MS && dist <= DOUBLE_CLICK_PIXELS {
        prev + 1
    } else {
        1
    }
}

pub struct MacMouse;

impl MacMouse {
    fn require() -> Result<(), String> {
        if unsafe { AXIsProcessTrusted() } == 0 {
            Err(ACCESSIBILITY_HINT.to_string())
        } else {
            Ok(())
        }
    }

    fn location() -> (f64, f64) {
        unsafe {
            let ev = CGEventCreate(std::ptr::null());
            if ev.is_null() {
                return (0.0, 0.0);
            }
            let p = CGEventGetLocation(ev);
            CFRelease(ev.cast::<c_void>());
            (p.x, p.y)
        }
    }

    fn displays() -> Vec<(f64, f64, f64, f64)> {
        let mut ids = [0u32; 16];
        let mut count = 0u32;
        if unsafe { CGGetActiveDisplayList(16, ids.as_mut_ptr(), &mut count) } != 0 {
            return Vec::new();
        }
        let n = (count as usize).min(16);
        let mut out = Vec::with_capacity(n);
        for &id in &ids[..n] {
            let r = unsafe { CGDisplayBounds(id) };
            out.push((r.origin.x, r.origin.y, r.size.width, r.size.height));
        }
        out
    }

    pub fn move_rel(dx: i32, dy: i32) -> Result<(), String> {
        let st = MOUSE_STATE.lock().unwrap();
        Self::require()?;
        let (x, y) = Self::location();
        let (nx, ny) = clamp_to_displays(x + dx as f64, y + dy as f64, &Self::displays());
        let ev_type = if st.left_down {
            CG_EVENT_LEFT_DRAGGED
        } else {
            CG_EVENT_MOUSE_MOVED
        };
        unsafe {
            let ev = CGEventCreateMouseEvent(
                std::ptr::null(),
                ev_type,
                CGPoint { x: nx, y: ny },
                CG_MOUSE_BUTTON_LEFT,
            );
            if ev.is_null() {
                return Err("macOS could not create the mouse event".to_string());
            }
            CGEventSetIntegerValueField(ev, CG_FIELD_MOUSE_DELTA_X, (nx - x).round() as i64);
            CGEventSetIntegerValueField(ev, CG_FIELD_MOUSE_DELTA_Y, (ny - y).round() as i64);
            CGEventPost(CG_HID_EVENT_TAP, ev);
            CFRelease(ev.cast::<c_void>());
        }
        Ok(())
    }

    fn press_left(st: &mut MouseState, down: bool) -> Result<(), String> {
        let (x, y) = Self::location();
        if down {
            let now = hyperdeck_core::paths::now_unix_ms();
            let dist = ((x - st.last_click_x).powi(2) + (y - st.last_click_y).powi(2)).sqrt();
            st.clicks = next_click_count(st.clicks, now - st.last_click_at, dist);
            st.last_click_at = now;
            st.last_click_x = x;
            st.last_click_y = y;
        }
        st.left_down = down;
        let clicks = st.clicks;
        let ev_type = if down {
            CG_EVENT_LEFT_DOWN
        } else {
            CG_EVENT_LEFT_UP
        };
        unsafe {
            let ev = CGEventCreateMouseEvent(
                std::ptr::null(),
                ev_type,
                CGPoint { x, y },
                CG_MOUSE_BUTTON_LEFT,
            );
            if ev.is_null() {
                return Err("macOS could not create the mouse event".to_string());
            }
            CGEventSetIntegerValueField(ev, CG_FIELD_MOUSE_CLICK_STATE, clicks);
            CGEventPost(CG_HID_EVENT_TAP, ev);
            CFRelease(ev.cast::<c_void>());
        }
        Ok(())
    }

    pub fn click() -> Result<(), String> {
        let mut st = MOUSE_STATE.lock().unwrap();
        Self::require()?;
        Self::press_left(&mut st, true)?;
        Self::press_left(&mut st, false)
    }

    pub fn down() -> Result<(), String> {
        let mut st = MOUSE_STATE.lock().unwrap();
        Self::require()?;
        if !st.left_down {
            Self::press_left(&mut st, true)?;
        }
        Ok(())
    }

    pub fn up() -> Result<(), String> {
        let mut st = MOUSE_STATE.lock().unwrap();
        Self::require()?;
        if st.left_down {
            Self::press_left(&mut st, false)?;
        }
        Ok(())
    }

    pub fn right_click() -> Result<(), String> {
        let _st = MOUSE_STATE.lock().unwrap();
        Self::require()?;
        let (x, y) = Self::location();
        for ev_type in [CG_EVENT_RIGHT_DOWN, CG_EVENT_RIGHT_UP] {
            unsafe {
                let ev = CGEventCreateMouseEvent(
                    std::ptr::null(),
                    ev_type,
                    CGPoint { x, y },
                    CG_MOUSE_BUTTON_RIGHT,
                );
                if ev.is_null() {
                    return Err("macOS could not create the mouse event".to_string());
                }
                CGEventSetIntegerValueField(ev, CG_FIELD_MOUSE_CLICK_STATE, 1);
                CGEventPost(CG_HID_EVENT_TAP, ev);
                CFRelease(ev.cast::<c_void>());
            }
        }
        Ok(())
    }

    pub fn scroll(delta: i32) -> Result<(), String> {
        let mut st = MOUSE_STATE.lock().unwrap();
        Self::require()?;
        let n = take_scroll_pixels(&mut st.scroll_v, delta);
        if n != 0 {
            post_wheel(n, 0)?;
        }
        Ok(())
    }

    pub fn horizontal_scroll(delta: i32) -> Result<(), String> {
        let mut st = MOUSE_STATE.lock().unwrap();
        Self::require()?;
        let n = take_scroll_pixels(&mut st.scroll_h, delta);
        if n != 0 {
            post_wheel(0, -n)?;
        }
        Ok(())
    }
}

fn post_wheel(vertical: i32, horizontal: i32) -> Result<(), String> {
    unsafe {
        let ev = CGEventCreateScrollWheelEvent2(
            std::ptr::null(),
            CG_SCROLL_EVENT_UNIT_PIXEL,
            2,
            vertical,
            horizontal,
            0,
        );
        if ev.is_null() {
            return Err("macOS could not create the mouse event".to_string());
        }
        CGEventPost(CG_HID_EVENT_TAP, ev);
        CFRelease(ev.cast::<c_void>());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// MacGestures (3/4-finger swipes + spread/pinch reading macOS Trackpad/Dock prefs)
// ---------------------------------------------------------------------------

static GESTURE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:swipe(?P<n>[34])(?P<dir>up|down|left|right)|(?P<pinch>spread|pinch))$")
        .unwrap()
});
static ENTRY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?m)^\s*"?(?P<key>\w+)"?\s*=\s*(?P<value>\d+);"#).unwrap());
static HOTKEY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?P<id>\d+)\s*=\s*\{\s*enabled\s*=\s*(?P<on>\d)\s*;(?:\s*value\s*=\s*\{\s*parameters\s*=\s*\(\s*-?\d+\s*,\s*(?P<key>\d+)\s*,\s*(?P<mods>\d+)\s*\))?").unwrap()
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GestureAction {
    None,
    MissionControl,
    AppExpose,
    ShowDesktop,
    Apps,
    SpaceLeft,
    SpaceRight,
    Back,
    Forward,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SymbolicHotkey {
    pub on: bool,
    pub key_code: Option<i32>,
    pub modifiers: i64,
}

#[derive(Default)]
pub struct GesturePrefs {
    domains: HashMap<String, HashMap<String, i32>>,
    pub trackpad: HashMap<String, i32>,
    pub dock: HashMap<String, i32>,
    pub hotkeys: HashMap<i32, SymbolicHotkey>,
    read_at: Option<Instant>,
    last_run_at: Option<Instant>,
}

static GESTURE_CACHE: LazyLock<Mutex<GesturePrefs>> =
    LazyLock::new(|| Mutex::new(GesturePrefs::default()));

impl GesturePrefs {
    fn refresh(&mut self) {
        for domain in [
            "com.apple.AppleMultitouchTrackpad",
            "com.apple.driver.AppleBluetoothMultitouch.trackpad",
        ] {
            if let Some(txt) = run_defaults(&["read", domain]) {
                self.domains.insert(domain.to_string(), parse_pref_values(&txt));
            }
        }
        let mut merged = HashMap::new();
        for domain in [
            "com.apple.AppleMultitouchTrackpad",
            "com.apple.driver.AppleBluetoothMultitouch.trackpad",
        ] {
            if let Some(vals) = self.domains.get(domain) {
                for (k, v) in vals {
                    merged.entry(k.clone()).or_insert(*v);
                }
            }
        }
        self.trackpad = merged;
        if let Some(dock) = run_defaults(&["read", "com.apple.dock"]) {
            self.dock = parse_pref_values(&dock)
                .into_iter()
                .filter(|(k, _)| k.ends_with("GestureEnabled"))
                .collect();
        }
        if let Some(hk) = run_defaults(&["read", "com.apple.symbolichotkeys", "AppleSymbolicHotKeys"]) {
            self.hotkeys = parse_symbolic_hotkeys(&hk);
        }
    }
}

fn run_defaults(args: &[&str]) -> Option<String> {
    let out = Command::new("/usr/bin/defaults").args(args).output().ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        None
    }
}

pub fn parse_pref_values(text: &str) -> HashMap<String, i32> {
    let mut map = HashMap::new();
    for cap in ENTRY_RE.captures_iter(text) {
        if let Ok(v) = cap["value"].parse::<i32>() {
            map.insert(cap["key"].to_string(), v);
        }
    }
    map
}

pub fn parse_symbolic_hotkeys(text: &str) -> HashMap<i32, SymbolicHotkey> {
    let mut map = HashMap::new();
    for cap in HOTKEY_RE.captures_iter(text) {
        let Ok(id) = cap["id"].parse::<i32>() else {
            continue;
        };
        let on = &cap["on"] != "0";
        let key_code = cap.name("key").and_then(|m| m.as_str().parse::<i32>().ok());
        let modifiers = cap
            .name("mods")
            .and_then(|m| m.as_str().parse::<i64>().ok())
            .unwrap_or(0);
        map.insert(
            id,
            SymbolicHotkey {
                on,
                key_code,
                modifiers,
            },
        );
    }
    map
}

pub fn space_shortcut(hotkeys: &HashMap<i32, SymbolicHotkey>, id: i32) -> SymbolicHotkey {
    let factory = SymbolicHotkey {
        on: true,
        key_code: Some(if id == 79 { 123 } else { 124 }),
        modifiers: 0x40000,
    };
    match hotkeys.get(&id) {
        Some(saved) if saved.key_code.is_none() => SymbolicHotkey {
            on: saved.on,
            ..factory
        },
        Some(saved) => *saved,
        None => factory,
    }
}

pub fn modifier_flags_from_ns(ns_flags: i64) -> u64 {
    let mut out = 0u64;
    if (ns_flags & 0x4_0000) != 0 {
        out |= CG_EVENT_FLAG_MASK_CONTROL;
    }
    if (ns_flags & 0x2_0000) != 0 {
        out |= CG_EVENT_FLAG_MASK_SHIFT;
    }
    if (ns_flags & 0x8_0000) != 0 {
        out |= CG_EVENT_FLAG_MASK_ALTERNATE;
    }
    if (ns_flags & 0x10_0000) != 0 {
        out |= CG_EVENT_FLAG_MASK_COMMAND;
    }
    out
}

pub fn resolve_gesture<FT, FD>(kind: &str, trackpad: FT, dock: FD) -> GestureAction
where
    FT: Fn(&str) -> Option<i32>,
    FD: Fn(&str) -> Option<bool>,
{
    let Some(cap) = GESTURE_RE.captures(kind) else {
        return GestureAction::None;
    };
    let on = |key: &str, default_on: bool| trackpad(key).unwrap_or(if default_on { 2 } else { 0 }) == 2;
    let switch = |key: &str| dock(key).unwrap_or(true);

    if let Some(pinch) = cap.name("pinch") {
        let enabled = on("TrackpadFourFingerPinchGesture", true)
            || on("TrackpadFiveFingerPinchGesture", true);
        if !enabled {
            return GestureAction::None;
        }
        return if pinch.as_str() == "spread" {
            if switch("showDesktopGestureEnabled") {
                GestureAction::ShowDesktop
            } else {
                GestureAction::None
            }
        } else if switch("showLaunchpadGestureEnabled") {
            GestureAction::Apps
        } else {
            GestureAction::None
        };
    }

    let three = &cap["n"] == "3";
    match &cap["dir"] {
        "up" => {
            let k = if three {
                "TrackpadThreeFingerVertSwipeGesture"
            } else {
                "TrackpadFourFingerVertSwipeGesture"
            };
            if on(k, !three) && switch("showMissionControlGestureEnabled") {
                GestureAction::MissionControl
            } else {
                GestureAction::None
            }
        }
        "down" => {
            let k = if three {
                "TrackpadThreeFingerVertSwipeGesture"
            } else {
                "TrackpadFourFingerVertSwipeGesture"
            };
            if on(k, !three) && switch("showAppExposeGestureEnabled") {
                GestureAction::AppExpose
            } else {
                GestureAction::None
            }
        }
        dir => {
            let left = dir == "left";
            let k = if three {
                "TrackpadThreeFingerHorizSwipeGesture"
            } else {
                "TrackpadFourFingerHorizSwipeGesture"
            };
            let h = trackpad(k).unwrap_or(if three { 0 } else { 2 });
            match h {
                2 => {
                    if left {
                        GestureAction::SpaceRight
                    } else {
                        GestureAction::SpaceLeft
                    }
                }
                1 if three => {
                    if left {
                        GestureAction::Forward
                    } else {
                        GestureAction::Back
                    }
                }
                _ => GestureAction::None,
            }
        }
    }
}

pub fn run_gesture(kind: &str) -> Result<bool, String> {
    let (action, hotkeys) = {
        let mut cache = GESTURE_CACHE.lock().unwrap();
        let now = Instant::now();
        if cache
            .last_run_at
            .is_some_and(|t| now.duration_since(t) < Duration::from_millis(350))
        {
            return Ok(false);
        }
        cache.last_run_at = Some(now);
        if cache
            .read_at
            .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(2))
        {
            cache.read_at = Some(now);
            cache.refresh();
        }
        let action = resolve_gesture(
            kind,
            |k| cache.trackpad.get(k).copied(),
            |k| cache.dock.get(k).map(|&v| v != 0),
        );
        (action, cache.hotkeys.clone())
    };

    match action {
        GestureAction::SpaceLeft | GestureAction::SpaceRight => {
            let id = if action == GestureAction::SpaceLeft {
                79
            } else {
                81
            };
            let hk = space_shortcut(&hotkeys, id);
            if !hk.on {
                return Ok(false);
            }
            KeySender::send_mac_keycode(
                hk.key_code.unwrap_or(0) as u16,
                modifier_flags_from_ns(hk.modifiers),
            )?;
            Ok(true)
        }
        GestureAction::MissionControl => Ok(Command::new("/usr/bin/open")
            .args(["-a", "Mission Control"])
            .status()
            .is_ok_and(|s| s.success())),
        GestureAction::Apps => {
            let app = if Path::new("/System/Applications/Apps.app/Contents/Info.plist").exists() {
                "Apps"
            } else {
                "Launchpad"
            };
            Ok(Command::new("/usr/bin/open")
                .args(["-a", app])
                .status()
                .is_ok_and(|s| s.success()))
        }
        GestureAction::AppExpose => {
            dock_notification("com.apple.expose.front.awake");
            Ok(true)
        }
        GestureAction::ShowDesktop => {
            dock_notification("com.apple.showdesktop.awake");
            Ok(true)
        }
        GestureAction::Back => {
            KeySender::send_keys("win+[")?;
            Ok(true)
        }
        GestureAction::Forward => {
            KeySender::send_keys("win+]")?;
            Ok(true)
        }
        GestureAction::None => Ok(false),
    }
}

fn dock_notification(name: &str) {
    unsafe {
        let s = cfstring_new(name);
        if !s.is_null() {
            CoreDockSendNotification(s, 0);
            CFRelease(s);
        }
    }
}

// ---------------------------------------------------------------------------
// TrackpadHandler
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackpadPayload {
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub action: Option<String>,
    pub dx: Option<f64>,
    pub dy: Option<f64>,
    pub delta: Option<f64>,
}

const MAX_MOVEMENT_DELTA: f64 = 500.0;
const MAX_SCROLL_DELTA: f64 = 1000.0;

pub struct TrackpadHandler;

impl TrackpadHandler {
    pub fn is_allowed(cfg: &AgentConfig) -> bool {
        cfg.widgets(true)
            .into_iter()
            .any(|w| w.widget_type == "trackpad" && w.opt_bool("control") == Some(true))
    }

    pub fn is_gesture(action: &str) -> bool {
        GESTURE_RE.is_match(action)
    }

    pub fn execute(msg: &TrackpadPayload, left_held: &mut bool) -> Result<(), String> {
        let action = msg
            .kind
            .as_deref()
            .or(msg.action.as_deref())
            .unwrap_or("")
            .to_ascii_lowercase();
        match action.as_str() {
            "move" => {
                let dx = clamp_i32(msg.dx, MAX_MOVEMENT_DELTA);
                let dy = clamp_i32(msg.dy, MAX_MOVEMENT_DELTA);
                if dx != 0 || dy != 0 {
                    MacMouse::move_rel(dx, dy)?;
                }
            }
            "click" => {
                *left_held = false;
                MacMouse::click()?;
            }
            "mousedown" | "down" => {
                *left_held = true;
                MacMouse::down()?;
            }
            "mouseup" | "up" => {
                *left_held = false;
                MacMouse::up()?;
            }
            "rightclick" => {
                MacMouse::right_click()?;
            }
            "scroll" => {
                let delta = clamp_i32(msg.delta.or(msg.dy), MAX_SCROLL_DELTA);
                let hdelta = clamp_i32(msg.dx, MAX_SCROLL_DELTA);
                if hdelta != 0 {
                    MacMouse::horizontal_scroll(hdelta)?;
                }
                if delta != 0 {
                    MacMouse::scroll(delta)?;
                }
            }
            "hscroll" => {
                let hdelta = clamp_i32(msg.delta.or(msg.dx), MAX_SCROLL_DELTA);
                if hdelta != 0 {
                    MacMouse::horizontal_scroll(hdelta)?;
                }
            }
            other if GESTURE_RE.is_match(other) => {
                let owned = other.to_string();
                std::thread::spawn(move || {
                    if let Err(e) = run_gesture(&owned) {
                        tracing::warn!("Trackpad gesture failed: {}", e);
                    }
                });
            }
            _ => {}
        }
        Ok(())
    }
}

fn clamp_i32(v: Option<f64>, limit: f64) -> i32 {
    match v {
        Some(n) if n.is_finite() => n.round().clamp(-limit, limit) as i32,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_sender_parses_combos_aliases_and_numpad() {
        let c = parse_key_spec("Cmd+Shift+M, kp_3, Ctrl+Alt+[").unwrap();
        assert_eq!(c.len(), 3);
        assert_eq!(c[0], vec!["win", "shift", "m"]);
        assert_eq!(c[1], vec!["numpad3"]);
        assert_eq!(c[2], vec!["ctrl", "alt", "bracketleft"]);
        assert!(parse_key_spec("ctrl+a+b").is_err());
        assert!(parse_key_spec("nonexistent_key").is_err());
    }

    #[test]
    fn keyboard_pieces_splits_newlines_tabs_and_preserves_surrogates() {
        let p = keyboard_pieces("hi\nthere\t😀!");
        assert_eq!(p[0], KeyPiece::Text("hi".encode_utf16().collect()));
        assert_eq!(p[1], KeyPiece::Key(RETURN_KEY));
        assert_eq!(p[2], KeyPiece::Text("there".encode_utf16().collect()));
        assert_eq!(p[3], KeyPiece::Key(TAB_KEY));
        assert_eq!(p[4], KeyPiece::Text("😀!".encode_utf16().collect()));

        // Chunking at 20 UTF-16 units never splits a surrogate pair
        let emojis = "😀".repeat(12); // 24 UTF-16 units
        let chunked = keyboard_pieces(&emojis);
        assert_eq!(chunked.len(), 2);
        match (&chunked[0], &chunked[1]) {
            (KeyPiece::Text(a), KeyPiece::Text(b)) => {
                assert_eq!(a.len(), 20);
                assert_eq!(b.len(), 4);
            }
            _ => panic!("expected text chunks"),
        }
    }

    #[test]
    fn gestures_and_mouse_helpers_match_macos_prefs() {
        assert_eq!(
            resolve_gesture("swipe4up", |_| None, |_| None),
            GestureAction::MissionControl
        );
        assert_eq!(
            resolve_gesture("swipe3up", |_| None, |_| None),
            GestureAction::None
        );
        assert_eq!(
            resolve_gesture(
                "swipe3left",
                |k| (k == "TrackpadThreeFingerHorizSwipeGesture").then_some(1),
                |_| None
            ),
            GestureAction::Forward
        );
        assert_eq!(
            resolve_gesture(
                "pinch",
                |_| None,
                |k| (k == "showLaunchpadGestureEnabled").then_some(false)
            ),
            GestureAction::None
        );

        let hk = parse_symbolic_hotkeys(
            r#"79 = { enabled = 1; value = { parameters = (65535, 123, 8650752); type = standard; }; };"#,
        );
        assert_eq!(space_shortcut(&hk, 79).key_code, Some(123));

        let mut rem = 0;
        assert_eq!(take_scroll_pixels(&mut rem, 1), 0);
        assert_eq!(take_scroll_pixels(&mut rem, 2), 1);
        assert_eq!(rem, 0);

        assert_eq!(next_click_count(1, 200, 1.0), 2);
        assert_eq!(next_click_count(3, 100, 0.0), 1);
        let c = clamp_to_displays(2000.0, 500.0, &[(0.0, 0.0, 1920.0, 1080.0)]);
        assert_eq!(c, (1919.0, 500.0));
    }
}

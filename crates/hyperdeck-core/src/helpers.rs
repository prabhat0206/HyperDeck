use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::net::Ipv4Addr;
use std::path::Path;
use std::sync::LazyLock;

use crate::config::{AgentConfig, Shortcut, ShortcutValue, WidgetConfig};

static PLAIN_NUM_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^-?[0-9]{1,15}(\.[0-9]{1,12})?$").unwrap());
static ADDRESS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z][A-Za-z0-9+.\-]+:").unwrap());

pub const VALUE_PLACEHOLDER: &str = "{value}";

pub fn can_take_value(s: &Shortcut) -> bool {
    !s.toggle
        && !s.cmd.trim().is_empty()
        && !s
            .cmd
            .trim_start()
            .to_ascii_lowercase()
            .starts_with("builtin:")
}

pub fn normalize_shortcut_value(s: &Shortcut) -> Option<ShortcutValue> {
    if can_take_value(s) {
        s.value.as_ref().map(clamp_range)
    } else {
        None
    }
}

fn bound_num(x: f64) -> f64 {
    if !x.is_finite() {
        return 0.0;
    }
    let clamped = x.clamp(-1e12, 1e12);
    (clamped * 1_000_000.0).round() / 1_000_000.0
}

pub fn clamp_range(v: &ShortcutValue) -> ShortcutValue {
    let mut min = bound_num(v.min);
    let mut max = bound_num(v.max);
    if max < min {
        std::mem::swap(&mut min, &mut max);
    }
    let step = if v.step.is_finite() && v.step > 0.0 {
        bound_num(v.step.max(1e-6))
    } else {
        1.0
    };
    ShortcutValue { min, max, step }
}

pub fn format_plain_decimal(n: f64) -> String {
    if n == 0.0 {
        return "0".to_string();
    }
    let rounded = (n * 1_000_000_000_000.0).round() / 1_000_000_000_000.0;
    let s = format!("{:.12}", rounded);
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s == "-0" {
        "0".to_string()
    } else {
        s.to_string()
    }
}

pub fn is_address(cmd: Option<&str>) -> bool {
    let c = cmd.unwrap_or("");
    ADDRESS_RE.is_match(c) && !c.to_ascii_lowercase().starts_with("file:")
}

pub fn check_plain_number(raw: Option<&str>) -> Result<f64, String> {
    let raw = raw.ok_or_else(|| "The value must be a plain number, such as 37 or -2.5.".to_string())?;
    if !PLAIN_NUM_RE.is_match(raw) {
        return Err("The value must be a plain number, such as 37 or -2.5.".to_string());
    }
    let n: f64 = raw
        .parse()
        .map_err(|_| "The value must be a plain number, such as 37 or -2.5.".to_string())?;
    if !n.is_finite() {
        return Err("The value must be a plain number, such as 37 or -2.5.".to_string());
    }
    Ok(n)
}

pub fn parse_wol_mac(text: Option<&str>) -> Option<[u8; 6]> {
    let text = text?.trim();
    if text.is_empty() {
        return None;
    }
    let hex: String = text.chars().filter(|&c| c != ':' && c != '-').collect();
    if hex.len() != 12 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut mac = [0u8; 6];
    for i in 0..6 {
        mac[i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    if mac.iter().all(|&b| b == 0x00) || mac.iter().all(|&b| b == 0xFF) {
        return None;
    }
    Some(mac)
}

pub fn format_mac(mac: [u8; 6]) -> String {
    format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    )
}

fn is_local_broadcast(ip: Ipv4Addr) -> bool {
    if ip == Ipv4Addr::BROADCAST {
        return true;
    }
    let [a, b, ..] = ip.octets();
    a == 10 || (a == 172 && (16..=31).contains(&b)) || (a == 192 && b == 168)
}

pub fn parse_wol_args(args: Option<&str>) -> Result<([u8; 6], Option<Ipv4Addr>), String> {
    let parts: Vec<&str> = args.unwrap_or("").split_whitespace().collect();
    if parts.is_empty() {
        return Err("not a valid MAC address (use AA:BB:CC:DD:EE:FF)".to_string());
    }
    let Some(mac) = parse_wol_mac(Some(parts[0])) else {
        return Err("not a valid MAC address (use AA:BB:CC:DD:EE:FF)".to_string());
    };
    if parts.len() > 2 {
        return Err("too many values: use the MAC address and, optionally, a broadcast address".to_string());
    }
    let mut broadcast = None;
    if parts.len() == 2 {
        let bcast = parts[1];
        if bcast.chars().filter(|&c| c == '.').count() != 3 {
            return Err("not a local broadcast address (use this network's, such as 192.168.1.255, or 255.255.255.255)".to_string());
        }
        let Ok(ip) = bcast.parse::<Ipv4Addr>() else {
            return Err("not a local broadcast address (use this network's, such as 192.168.1.255, or 255.255.255.255)".to_string());
        };
        if !is_local_broadcast(ip) {
            return Err("not a local broadcast address (use this network's, such as 192.168.1.255, or 255.255.255.255)".to_string());
        }
        broadcast = Some(ip);
    }
    Ok((mac, broadcast))
}

pub fn build_wol_packet(mac: [u8; 6]) -> [u8; 102] {
    let mut packet = [0u8; 102];
    packet[..6].fill(0xFF);
    for i in 0..16 {
        let start = 6 + i * 6;
        packet[start..start + 6].copy_from_slice(&mac);
    }
    packet
}

pub fn normalize_rule_days(days: Option<&str>) -> Option<String> {
    let days = days?.trim();
    if days.is_empty() {
        return None;
    }
    let mut set: HashSet<String> = days
        .to_ascii_lowercase()
        .split([',', ' ', ';'])
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    if set.remove("weekdays") {
        for d in ["mon", "tue", "wed", "thu", "fri"] {
            set.insert(d.to_string());
        }
    }
    if set.remove("weekends") {
        for d in ["sat", "sun"] {
            set.insert(d.to_string());
        }
    }
    const ORDER: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
    let list: Vec<&str> = ORDER.iter().copied().filter(|d| set.contains(*d)).collect();
    if list.is_empty() || list.len() == 7 {
        None
    } else {
        Some(list.join(","))
    }
}

pub fn validate_console_profile(p: &crate::config::ConsoleProfile) -> Option<String> {
    const MAX_APPS: usize = 300;
    const MAX_SPEC: usize = 200;
    const MAX_KEYS: usize = 12;
    const MAX_COMBOS: usize = 20;

    let app_names: Vec<&str> = p
        .apps
        .split(',')
        .map(str::trim)
        .map(|a| {
            if a.to_ascii_lowercase().ends_with(".exe") {
                &a[..a.len() - 4]
            } else {
                a
            }
        })
        .filter(|a| !a.is_empty())
        .collect();

    if app_names.is_empty() {
        return Some(format!("App console profile '{}' has no app", p.label));
    }
    if p.apps.chars().count() > MAX_APPS {
        return Some(format!(
            "App console profile '{}': the app list is longer than {} characters",
            p.label, MAX_APPS
        ));
    }
    if p.keys.len() > MAX_KEYS {
        return Some(format!(
            "App console profile '{}' has more than {} keys",
            p.label, MAX_KEYS
        ));
    }

    let mut specs: Vec<(&str, String)> = p
        .keys
        .iter()
        .enumerate()
        .map(|(i, k)| (k.keys.as_str(), format!("key {}", i + 1)))
        .collect();
    if let Some(ref s) = p.dial_left {
        specs.push((s.as_str(), "dial left".to_string()));
    }
    if let Some(ref s) = p.dial_right {
        specs.push((s.as_str(), "dial right".to_string()));
    }
    if let Some(ref s) = p.dial_press {
        specs.push((s.as_str(), "dial press".to_string()));
    }

    for (spec, what) in specs {
        if spec.chars().count() > MAX_SPEC {
            return Some(format!(
                "App console profile '{}', {}: longer than {} characters",
                p.label, what, MAX_SPEC
            ));
        }
        let steps: Vec<&str> = spec
            .split(',')
            .map(str::trim)
            .filter(|x| !x.is_empty())
            .collect();
        if steps.len() > MAX_COMBOS {
            return Some(format!(
                "App console profile '{}', {}: more than {} key presses",
                p.label, what, MAX_COMBOS
            ));
        }
    }
    None
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StackChild {
    pub id: String,
    #[serde(rename = "type")]
    pub widget_type: String,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<HashMap<String, Value>>,
}

pub fn stack_children(parent: &WidgetConfig) -> Vec<StackChild> {
    if parent.widget_type != "stack" {
        return Vec::new();
    }
    let Some(opts) = &parent.options else {
        return Vec::new();
    };
    let Some(raw) = opts.get("widgets") else {
        return Vec::new();
    };
    let parsed: Option<Value> = match raw {
        Value::String(s) => serde_json::from_str(s).ok(),
        other => Some(other.clone()),
    };
    let Some(Value::Array(arr)) = parsed else {
        return Vec::new();
    };

    arr.into_iter()
        .take(12)
        .enumerate()
        .filter_map(|(idx, item)| {
            let obj = item.as_object()?;
            let raw_type = obj.get("type")?.as_str()?;
            let wtype = if raw_type == "mac-dock" {
                "app-dock"
            } else {
                raw_type
            };
            if wtype == "stack" || wtype == "command" || !crate::catalog::is_widget(wtype) {
                return None;
            }
            let id = obj
                .get("id")
                .and_then(|v| v.as_str())
                .map(|s| if raw_type == "mac-dock" && s == "mac-dock" { "app-dock" } else { s })
                .map(str::to_string)
                .unwrap_or_else(|| format!("card-{}", idx));
            let enabled = obj.get("enabled").and_then(|v| v.as_bool()) != Some(false)
                && obj.get("active").and_then(|v| v.as_bool()) != Some(false);
            let options = obj.get("options").and_then(|v| v.as_object()).map(|m| {
                m.iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect::<HashMap<String, Value>>()
            });
            Some(StackChild {
                id,
                widget_type: wtype.to_string(),
                enabled,
                options,
            })
        })
        .collect()
}

pub fn public_widget_options(w: &WidgetConfig) -> Option<HashMap<String, Value>> {
    if w.widget_type == "command" {
        return w.options.as_ref().map(|m| {
            m.iter()
                .filter(|(k, _)| *k == "title" || *k == "interval")
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        });
    }
    if w.widget_type != "stack" {
        return w.options.clone();
    }
    let mut opts = w.options.clone()?;
    if opts.contains_key("widgets") {
        let children = stack_children(w);
        if let Ok(v) = serde_json::to_value(children) {
            opts.insert("widgets".to_string(), v);
        }
    }
    Some(opts)
}

pub fn find_panel_widget<'a>(
    cfg: &'a AgentConfig,
    device_id: Option<&str>,
    key: Option<&str>,
    widget_type: &str,
) -> Option<WidgetConfig> {
    let key = key.filter(|k| !k.is_empty())?;
    for page in cfg.pages_for(device_id) {
        if !page.enabled {
            continue;
        }
        for w in page.widgets.as_deref().unwrap_or(&[]) {
            let direct_key = format!("{}/{}", page.id, w.id);
            if w.widget_type == widget_type && direct_key == key {
                return Some(w.clone());
            }
            for ch in stack_children(w) {
                if !ch.enabled {
                    continue;
                }
                let stack_key = format!("{}/{}:{}", page.id, w.id, ch.id);
                if ch.widget_type == widget_type && stack_key == key {
                    return Some(WidgetConfig {
                        id: ch.id,
                        widget_type: ch.widget_type,
                        options: ch.options,
                        ..Default::default()
                    });
                }
            }
        }
    }
    None
}

pub fn resolve_shortcut_program_path(cmd: &str, cwd: Option<&str>) -> Option<String> {
    let trimmed = cmd.trim().trim_matches('"');
    if trimmed.is_empty()
        || trimmed.to_ascii_lowercase().starts_with("builtin:")
        || is_address(Some(trimmed))
    {
        return None;
    }
    let colon = trimmed.find(':');
    if let Some(pos) = colon {
        if pos != 1 {
            return None;
        }
    }
    let expanded = if let Some(rest) = trimmed.strip_prefix('~') {
        let home = std::env::var("HOME").unwrap_or_default();
        format!("{}{}", home, rest)
    } else {
        trimmed.to_string()
    };

    if expanded.to_ascii_lowercase().ends_with(".app") || expanded.contains('/') {
        let p = Path::new(&expanded);
        let full = if p.is_absolute() {
            p.to_path_buf()
        } else if let Some(cwd_val) = cwd.filter(|s| !s.is_empty()) {
            let cwd_exp = if let Some(rest) = cwd_val.strip_prefix('~') {
                format!("{}{}", std::env::var("HOME").unwrap_or_default(), rest)
            } else {
                cwd_val.to_string()
            };
            Path::new(&cwd_exp).join(p)
        } else {
            p.to_path_buf()
        };
        let ok = if full
            .to_string_lossy()
            .to_ascii_lowercase()
            .ends_with(".app")
        {
            full.is_dir()
        } else {
            full.is_file()
        };
        return ok.then(|| full.to_string_lossy().to_string());
    }

    let path_var = std::env::var("PATH").unwrap_or_default();
    for dir in path_var.split(':').filter(|d| !d.is_empty()) {
        let candidate = Path::new(dir).join(&expanded);
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().to_string());
        }
    }
    None
}

pub fn shortcut_program_revision(sc: &Shortcut) -> Option<i64> {
    let resolved = resolve_shortcut_program_path(&sc.cmd, sc.cwd.as_deref())?;
    let path = Path::new(&resolved);
    let meta = std::fs::metadata(path).ok()?;
    let modified = meta
        .modified()
        .ok()
        .and_then(crate::paths::system_time_to_dotnet_ticks)
        .unwrap_or(0);
    let size = if meta.is_dir() { 0 } else { meta.len() };
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(resolved.as_bytes());
    hasher.update(size.to_le_bytes());
    hasher.update(modified.to_le_bytes());
    let digest = hasher.finalize();
    let mut arr = [0u8; 8];
    arr.copy_from_slice(&digest[..8]);
    Some(i64::from_le_bytes(arr))
}

pub fn sanitize_json_camel_map(mut m: Map<String, Value>) -> Map<String, Value> {
    m.retain(|_, v| !v.is_null());
    m
}

pub fn expand_home(s: &str) -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    if s == "~" {
        return home;
    }
    if let Some(rest) = s.strip_prefix("~/") {
        return format!("{}/{}", home, rest);
    }
    if !home.is_empty() {
        return s.replace(" ~/", &format!(" {}/", home));
    }
    s.to_string()
}

pub fn resolve_shortcut_executable(cmd: &str, cwd: Option<&str>) -> Option<String> {
    let c = expand_home(cmd);
    if c.trim().is_empty() || is_address(Some(&c)) {
        return None;
    }
    let has_dir = c.contains('/') || c.contains('\\');
    let candidate = if has_dir && !Path::new(&c).is_absolute() {
        if let Some(cwd_val) = cwd.filter(|s| !s.is_empty()) {
            Path::new(&expand_home(cwd_val)).join(&c)
        } else {
            Path::new(&c).to_path_buf()
        }
    } else {
        Path::new(&c).to_path_buf()
    };

    let can_run = |p: &Path| -> bool {
        if !p.is_file() {
            return false;
        }
        let Ok(cstr) = std::ffi::CString::new(p.to_string_lossy().as_bytes()) else {
            return false;
        };
        unsafe { libc::access(cstr.as_ptr(), libc::X_OK) == 0 }
    };

    if has_dir {
        return can_run(&candidate).then(|| {
            std::fs::canonicalize(&candidate)
                .unwrap_or(candidate)
                .to_string_lossy()
                .to_string()
        });
    }

    let path_var = std::env::var("PATH").unwrap_or_default();
    for dir in path_var.split(':').filter(|d| !d.is_empty()) {
        let p = Path::new(dir).join(&c);
        if can_run(&p) {
            return Some(
                std::fs::canonicalize(&p)
                    .unwrap_or(p)
                    .to_string_lossy()
                    .to_string(),
            );
        }
    }
    None
}

fn scan_value_placeholder(args: Option<&str>) -> (bool, bool) {
    let Some(args) = args else {
        return (false, false);
    };
    let bytes = args.as_bytes();
    let mut quoted = false;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            let mut slashes = 0;
            let mut j = i;
            while j > 0 && bytes[j - 1] == b'\\' {
                slashes += 1;
                j -= 1;
            }
            if slashes % 2 == 0 {
                quoted = !quoted;
            }
            i += 1;
        } else if args[i..].starts_with(VALUE_PLACEHOLDER) {
            let end = i + VALUE_PLACEHOLDER.len();
            let left_ok = i == 0 || matches!(bytes[i - 1], b' ' | b'\t');
            let right_ok = end == bytes.len() || matches!(bytes[end], b' ' | b'\t');
            if quoted || !left_ok || !right_ok {
                return (true, quoted);
            }
            i = end;
        } else {
            // Advance by UTF-8 char length
            let ch_len = args[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
            i += ch_len;
        }
    }
    (false, quoted)
}

pub fn split_command_args(args: &str) -> Vec<(String, bool)> {
    let mut list = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut any = false;
    let mut had_quote = false;
    let chars: Vec<char> = args.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' {
            let mut n = 0;
            while i + n < chars.len() && chars[i + n] == '\\' {
                n += 1;
            }
            if i + n < chars.len() && chars[i + n] == '"' {
                for _ in 0..(n / 2) {
                    current.push('\\');
                }
                i += n;
                if n % 2 == 1 {
                    current.push('"');
                } else if quoted && i + 1 < chars.len() && chars[i + 1] == '"' {
                    current.push('"');
                    i += 1;
                } else {
                    quoted = !quoted;
                }
                had_quote = true;
            } else {
                for _ in 0..n {
                    current.push('\\');
                }
                i += n - 1;
            }
            any = true;
        } else if c == '"' {
            if quoted && i + 1 < chars.len() && chars[i + 1] == '"' {
                current.push('"');
                i += 1;
            } else {
                quoted = !quoted;
            }
            had_quote = true;
            any = true;
        } else if !quoted && (c == ' ' || c == '\t') {
            if any {
                let placeholder = current == VALUE_PLACEHOLDER && !had_quote;
                list.push((std::mem::take(&mut current), placeholder));
                any = false;
                had_quote = false;
            }
        } else {
            current.push(c);
            any = true;
        }
        i += 1;
    }
    if any {
        let placeholder = current == VALUE_PLACEHOLDER && !had_quote;
        list.push((current, placeholder));
    }
    list
}

pub fn shortcut_arguments(args: Option<&str>, value: Option<&str>) -> Result<Vec<String>, String> {
    let (embedded, open_quote) = scan_value_placeholder(args);
    if embedded || (value.is_some() && open_quote) {
        return Err(format!("{} must be an argument of its own", VALUE_PLACEHOLDER));
    }
    let mut out = Vec::new();
    let mut placed = false;
    for (text, is_ph) in split_command_args(args.unwrap_or("")) {
        if is_ph {
            placed = true;
            if let Some(v) = value {
                out.push(v.to_string());
            }
        } else {
            out.push(text);
        }
    }
    if !placed {
        if let Some(v) = value {
            out.push(v.to_string());
        }
    }
    Ok(out)
}

pub fn without_value_placeholder(args: Option<&str>) -> Option<String> {
    let a = args?;
    if !a.contains(VALUE_PLACEHOLDER) {
        return Some(a.to_string());
    }
    let cleaned = a.replace(VALUE_PLACEHOLDER, "");
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

pub fn check_shortcut_value(sc: &Shortcut, raw: Option<&str>) -> Result<String, String> {
    let Some(range) = sc.value.as_ref().filter(|_| can_take_value(sc)) else {
        return Err("This shortcut takes no value. Only a key that starts a program or opens an address, with a value range in its settings, takes one.".to_string());
    };
    if resolve_shortcut_executable(&sc.cmd, sc.cwd.as_deref()).is_some() {
        if sc.cmd.contains(VALUE_PLACEHOLDER) {
            return Err(format!(
                "{} goes in the arguments of a program, not in its name.",
                VALUE_PLACEHOLDER
            ));
        }
        let (embedded, open_quote) = scan_value_placeholder(sc.args.as_deref());
        if embedded {
            return Err(format!(
                "In this shortcut's arguments, {} must be an unquoted argument of its own, with a space or a tab between it and the next argument.",
                VALUE_PLACEHOLDER
            ));
        }
        if open_quote {
            return Err("This shortcut's arguments leave a quote open, so the number would not be an argument of its own.".to_string());
        }
    } else if is_address(Some(&sc.cmd)) {
        if !sc.cmd.contains(VALUE_PLACEHOLDER) {
            return Err(format!(
                "This shortcut opens an address, which takes no arguments. Put {} in the address to send it the number.",
                VALUE_PLACEHOLDER
            ));
        }
    } else {
        return Err(format!(
            "This shortcut takes a number only when it starts a program found on this computer, or opens an address with {} in it.",
            VALUE_PLACEHOLDER
        ));
    }

    let n = check_plain_number(raw)?;
    let r = clamp_range(range);
    if n < r.min || n > r.max {
        return Err(format!(
            "The value must be from {} to {}.",
            format_plain_decimal(r.min),
            format_plain_decimal(r.max)
        ));
    }
    // Check multiple of step using scaled integer tolerance matching decimal precision
    let offset = n - r.min;
    let steps = (offset / r.step).round();
    if (offset - steps * r.step).abs() > 1e-7 {
        return Err(format!(
            "The value must be {} plus a multiple of {}.",
            format_plain_decimal(r.min),
            format_plain_decimal(r.step)
        ));
    }
    Ok(format_plain_decimal(n))
}

#[derive(Default)]
pub struct ValueRateGate {
    runs: std::sync::Mutex<HashMap<String, std::collections::VecDeque<i64>>>,
}

impl ValueRateGate {
    pub const PER_SECOND: usize = 4;
    const SWEEP_ABOVE: usize = 32;

    pub fn try_take(&self, id: &str) -> bool {
        self.try_take_at(id, crate::paths::now_unix_ms())
    }

    pub fn try_take_at(&self, id: &str, now_ms: i64) -> bool {
        let mut map = self.runs.lock().unwrap();
        if map.len() > Self::SWEEP_ABOVE {
            map.retain(|_, q| q.back().is_some_and(|&t| now_ms - t < 1000));
        }
        let q = map.entry(id.to_string()).or_default();
        while q.front().is_some_and(|&t| now_ms - t >= 1000) {
            q.pop_front();
        }
        if q.len() >= Self::PER_SECOND {
            return false;
        }
        q.push_back(now_ms);
        true
    }
}

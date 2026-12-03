#![cfg(target_os = "macos")]

use crate::audio::AudioControl;
use crate::input::{KeySender, MacKeyboard, ACCESSIBILITY_HINT};
use crate::processes::{extract_app_icon_png, ProcessMonitor};
use hyperdeck_core::config::{AgentConfig, Shortcut};
use hyperdeck_core::helpers::{
    build_wol_packet, expand_home, is_address, parse_wol_args, resolve_shortcut_executable,
    resolve_shortcut_program_path, shortcut_arguments, split_command_args, without_value_placeholder,
    VALUE_PLACEHOLDER,
};
use hyperdeck_core::media_stores::ShortcutIconUploads;
use hyperdeck_core::push::{PushItem, PushStore};
use hyperdeck_core::security::eligible_lan_nics;
use serde_json::Value;
use std::collections::HashMap;
use std::io::Write;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

static PASTE_GATE: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

pub struct Clipboard;

impl Clipboard {
    pub fn get_text() -> String {
        Command::new("/usr/bin/pbpaste")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default()
    }

    pub fn set_text(text: &str) -> Result<(), String> {
        let mut child = Command::new("/usr/bin/pbcopy")
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|e| format!("pbcopy failed: {}", e))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(text.as_bytes())
                .map_err(|e| format!("pbcopy write failed: {}", e))?;
        }
        let status = child.wait().map_err(|e| format!("pbcopy wait: {}", e))?;
        if status.success() {
            Ok(())
        } else {
            Err("pbcopy exited non-zero".to_string())
        }
    }
}

// ---------------------------------------------------------------------------
// MacroFlow (`if:running:`, `if:muted`, `if:on:`, `if:push:`, `else`, `endif`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlowWord {
    None,
    If(String),
    Else,
    EndIf,
}

pub fn classify_macro_step(step: &str) -> FlowWord {
    let text = step.trim();
    let word = text.trim_end_matches(':').trim().to_ascii_lowercase();
    if word == "else" {
        return FlowWord::Else;
    }
    if word == "endif" {
        return FlowWord::EndIf;
    }
    if text.len() >= 3 && text[..3].eq_ignore_ascii_case("if:") {
        return FlowWord::If(text[3..].trim().to_string());
    }
    FlowWord::None
}

fn split_condition(condition: &str) -> (bool, String, String) {
    let mut text = condition.trim();
    let negate = text.starts_with('!');
    if negate {
        text = text[1..].trim();
    }
    match text.find(':') {
        None => (negate, text.to_ascii_lowercase(), String::new()),
        Some(idx) => (
            negate,
            text[..idx].trim().to_ascii_lowercase(),
            text[idx + 1..].trim().to_string(),
        ),
    }
}

fn strip_exe(program: &str) -> &str {
    if program.len() >= 4 && program[program.len() - 4..].eq_ignore_ascii_case(".exe") {
        program[..program.len() - 4].trim()
    } else {
        program
    }
}

pub fn check_macro_flow(steps: &[String], cfg: Option<&AgentConfig>) -> Result<(), String> {
    let mut open: Vec<bool> = Vec::new();
    for (idx, step) in steps.iter().enumerate() {
        let n = idx + 1;
        match classify_macro_step(step) {
            FlowWord::If(cond) => {
                let (_, name, arg) = split_condition(&cond);
                if !matches!(name.as_str(), "muted" | "running" | "on" | "push") {
                    return Err(format!(
                        "step {}: unknown condition \"{}\" (use running:, muted, on: or push:, with ! in front to turn it around)",
                        n, cond
                    ));
                }
                if name == "muted" && !arg.is_empty() {
                    return Err(format!("step {}: \"muted\" takes no value", n));
                }
                if name != "muted" && arg.is_empty() {
                    return Err(format!("step {}: \"{}\" needs a value", n, name));
                }
                if name == "running" && strip_exe(&arg).is_empty() {
                    return Err(format!("step {}: \"running:\" needs a program name", n));
                }
                if name == "on" {
                    if let Some(c) = cfg {
                        if !c.shortcuts.iter().any(|s| s.id == arg) {
                            return Err(format!("step {}: no such shortcut: {}", n, arg));
                        }
                    }
                }
                open.push(false);
            }
            FlowWord::Else => {
                let Some(seen_else) = open.pop() else {
                    return Err(format!("step {}: else without a matching if:", n));
                };
                if seen_else {
                    return Err(format!("step {}: a second else for the same if:", n));
                }
                open.push(true);
            }
            FlowWord::EndIf => {
                if open.pop().is_none() {
                    return Err(format!("step {}: endif without a matching if:", n));
                }
            }
            FlowWord::None => {}
        }
    }
    if !open.is_empty() {
        return Err("an if: has no endif".to_string());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Shortcuts runner + Toggle/Cycle state
// ---------------------------------------------------------------------------

struct CycleState {
    list: String,
    cursor: isize,
    retry: Option<usize>,
    shown: Option<usize>,
}

pub struct ShortcutRunner {
    remembered: Mutex<HashMap<String, bool>>,
    cycles: Mutex<HashMap<String, CycleState>>,
}

impl Default for ShortcutRunner {
    fn default() -> Self {
        Self {
            remembered: Mutex::new(HashMap::new()),
            cycles: Mutex::new(HashMap::new()),
        }
    }
}

impl ShortcutRunner {
    pub fn states(
        &self,
        cfg: &AgentConfig,
        push: &PushStore,
        audio: Option<&AudioControl>,
    ) -> Option<HashMap<String, bool>> {
        let snap = push.snapshot();
        let muted = audio.and_then(|a| a.snapshot()).map(|s| s.muted);
        let mut map = HashMap::new();
        for sc in &cfg.shortcuts {
            if !(sc.toggle
                || sc.cmd == "builtin:mute"
                || sc.cmd == "builtin:phone-mic"
                || sc.cmd == "builtin:openclaw-talk")
            {
                continue;
            }
            if let Some(on) = self.state_of(sc, &snap, muted) {
                map.insert(sc.id.clone(), on);
            }
        }
        if map.is_empty() {
            None
        } else {
            Some(map)
        }
    }

    fn state_of(
        &self,
        sc: &Shortcut,
        push_snap: &HashMap<String, PushItem>,
        audio_muted: Option<bool>,
    ) -> Option<bool> {
        if sc.cmd == "builtin:mute" && sc.state_key.is_none() {
            return audio_muted;
        }
        if sc.cmd == "builtin:phone-mic" && sc.state_key.is_none() {
            return None;
        }
        if let Some(ref sk) = sc.state_key {
            return Some(push_is_on(push_snap, sk));
        }
        Some(
            self.remembered
                .lock()
                .unwrap()
                .get(&sc.id)
                .copied()
                .unwrap_or(false),
        )
    }

    pub fn cycle_states(&self, cfg: &AgentConfig) -> Option<HashMap<String, String>> {
        let cycles = self.cycles.lock().unwrap();
        let mut map = HashMap::new();
        for sc in &cfg.shortcuts {
            if sc.cmd != "builtin:cycle" {
                continue;
            }
            let list = cycle_list_key(sc);
            if let Some(st) = cycles.get(&sc.id) {
                if st.list == list {
                    if let Some(at) = st.shown {
                        if let Some(ids) = sc.cycle.as_ref() {
                            if let Some(id) = ids.get(at) {
                                map.insert(sc.id.clone(), id.clone());
                            }
                        }
                    }
                }
            }
        }
        if map.is_empty() {
            None
        } else {
            Some(map)
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn run(
        &self,
        cfg: &AgentConfig,
        id: &str,
        push: &PushStore,
        audio: &AudioControl,
        procs: Option<&ProcessMonitor>,
        hold: bool,
        number: Option<&str>,
        on_locked: Option<&dyn Fn()>,
    ) -> Result<(), String> {
        let Some(mut sc) = cfg.shortcuts.iter().find(|s| s.id == id).cloned() else {
            return Err(format!("no such shortcut: {}", id));
        };
        if hold {
            let Some(ref lp_id) = sc.long_press else {
                return Err(format!("shortcut {} has no long press", id));
            };
            let Some(held) = cfg.shortcuts.iter().find(|s| &s.id == lp_id).cloned() else {
                return Err(format!("shortcut {} has no long press", id));
            };
            if number.is_some() {
                return Err("a long press takes no value".to_string());
            }
            sc = held;
        }
        self.run_core(Some(cfg), &sc, push, audio, procs, 0, number, on_locked)
    }

    #[allow(clippy::too_many_arguments)]
    fn run_core(
        &self,
        cfg: Option<&AgentConfig>,
        sc: &Shortcut,
        push: &PushStore,
        audio: &AudioControl,
        procs: Option<&ProcessMonitor>,
        depth: usize,
        number: Option<&str>,
        on_locked: Option<&dyn Fn()>,
    ) -> Result<(), String> {
        if !sc.toggle {
            return self.execute(sc, cfg, depth, push, audio, procs, number, on_locked);
        }
        if number.is_some() {
            return Err("an on / off key takes no value".to_string());
        }
        let snap = push.snapshot();
        let muted = audio.snapshot().map(|a| a.muted);
        let on = self.state_of(sc, &snap, muted).unwrap_or(false);
        let target = if on && sc.off_cmd.is_some() {
            Shortcut {
                id: sc.id.clone(),
                label: sc.label.clone(),
                cmd: sc.off_cmd.clone().unwrap_or_default(),
                args: sc.off_args.clone(),
                cwd: sc.cwd.clone(),
                ..Default::default()
            }
        } else {
            sc.clone()
        };
        let res = self.execute(&target, cfg, depth, push, audio, procs, None, on_locked);
        if res.is_ok()
            && sc.state_key.is_none()
            && sc.cmd != "builtin:mute"
            && sc.cmd != "builtin:phone-mic"
        {
            self.remembered.lock().unwrap().insert(sc.id.clone(), !on);
        }
        res
    }

    #[allow(clippy::too_many_arguments)]
    fn run_cycle(
        &self,
        cfg: Option<&AgentConfig>,
        sc: &Shortcut,
        push: &PushStore,
        audio: &AudioControl,
        procs: Option<&ProcessMonitor>,
        depth: usize,
        on_locked: Option<&dyn Fn()>,
    ) -> Result<(), String> {
        if depth > 3 {
            return Err("keys call each other too deeply".to_string());
        }
        let Some(cfg) = cfg else {
            return Ok(());
        };
        let ids = sc.cycle.as_deref().unwrap_or(&[]);
        if ids.is_empty() {
            return Ok(());
        }
        let list = cycle_list_key(sc);
        let slot = {
            let mut cycles = self.cycles.lock().unwrap();
            let entry = cycles.entry(sc.id.clone()).or_insert_with(|| CycleState {
                list: list.clone(),
                cursor: -1,
                retry: None,
                shown: None,
            });
            if entry.list != list {
                *entry = CycleState {
                    list: list.clone(),
                    cursor: -1,
                    retry: None,
                    shown: None,
                };
            }
            let s = entry
                .retry
                .unwrap_or_else(|| ((entry.cursor + 1) as usize) % ids.len());
            entry.retry = None;
            entry.cursor = s as isize;
            s
        };
        let target_id = &ids[slot];
        let res = match cfg.shortcuts.iter().find(|s| &s.id == target_id) {
            Some(target) => {
                self.run_core(Some(cfg), target, push, audio, procs, depth + 1, None, on_locked)
            }
            None => Err(format!("no such shortcut: {}", target_id)),
        };

        let mut cycles = self.cycles.lock().unwrap();
        if let Some(now) = cycles.get_mut(&sc.id) {
            if now.list == list {
                if res.is_ok() {
                    now.shown = Some(slot);
                } else if now.retry.is_none() {
                    now.retry = Some(slot);
                }
            }
        }
        res
    }

    #[allow(clippy::too_many_arguments)]
    pub fn execute(
        &self,
        sc: &Shortcut,
        cfg: Option<&AgentConfig>,
        depth: usize,
        push: &PushStore,
        audio: &AudioControl,
        procs: Option<&ProcessMonitor>,
        number: Option<&str>,
        on_locked: Option<&dyn Fn()>,
    ) -> Result<(), String> {
        if number.is_some()
            && (sc.value.is_none() || !hyperdeck_core::helpers::can_take_value(sc))
        {
            return Err("this shortcut takes no value".to_string());
        }

        let res: Result<(), String> = match sc.cmd.as_str() {
            "builtin:cycle" => self.run_cycle(cfg, sc, push, audio, procs, depth, on_locked),
            "builtin:keys" => KeySender::send_keys(sc.args.as_deref().unwrap_or("")),
            "builtin:text" => MacKeyboard::type_text(&with_clipboard(sc.args.as_deref().unwrap_or(""))),
            "builtin:macro" => {
                if depth > 3 {
                    Err("macros call each other too deeply".to_string())
                } else {
                    let steps = sc.steps.as_deref().unwrap_or(&[]);
                    check_macro_flow(steps, cfg)?;
                    let mut open: Vec<(bool, bool)> = Vec::new();
                    let mut active = true;
                    let mut outcome = Ok(());
                    for step in steps {
                        match classify_macro_step(step) {
                            FlowWord::If(cond) => {
                                let holds = if active {
                                    self.eval_condition(&cond, cfg, push, audio, procs)?
                                } else {
                                    false
                                };
                                open.push((active, holds));
                                active = holds;
                                continue;
                            }
                            FlowWord::Else => {
                                if let Some(&(outer, held_if)) = open.last() {
                                    active = outer && !held_if;
                                }
                                continue;
                            }
                            FlowWord::EndIf => {
                                if let Some((outer, _)) = open.pop() {
                                    active = outer;
                                }
                                continue;
                            }
                            FlowWord::None => {}
                        }
                        if !active {
                            continue;
                        }
                        let (kind, val) = match step.find(':') {
                            Some(i) if i > 0 => (
                                step[..i].trim().to_ascii_lowercase(),
                                step[i + 1..].trim().to_string(),
                            ),
                            _ => ("keys".to_string(), step.trim().to_string()),
                        };
                        let step_res = match kind.as_str() {
                            "keys" => KeySender::send_keys(&val),
                            "text" => MacKeyboard::type_text(&with_clipboard(&val)),
                            "clipboard" => Clipboard::set_text(&with_clipboard(&val)),
                            "paste" => paste_through_clipboard(&with_clipboard(&val)),
                            "wait" => {
                                let ms = val.parse::<u64>().unwrap_or(0).min(10_000);
                                std::thread::sleep(Duration::from_millis(ms));
                                Ok(())
                            }
                            "shortcut" => {
                                let other = cfg
                                    .and_then(|c| c.shortcuts.iter().find(|s| s.id == val))
                                    .ok_or_else(|| format!("no such shortcut: {}", val));
                                match other {
                                    Ok(o) => self.run_core(
                                        cfg,
                                        o,
                                        push,
                                        audio,
                                        procs,
                                        depth + 1,
                                        None,
                                        on_locked,
                                    ),
                                    Err(e) => Err(e),
                                }
                            }
                            _ => Err(format!(
                                "unknown macro step \"{}\" (use keys:, text:, clipboard:, paste:, wait:, shortcut: or if: … else … endif)",
                                step
                            )),
                        };
                        if let Err(e) = step_res {
                            outcome = Err(e);
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(40));
                    }
                    outcome
                }
            }
            "builtin:wake" => send_wol(sc.args.as_deref()),
            "builtin:phone-mic" => Err("the phone mic needs Windows".to_string()),
            "builtin:lock" => {
                run_pmset_sleep()?;
                if let Some(cb) = on_locked {
                    cb();
                }
                Ok(())
            }
            "builtin:monitor-off" => run_pmset_sleep(),
            "builtin:mute" => {
                if audio.toggle_mute() {
                    Ok(())
                } else {
                    Err("could not toggle mute on the current output".to_string())
                }
            }
            "builtin:dock-autohide" => crate::dock::toggle_autohide(),
            _ => start_shortcut(sc, number),
        };

        match &res {
            Ok(()) => tracing::info!("shortcut: {}", sc.label),
            Err(msg) => tracing::warn!("shortcut {} failed: {}", sc.label, msg),
        }
        res
    }

    fn eval_condition(
        &self,
        condition: &str,
        cfg: Option<&AgentConfig>,
        push: &PushStore,
        audio: &AudioControl,
        procs: Option<&ProcessMonitor>,
    ) -> Result<bool, String> {
        let (negate, name, arg) = split_condition(condition);
        let holds = match name.as_str() {
            "running" => {
                let target = strip_exe(&arg);
                if let Some(pm) = procs {
                    pm.snapshot()
                        .iter()
                        .any(|g| g.name.eq_ignore_ascii_case(target))
                } else {
                    process_running_by_name(target)
                }
            }
            "muted" => audio.snapshot().is_some_and(|a| a.muted),
            "on" => {
                let other = cfg
                    .and_then(|c| c.shortcuts.iter().find(|s| s.id == arg))
                    .ok_or_else(|| format!("no such shortcut: {}", arg))?;
                let snap = push.snapshot();
                let muted = audio.snapshot().map(|a| a.muted);
                self.state_of(other, &snap, muted) == Some(true)
            }
            "push" => push_is_on(&push.snapshot(), &arg),
            _ => return Err(format!("unknown condition \"{}\"", condition)),
        };
        Ok(holds != negate)
    }
}

fn cycle_list_key(sc: &Shortcut) -> String {
    sc.cycle.as_deref().unwrap_or(&[]).join("\n")
}

fn with_clipboard(text: &str) -> String {
    const TAG: &str = "{clipboard}";
    const MAX_CLIP: usize = 10_000;
    if !text.contains(TAG) {
        return text.to_string();
    }
    let clip = Clipboard::get_text();
    let trimmed: String = clip.chars().take(MAX_CLIP).collect();
    text.replace(TAG, &trimmed)
}

fn paste_through_clipboard(text: &str) -> Result<(), String> {
    let _guard = PASTE_GATE.lock().unwrap();
    let before = Clipboard::get_text();
    Clipboard::set_text(text)?;
    std::thread::sleep(Duration::from_millis(40));
    let paste_res = KeySender::send_keys("win+v");
    std::thread::sleep(Duration::from_millis(400));
    if Clipboard::get_text() == text {
        let _ = Clipboard::set_text(&before);
    }
    paste_res
}

fn run_pmset_sleep() -> Result<(), String> {
    let out = Command::new("/usr/bin/pmset")
        .arg("displaysleepnow")
        .output()
        .map_err(|e| format!("pmset failed: {}", e))?;
    if out.status.success() {
        Ok(())
    } else {
        Err("pmset displaysleepnow failed".to_string())
    }
}

fn process_running_by_name(name: &str) -> bool {
    let target = name.to_ascii_lowercase();
    let count_hint = unsafe { crate::sys_ffi::proc_listallpids(std::ptr::null_mut(), 0) };
    if count_hint <= 0 {
        return false;
    }
    let mut pids = vec![0i32; count_hint as usize + 32];
    let count = unsafe {
        crate::sys_ffi::proc_listallpids(
            pids.as_mut_ptr().cast::<std::ffi::c_void>(),
            (pids.len() * std::mem::size_of::<i32>()) as i32,
        )
    };
    if count <= 0 {
        return false;
    }
    let n = (count as usize).min(pids.len());
    for &pid in &pids[..n] {
        if pid <= 0 {
            continue;
        }
        let mut buf = [0u8; crate::sys_ffi::PROC_PIDPATHINFO_MAXSIZE as usize];
        let len = unsafe {
            crate::sys_ffi::proc_pidpath(
                pid,
                buf.as_mut_ptr().cast::<std::ffi::c_void>(),
                crate::sys_ffi::PROC_PIDPATHINFO_MAXSIZE,
            )
        };
        if len > 0 {
            if let Ok(p) = std::str::from_utf8(&buf[..len as usize]) {
                if let Some(stem) = Path::new(p).file_name().and_then(|s| s.to_str()) {
                    if stem.to_ascii_lowercase() == target {
                        return true;
                    }
                }
            }
        }
    }
    false
}

pub fn send_wol(args: Option<&str>) -> Result<(), String> {
    let (mac, broadcast) = parse_wol_args(args)?;
    let nics = eligible_lan_nics();
    if nics.is_empty() {
        return Err(
            "no network interface to send from (a private LAN address is needed; Tailscale and VPN adapters do not count)"
                .to_string(),
        );
    }
    if let Some(bcast) = broadcast {
        if bcast != Ipv4Addr::BROADCAST && !nics.iter().any(|n| n.broadcast == bcast) {
            let valid: Vec<String> = nics.iter().map(|n| n.broadcast.to_string()).collect();
            return Err(format!(
                "{} is not the broadcast address of any of this computer's networks ({}) or 255.255.255.255",
                bcast,
                valid.join(", ")
            ));
        }
    }

    let packet = build_wol_packet(mac);
    let mut delivered = false;
    let mut first_err: Option<String> = None;
    for round in 0..3 {
        if round > 0 {
            std::thread::sleep(Duration::from_millis(100));
        }
        for nic in &nics {
            let targets: Vec<Ipv4Addr> = match broadcast {
                Some(b) => vec![b],
                None => vec![nic.broadcast, Ipv4Addr::BROADCAST],
            };
            for target in targets {
                match UdpSocket::bind(SocketAddrV4::new(nic.address, 0)) {
                    Ok(sock) => {
                        let _ = sock.set_broadcast(true);
                        match sock.send_to(&packet, SocketAddrV4::new(target, 9)) {
                            Ok(_) => delivered = true,
                            Err(e) => {
                                if first_err.is_none() {
                                    first_err = Some(e.to_string());
                                }
                            }
                        }
                    }
                    Err(e) => {
                        if first_err.is_none() {
                            first_err = Some(e.to_string());
                        }
                    }
                }
            }
        }
    }
    if delivered {
        Ok(())
    } else {
        Err(first_err.unwrap_or_else(|| "no packet could be sent".to_string()))
    }
}

fn start_shortcut(sc: &Shortcut, value: Option<&str>) -> Result<(), String> {
    let cwd = sc
        .cwd
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(expand_home);

    let mut cmd = if sc.value.is_none() {
        let cmd_exp = expand_home(&sc.cmd);
        let args_exp = expand_home(sc.args.as_deref().unwrap_or(""));
        if is_address(Some(&cmd_exp))
            || cmd_exp.to_ascii_lowercase().ends_with(".app")
            || Path::new(&cmd_exp).is_dir()
        {
            let mut c = Command::new("/usr/bin/open");
            c.arg(&cmd_exp);
            for (arg, _) in split_command_args(&args_exp) {
                c.arg(expand_home(&arg));
            }
            c
        } else {
            let mut c = Command::new(&cmd_exp);
            for (arg, _) in split_command_args(&args_exp) {
                c.arg(expand_home(&arg));
            }
            c
        }
    } else if let Some(prog) = resolve_shortcut_executable(&sc.cmd, sc.cwd.as_deref()) {
        let args = shortcut_arguments(sc.args.as_deref(), value)?;
        let mut c = Command::new(prog);
        for a in args {
            c.arg(expand_home(&a));
        }
        c
    } else {
        if value.is_some()
            && !(is_address(Some(&sc.cmd)) && sc.cmd.contains(VALUE_PLACEHOLDER))
        {
            return Err("the shortcut's program is not there any more".to_string());
        }
        let addr = expand_home(&sc.cmd.replace(VALUE_PLACEHOLDER, value.unwrap_or("")));
        let clean_args = without_value_placeholder(sc.args.as_deref()).unwrap_or_default();
        let mut c = Command::new("/usr/bin/open");
        c.arg(&addr);
        for (a, _) in split_command_args(&clean_args) {
            c.arg(expand_home(&a));
        }
        c
    };

    if let Some(ref dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

pub fn shortcut_icon_bytes(
    sc: &Shortcut,
    uploads: &ShortcutIconUploads,
    upload_only: bool,
) -> Option<(Vec<u8>, &'static str)> {
    if let Some(found) = uploads.read(&sc.id) {
        return Some(found);
    }
    if upload_only {
        return None;
    }
    let resolved = resolve_shortcut_program_path(&sc.cmd, sc.cwd.as_deref())?;
    let name = Path::new(&resolved)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(&sc.id);
    let probe = if resolved.to_ascii_lowercase().ends_with(".app") {
        format!("{}/", resolved)
    } else {
        resolved.clone()
    };
    extract_app_icon_png(name, Some(&probe)).map(|bytes| (bytes, "image/png"))
}

pub fn hint_or_generic_error(err: &str) -> &'static str {
    if err.contains(ACCESSIBILITY_HINT) {
        ACCESSIBILITY_HINT
    } else {
        "The shortcut failed. The agent log on the computer has the details."
    }
}

pub fn push_is_on(snap: &HashMap<String, PushItem>, key: &str) -> bool {
    let (k, want) = match key.split_once('=') {
        Some((left, right)) => (left.trim(), Some(right.trim())),
        None => (key.trim(), None),
    };
    let Some(item) = snap.get(k) else {
        return false;
    };
    let mut d = &item.data;
    if let Some(v) = d.as_object().and_then(|o| o.get("value")) {
        d = v;
    }
    if let Some(want) = want {
        return match d {
            Value::String(s) => s.trim().eq_ignore_ascii_case(want),
            Value::Bool(true) => want.eq_ignore_ascii_case("true"),
            Value::Bool(false) => want.eq_ignore_ascii_case("false"),
            Value::Number(n) => want
                .parse::<serde_json::Number>()
                .ok()
                .is_some_and(|wn| &wn == n),
            _ => false,
        };
    }
    match d {
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0),
        Value::String(s) => {
            !s.is_empty()
                && !matches!(
                    s.to_ascii_lowercase().as_str(),
                    "0" | "false" | "off" | "no"
                )
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macro_flow_validation_and_classification() {
        assert_eq!(
            classify_macro_step("if:running:spotify"),
            FlowWord::If("running:spotify".to_string())
        );
        assert_eq!(classify_macro_step("else:"), FlowWord::Else);
        assert_eq!(classify_macro_step("endif"), FlowWord::EndIf);

        assert!(check_macro_flow(
            &[
                "if:muted".to_string(),
                "keys:space".to_string(),
                "else".to_string(),
                "keys:enter".to_string(),
                "endif".to_string()
            ],
            None
        )
        .is_ok());

        assert!(check_macro_flow(&["else".to_string()], None).is_err());
        assert!(check_macro_flow(&["if:muted".to_string()], None).is_err());
        assert!(check_macro_flow(&["if:bad:x".to_string(), "endif".to_string()], None).is_err());
    }
}

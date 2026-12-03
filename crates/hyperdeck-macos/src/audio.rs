#![cfg(target_os = "macos")]

use crate::sys_ffi::{
    cfstring_to_string, AudioObjectAddPropertyListener, AudioObjectGetPropertyData,
    AudioObjectGetPropertyDataSize, AudioObjectHasProperty, AudioObjectIsPropertySettable,
    AudioObjectPropertyAddress, AudioObjectRemovePropertyListener, AudioObjectSetPropertyData,
    CFRelease,
};
use hyperdeck_core::state::StateSignal;
use hyperdeck_core::traits::AudioSnapshot;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::ffi::c_void;
use std::process::Command;
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::Notify;

const GLOBAL: u32 = 0x676c_6f62; // 'glob'
const OUTPUT: u32 = 0x6f75_7470; // 'outp'
const INPUT: u32 = 0x696e_7074; // 'inpt'
const DEFAULT_OUTPUT: u32 = 0x644f_7574; // 'dOut'
const DEFAULT_SYSTEM_OUTPUT: u32 = 0x734f_7574; // 'sOut'
const DEFAULT_INPUT: u32 = 0x6449_6e20; // 'dIn '
const DEVICES: u32 = 0x6465_7623; // 'dev#'
const STREAMS: u32 = 0x7374_6d23; // 'stm#'
const DEVICE_UID: u32 = 0x7569_6420; // 'uid '
const NAME: u32 = 0x6c6e_616d; // 'lnam'
const VOLUME: u32 = 0x766f_6c6d; // 'volm'
const MUTE: u32 = 0x6d75_7465; // 'mute'
const VIRTUAL_MAIN: u32 = 0x766d_7663; // 'vmvc'
const AUDIO_SYSTEM_OBJECT: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
    pub is_input: bool,
    pub volume: i32,
    pub muted: bool,
    pub can_control: bool,
}

const MAX_AGE_MS: u128 = 900;
const SLOW_READ_MAX_AGE_MS: u128 = 10_000;
const FAILED_READ_CAP_MS: u128 = 300_000;

static DDC_ROW_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\[(\d+)\] (.+?) \(").unwrap());

#[derive(Default)]
struct AudioInner {
    last_output: Option<u32>,
    failures: u32,
    at_ms: i64,
    gen_id: u64,
    seq: u64,
    written: u64,
    refreshing_gen: Option<u64>,
    cached: Option<AudioSnapshot>,
}

#[derive(Default)]
struct DisplayDdcCache {
    device: u32,
    name: String,
    index: Option<i32>,
    at_ms: i64,
}

static DISPLAY_CACHE: LazyLock<Mutex<DisplayDdcCache>> =
    LazyLock::new(|| Mutex::new(DisplayDdcCache::default()));

static LISTENER_NOTIFY: OnceLock<Arc<Notify>> = OnceLock::new();

extern "C" fn coreaudio_listener_cb(
    _object_id: u32,
    _num_addresses: u32,
    _addresses: *const AudioObjectPropertyAddress,
    _client_data: *mut c_void,
) -> i32 {
    if let Some(n) = LISTENER_NOTIFY.get() {
        n.notify_one();
    }
    0
}

pub struct AudioControl {
    state_signal: StateSignal,
    inner: Mutex<AudioInner>,
    control_gate: Mutex<()>,
    listener_notify: Arc<Notify>,
    watched_device: AtomicU32,
    last_event_ms: AtomicI64,
}

impl AudioControl {
    pub fn new(state_signal: StateSignal) -> Arc<Self> {
        let notify = LISTENER_NOTIFY
            .get_or_init(|| Arc::new(Notify::new()))
            .clone();
        Arc::new(Self {
            state_signal,
            inner: Mutex::new(AudioInner::default()),
            control_gate: Mutex::new(()),
            listener_notify: notify,
            watched_device: AtomicU32::new(0),
            last_event_ms: AtomicI64::new(0),
        })
    }

    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        // Initial read + register CoreAudio hardware property listeners
        let initial_dev = read_selected_output().map(|o| o.id).unwrap_or(0);
        let init_snap = read_audio_native_or_slow();
        {
            let mut st = self.inner.lock().unwrap();
            st.last_output = (initial_dev != 0).then_some(initial_dev);
            st.cached = init_snap;
            st.at_ms = hyperdeck_core::paths::now_unix_ms();
        }
        unsafe {
            let addr = AudioObjectPropertyAddress {
                selector: DEFAULT_OUTPUT,
                scope: GLOBAL,
                element: 0,
            };
            AudioObjectAddPropertyListener(
                AUDIO_SYSTEM_OBJECT,
                &addr,
                coreaudio_listener_cb,
                std::ptr::null_mut(),
            );
        }
        self.rebind_device_listeners(initial_dev);

        tokio::spawn(async move {
            loop {
                self.listener_notify.notified().await;
                // Coalesce bursty HAL notifications slightly
                tokio::time::sleep(Duration::from_millis(15)).await;
                let now_dev = read_selected_output().map(|o| o.id).unwrap_or(0);
                let prev_dev = self.watched_device.load(Ordering::Acquire);
                if now_dev != prev_dev {
                    self.rebind_device_listeners(now_dev);
                }
                let snap = tokio::task::spawn_blocking(read_audio_native_or_slow)
                    .await
                    .ok()
                    .flatten();
                let changed = {
                    let mut st = self.inner.lock().unwrap();
                    let changed = st.cached.as_ref().zip(snap.as_ref()).is_some_and(|(a, b)| {
                        a.volume != b.volume || a.muted != b.muted || a.can_control != b.can_control
                    }) || st.cached.is_none() != snap.is_none();
                    st.last_output = (now_dev != 0).then_some(now_dev);
                    st.cached = snap;
                    st.at_ms = hyperdeck_core::paths::now_unix_ms();
                    st.gen_id = st.gen_id.wrapping_add(1);
                    changed
                };
                self.last_event_ms
                    .store(hyperdeck_core::paths::now_unix_ms(), Ordering::Release);
                if changed {
                    self.state_signal.poke();
                }
            }
        })
    }

    fn rebind_device_listeners(&self, new_dev: u32) {
        let old = self.watched_device.swap(new_dev, Ordering::AcqRel);
        let addrs = [
            AudioObjectPropertyAddress {
                selector: VIRTUAL_MAIN,
                scope: OUTPUT,
                element: 0,
            },
            AudioObjectPropertyAddress {
                selector: VOLUME,
                scope: OUTPUT,
                element: 0,
            },
            AudioObjectPropertyAddress {
                selector: VOLUME,
                scope: OUTPUT,
                element: 1,
            },
            AudioObjectPropertyAddress {
                selector: VOLUME,
                scope: OUTPUT,
                element: 2,
            },
            AudioObjectPropertyAddress {
                selector: MUTE,
                scope: OUTPUT,
                element: 0,
            },
        ];
        if old != 0 {
            for addr in &addrs {
                unsafe {
                    AudioObjectRemovePropertyListener(
                        old,
                        addr,
                        coreaudio_listener_cb,
                        std::ptr::null_mut(),
                    );
                }
            }
        }
        if new_dev != 0 {
            for addr in &addrs {
                unsafe {
                    AudioObjectAddPropertyListener(
                        new_dev,
                        addr,
                        coreaudio_listener_cb,
                        std::ptr::null_mut(),
                    );
                }
            }
        }
    }

    pub fn snapshot(&self) -> Option<AudioSnapshot> {
        let output = read_selected_output().map(|o| o.id);
        let now_ms = hyperdeck_core::paths::now_unix_ms();
        let (cached, start_ticket, start_gen) = {
            let mut st = self.inner.lock().unwrap();
            if output != st.last_output {
                st.last_output = output;
                st.failures = 0;
                st.at_ms = 0;
                st.gen_id = st.gen_id.wrapping_add(1);
                if let Some(id) = output {
                    self.rebind_device_listeners(id);
                }
            }
            let cached = st.cached.clone();
            let gen_id = st.gen_id;
            // CoreAudio property listener keeps controllable outputs hot without 900ms re-reads
            // once cached; only poll when cache is empty/invalidated or uncontrollable output.
            let max_age_ms = if cached.as_ref().is_some_and(|c| c.can_control) {
                if self.watched_device.load(Ordering::Acquire) != 0 {
                    5_000
                } else {
                    MAX_AGE_MS as i64
                }
            } else if cached.is_none() {
                failed_read_max_age_ms(st.failures) as i64
            } else {
                SLOW_READ_MAX_AGE_MS as i64
            };
            let due = st.at_ms == 0 || (now_ms - st.at_ms) >= max_age_ms;
            if due && st.refreshing_gen != Some(gen_id) {
                st.refreshing_gen = Some(gen_id);
                st.seq = st.seq.wrapping_add(1);
                (cached, Some(st.seq), Some(gen_id))
            } else {
                (cached, None, None)
            }
        };

        if let (Some(ticket), Some(gen_id)) = (start_ticket, start_gen) {
            let s = if output.is_some_and(can_control_device) {
                read_audio_fast()
            } else {
                read_audio_native_or_slow()
            };
            self.store(ticket, gen_id, s);
            let mut st = self.inner.lock().unwrap();
            if st.refreshing_gen == Some(gen_id) {
                st.refreshing_gen = None;
            }
            return st.cached.clone();
        }

        cached
    }

    pub fn current(&self) -> Option<AudioSnapshot> {
        let now_ms = hyperdeck_core::paths::now_unix_ms();
        {
            let st = self.inner.lock().unwrap();
            if st.at_ms != 0 && (now_ms - st.at_ms) < MAX_AGE_MS as i64 {
                return st.cached.clone();
            }
        }
        let (ticket, gen_id) = {
            let mut st = self.inner.lock().unwrap();
            st.seq = st.seq.wrapping_add(1);
            (st.seq, st.gen_id)
        };
        let s = read_audio_native_or_slow();
        self.store(ticket, gen_id, s.clone());
        s
    }

    fn store(&self, ticket: u64, gen_id: u64, s: Option<AudioSnapshot>) {
        let changed = {
            let mut st = self.inner.lock().unwrap();
            if st.gen_id != gen_id || ticket <= st.written {
                return;
            }
            let changed = st.cached.as_ref().zip(s.as_ref()).is_some_and(|(a, b)| {
                a.volume != b.volume || a.muted != b.muted
            });
            st.written = ticket;
            st.failures = if s.is_none() { st.failures + 1 } else { 0 };
            st.cached = s;
            st.at_ms = hyperdeck_core::paths::now_unix_ms();
            changed
        };
        if changed {
            self.state_signal.poke();
        }
    }

    fn can_control_now(&self) -> bool {
        {
            let st = self.inner.lock().unwrap();
            if st.cached.as_ref().is_some_and(|c| c.can_control) {
                return true;
            }
        }
        self.current().is_some_and(|c| c.can_control)
    }

    fn known_reading(&self) -> Option<AudioSnapshot> {
        let st = self.inner.lock().unwrap();
        if st.at_ms != 0 {
            st.cached.clone()
        } else {
            None
        }
    }

    fn remember(&self, snap: AudioSnapshot) {
        let mut st = self.inner.lock().unwrap();
        st.cached = Some(snap);
        st.at_ms = hyperdeck_core::paths::now_unix_ms();
        st.gen_id = st.gen_id.wrapping_add(1);
    }

    fn invalidate(&self) {
        let mut st = self.inner.lock().unwrap();
        st.at_ms = 0;
        st.gen_id = st.gen_id.wrapping_add(1);
    }

    pub fn set_volume(&self, level: i32) -> bool {
        if !self.can_control_now() {
            return false;
        }
        let level = level.clamp(0, 100);
        let _gate = self.control_gate.lock().unwrap();
        let reached = set_volume_on_macos(level);
        if let Some(now) = reached {
            self.remember(AudioSnapshot {
                volume: now,
                muted: false,
                can_control: true,
            });
            self.state_signal.poke();
            true
        } else {
            self.invalidate();
            false
        }
    }

    pub fn step(&self, delta: i32) -> bool {
        let Some(cur) = self.current() else {
            return false;
        };
        self.set_volume(cur.volume + delta)
    }

    pub fn toggle_mute(&self) -> bool {
        if !self.current().is_some_and(|c| c.can_control) {
            return false;
        }
        let _gate = self.control_gate.lock().unwrap();
        let before = self.known_reading();
        let ok = toggle_mute_on_macos();
        {
            let mut st = self.inner.lock().unwrap();
            if ok {
                if let (Some(b), Some(cur)) = (&before, &st.cached) {
                    if st.at_ms != 0 && cur.volume == b.volume && cur.muted == b.muted {
                        st.cached = Some(AudioSnapshot {
                            volume: b.volume,
                            muted: !b.muted,
                            can_control: b.can_control,
                        });
                        st.at_ms = hyperdeck_core::paths::now_unix_ms();
                        st.gen_id = st.gen_id.wrapping_add(1);
                    } else {
                        st.at_ms = 0;
                        st.gen_id = st.gen_id.wrapping_add(1);
                    }
                } else {
                    st.at_ms = 0;
                    st.gen_id = st.gen_id.wrapping_add(1);
                }
            } else {
                st.at_ms = 0;
                st.gen_id = st.gen_id.wrapping_add(1);
            }
        }
        if ok {
            self.state_signal.poke();
        }
        ok
    }

    pub fn set_muted(&self, muted: bool) -> bool {
        let Some(cur) = self.current() else {
            return false;
        };
        if !cur.can_control {
            return false;
        }
        if cur.muted == muted {
            return true;
        }
        self.toggle_mute()
    }

    pub fn mic_muted() -> Option<bool> {
        let dev = ca_u32(AUDIO_SYSTEM_OBJECT, DEFAULT_INPUT, GLOBAL, 0)?;
        if dev == 0 {
            return None;
        }
        ca_u32(dev, MUTE, INPUT, 0)
            .or_else(|| ca_u32(dev, MUTE, INPUT, 1))
            .map(|m| m != 0)
    }

    pub fn set_mic_muted(muted: bool) -> bool {
        let Some(dev) = ca_u32(AUDIO_SYSTEM_OBJECT, DEFAULT_INPUT, GLOBAL, 0) else {
            return false;
        };
        if dev == 0 {
            return false;
        }
        let val = if muted { 1u32 } else { 0u32 };
        let ok = ca_write_scope_u32(dev, MUTE, INPUT, 0, val)
            || ca_write_scope_u32(dev, MUTE, INPUT, 1, val);
        if ok {
            return true;
        }
        let script = format!("set volume input volume {}", if muted { 0 } else { 100 });
        run_cmd_quick("osascript", &["-e", &script]).is_some()
    }

    pub fn refresh_after_switch(&self) {
        let now_dev = read_selected_output().map(|o| o.id).unwrap_or(0);
        let prev_dev = self.watched_device.load(Ordering::Acquire);
        if now_dev != prev_dev {
            self.rebind_device_listeners(now_dev);
        }
        self.invalidate();
        let _ = self.snapshot();
        self.state_signal.poke();
    }

    pub fn set_device_state(
        &self,
        id_or_uid: &str,
        is_input_hint: Option<bool>,
        volume: Option<i32>,
        muted: Option<bool>,
    ) -> bool {
        let (prefix_dir, raw_id) = parse_prefixed_device_id(id_or_uid);
        let dir_hint = is_input_hint.or(prefix_dir);
        let devs = all_audio_devices();
        let matches = |d: u32, scope: u32| -> bool {
            has_streams(d, scope)
                && (d.to_string() == raw_id || device_uid(d).as_deref() == Some(raw_id))
        };
        let (dev, scope) = match dir_hint {
            Some(true) => match devs.into_iter().find(|&d| matches(d, INPUT)) {
                Some(d) => (d, INPUT),
                None => return false,
            },
            Some(false) => match devs.into_iter().find(|&d| matches(d, OUTPUT)) {
                Some(d) => (d, OUTPUT),
                None => return false,
            },
            None => {
                if let Some(d) = devs.iter().copied().find(|&d| matches(d, OUTPUT)) {
                    (d, OUTPUT)
                } else if let Some(d) = devs.into_iter().find(|&d| matches(d, INPUT)) {
                    (d, INPUT)
                } else {
                    return false;
                }
            }
        };

        let def_out = ca_u32(AUDIO_SYSTEM_OBJECT, DEFAULT_OUTPUT, GLOBAL, 0).unwrap_or(0);
        let def_in = ca_u32(AUDIO_SYSTEM_OBJECT, DEFAULT_INPUT, GLOBAL, 0).unwrap_or(0);
        let mut ok = true;
        if let Some(v) = volume {
            let clamped = v.clamp(0, 100);
            if scope == OUTPUT && dev == def_out {
                ok &= self.set_volume(clamped);
            } else {
                ok &= write_scope_volume(dev, scope, clamped);
            }
        }
        if let Some(m) = muted {
            if scope == OUTPUT && dev == def_out {
                ok &= self.set_muted(m);
            } else if scope == INPUT && dev == def_in && !ca_writable_scope(dev, MUTE, INPUT, 0) && !ca_writable_scope(dev, MUTE, INPUT, 1) {
                ok &= Self::set_mic_muted(m);
            } else {
                ok &= write_scope_mute(dev, scope, m);
            }
        }
        if ok && scope == OUTPUT && dev == def_out {
            self.invalidate();
            let _ = self.snapshot();
            self.state_signal.poke();
        }
        ok
    }

    pub fn list_devices() -> Vec<AudioDeviceInfo> {
        let def_out = ca_u32(AUDIO_SYSTEM_OBJECT, DEFAULT_OUTPUT, GLOBAL, 0).unwrap_or(0);
        let def_in = ca_u32(AUDIO_SYSTEM_OBJECT, DEFAULT_INPUT, GLOBAL, 0).unwrap_or(0);
        let devs = all_audio_devices();
        let mut out = Vec::new();
        for dev in devs {
            let name = device_name(dev).unwrap_or_else(|| format!("Device {}", dev));
            let uid = device_uid(dev).unwrap_or_else(|| dev.to_string());
            if has_streams(dev, OUTPUT) {
                let (vol, muted, can_ctrl) = read_scope_audio_state(dev, OUTPUT);
                out.push(AudioDeviceInfo {
                    id: uid.clone(),
                    name: name.clone(),
                    is_default: dev == def_out,
                    is_input: false,
                    volume: vol,
                    muted,
                    can_control: can_ctrl,
                });
            }
            if has_streams(dev, INPUT) {
                let (vol, muted, can_ctrl) = read_scope_audio_state(dev, INPUT);
                out.push(AudioDeviceInfo {
                    id: uid,
                    name,
                    is_default: dev == def_in,
                    is_input: true,
                    volume: vol,
                    muted,
                    can_control: can_ctrl || dev == def_in,
                });
            }
        }
        out
    }

    pub fn set_default_device(id_or_uid: &str, is_input: bool) -> bool {
        let (prefix_dir, raw_id) = parse_prefixed_device_id(id_or_uid);
        let effective_input = prefix_dir.unwrap_or(is_input);
        let scope = if effective_input { INPUT } else { OUTPUT };
        let devs = all_audio_devices();
        let candidates: Vec<(u32, String, bool)> = devs
            .into_iter()
            .map(|d| {
                let uid = device_uid(d).unwrap_or_else(|| d.to_string());
                (d, uid, has_streams(d, scope))
            })
            .collect();
        let Some(mut dev) = find_device_match(&candidates, raw_id) else {
            return false;
        };
        let old_out = ca_u32(AUDIO_SYSTEM_OBJECT, DEFAULT_OUTPUT, GLOBAL, 0);
        let old_sys = ca_u32(AUDIO_SYSTEM_OBJECT, DEFAULT_SYSTEM_OUTPUT, GLOBAL, 0);
        let selector = if effective_input { DEFAULT_INPUT } else { DEFAULT_OUTPUT };
        let addr = AudioObjectPropertyAddress {
            selector,
            scope: GLOBAL,
            element: 0,
        };
        let ok = unsafe {
            AudioObjectSetPropertyData(
                AUDIO_SYSTEM_OBJECT,
                &addr,
                0,
                std::ptr::null(),
                4,
                (&mut dev as *mut u32).cast::<c_void>(),
            ) == 0
        };
        if ok && !effective_input && old_out.is_some() && old_out == old_sys {
            let mut sys_dev = dev;
            let sys_addr = AudioObjectPropertyAddress {
                selector: DEFAULT_SYSTEM_OUTPUT,
                scope: GLOBAL,
                element: 0,
            };
            unsafe {
                AudioObjectSetPropertyData(
                    AUDIO_SYSTEM_OBJECT,
                    &sys_addr,
                    0,
                    std::ptr::null(),
                    4,
                    (&mut sys_dev as *mut u32).cast::<c_void>(),
                );
            }
        }
        ok
    }
}

pub fn parse_prefixed_device_id(id_or_uid: &str) -> (Option<bool>, &str) {
    if let Some(rest) = id_or_uid.strip_prefix("in:") {
        (Some(true), rest)
    } else if let Some(rest) = id_or_uid.strip_prefix("out:") {
        (Some(false), rest)
    } else {
        (None, id_or_uid)
    }
}

pub fn find_device_match(candidates: &[(u32, String, bool)], id_or_uid: &str) -> Option<u32> {
    let trimmed = id_or_uid.trim();
    if trimmed.is_empty() {
        return None;
    }
    candidates
        .iter()
        .find(|(d, uid, has_dir)| *has_dir && (uid == trimmed || d.to_string() == trimmed))
        .map(|(d, _, _)| *d)
}

fn ca_writable_scope(device: u32, selector: u32, scope: u32, element: u32) -> bool {
    let addr = AudioObjectPropertyAddress {
        selector,
        scope,
        element,
    };
    let mut settable = 0u8;
    unsafe { AudioObjectIsPropertySettable(device, &addr, &mut settable) == 0 && settable != 0 }
}

fn ca_write_scope_f32(device: u32, selector: u32, scope: u32, element: u32, mut val: f32) -> bool {
    let addr = AudioObjectPropertyAddress {
        selector,
        scope,
        element,
    };
    unsafe {
        AudioObjectSetPropertyData(
            device,
            &addr,
            0,
            std::ptr::null(),
            4,
            (&mut val as *mut f32).cast::<c_void>(),
        ) == 0
    }
}

fn read_scope_audio_state(dev: u32, scope: u32) -> (i32, bool, bool) {
    let mut scalar = ca_f32(dev, VIRTUAL_MAIN, scope, 0).or_else(|| ca_f32(dev, VOLUME, scope, 0));
    if scalar.is_none() {
        let ch: Vec<f32> = [ca_f32(dev, VOLUME, scope, 1), ca_f32(dev, VOLUME, scope, 2)]
            .into_iter()
            .flatten()
            .collect();
        if !ch.is_empty() {
            scalar = Some(ch.iter().sum::<f32>() / ch.len() as f32);
        }
    }
    let volume = scalar
        .map(|s| (s.clamp(0.0, 1.0) * 100.0).round() as i32)
        .unwrap_or(if scope == INPUT { 100 } else { 50 });
    let muted = ca_u32(dev, MUTE, scope, 0)
        .or_else(|| ca_u32(dev, MUTE, scope, 1))
        .map(|m| m != 0)
        .unwrap_or(false);
    let can_vol = ca_writable_scope(dev, VIRTUAL_MAIN, scope, 0)
        || ca_writable_scope(dev, VOLUME, scope, 0)
        || ca_writable_scope(dev, VOLUME, scope, 1)
        || ca_writable_scope(dev, VOLUME, scope, 2);
    let can_mute = ca_writable_scope(dev, MUTE, scope, 0) || ca_writable_scope(dev, MUTE, scope, 1);
    (volume, muted, can_vol || can_mute)
}

fn write_scope_volume(dev: u32, scope: u32, level: i32) -> bool {
    let val = level.clamp(0, 100) as f32 / 100.0;
    if ca_write_scope_f32(dev, VIRTUAL_MAIN, scope, 0, val)
        || ca_write_scope_f32(dev, VOLUME, scope, 0, val)
    {
        return true;
    }
    let c1 = ca_f32(dev, VOLUME, scope, 1);
    let c2 = ca_f32(dev, VOLUME, scope, 2);
    let present: Vec<f32> = [c1, c2].into_iter().flatten().collect();
    if present.is_empty() {
        return false;
    }
    let targets = scale_channels(&present, val);
    let mut idx = 0usize;
    let mut all_ok = true;
    for ch in [c1.map(|_| 1u32), c2.map(|_| 2u32)].into_iter().flatten() {
        if !ca_write_scope_f32(dev, VOLUME, scope, ch, targets[idx]) {
            all_ok = false;
        }
        idx += 1;
    }
    all_ok
}

fn write_scope_mute(dev: u32, scope: u32, muted: bool) -> bool {
    let val = if muted { 1u32 } else { 0u32 };
    ca_write_scope_u32(dev, MUTE, scope, 0, val) || ca_write_scope_u32(dev, MUTE, scope, 1, val)
}

fn ca_write_scope_u32(device: u32, selector: u32, scope: u32, element: u32, mut val: u32) -> bool {
    let addr = AudioObjectPropertyAddress {
        selector,
        scope,
        element,
    };
    unsafe {
        AudioObjectSetPropertyData(
            device,
            &addr,
            0,
            std::ptr::null(),
            4,
            (&mut val as *mut u32).cast::<c_void>(),
        ) == 0
    }
}

pub fn default_output_device() -> Option<(u32, String, String)> {
    let dev = read_selected_output()?.id;
    let name = device_name(dev).unwrap_or_else(|| format!("Device {}", dev));
    let uid = device_uid(dev).unwrap_or_else(|| dev.to_string());
    Some((dev, uid, name))
}

pub fn list_virtual_or_output_devices() -> Vec<(u32, String, String)> {
    let mut out = Vec::new();
    for dev in all_audio_devices() {
        if has_streams(dev, OUTPUT) {
            let name = device_name(dev).unwrap_or_else(|| format!("Device {}", dev));
            let uid = device_uid(dev).unwrap_or_else(|| dev.to_string());
            out.push((dev, uid, name));
        }
    }
    out
}

fn all_audio_devices() -> Vec<u32> {
    let addr = AudioObjectPropertyAddress {
        selector: DEVICES,
        scope: GLOBAL,
        element: 0,
    };
    let mut size = 0u32;
    if unsafe {
        AudioObjectGetPropertyDataSize(AUDIO_SYSTEM_OBJECT, &addr, 0, std::ptr::null(), &mut size)
    } != 0
        || size < 4
    {
        return Vec::new();
    }
    let count = (size as usize) / 4;
    let mut devs = vec![0u32; count];
    if unsafe {
        AudioObjectGetPropertyData(
            AUDIO_SYSTEM_OBJECT,
            &addr,
            0,
            std::ptr::null(),
            &mut size,
            devs.as_mut_ptr().cast::<c_void>(),
        )
    } != 0
    {
        return Vec::new();
    }
    devs
}

fn has_streams(device: u32, scope: u32) -> bool {
    let addr = AudioObjectPropertyAddress {
        selector: STREAMS,
        scope,
        element: 0,
    };
    let mut size = 0u32;
    unsafe {
        AudioObjectGetPropertyDataSize(device, &addr, 0, std::ptr::null(), &mut size) == 0
            && size >= 4
    }
}

fn device_uid(device: u32) -> Option<String> {
    let addr = AudioObjectPropertyAddress {
        selector: DEVICE_UID,
        scope: GLOBAL,
        element: 0,
    };
    let mut cf_ptr: *const c_void = std::ptr::null();
    let mut size = std::mem::size_of::<*const c_void>() as u32;
    if unsafe {
        AudioObjectGetPropertyData(
            device,
            &addr,
            0,
            std::ptr::null(),
            &mut size,
            (&mut cf_ptr as *mut *const c_void).cast::<c_void>(),
        )
    } != 0
        || cf_ptr.is_null()
    {
        return None;
    }
    let s = unsafe { cfstring_to_string(cf_ptr) };
    unsafe { CFRelease(cf_ptr) };
    s
}

pub fn failed_read_max_age_ms(failures: u32) -> u128 {
    let shift = failures.saturating_sub(1).min(16);
    (SLOW_READ_MAX_AGE_MS << shift).min(FAILED_READ_CAP_MS)
}

#[derive(Debug)]
struct SelectedOutput {
    id: u32,
    name: String,
    volume: Option<i32>,
    muted: Option<bool>,
}

fn ca_u32(id: u32, selector: u32, scope: u32, element: u32) -> Option<u32> {
    let addr = AudioObjectPropertyAddress {
        selector,
        scope,
        element,
    };
    let mut val = 0u32;
    let mut size = 4u32;
    if unsafe {
        AudioObjectGetPropertyData(
            id,
            &addr,
            0,
            std::ptr::null(),
            &mut size,
            (&mut val as *mut u32).cast::<c_void>(),
        )
    } == 0
    {
        Some(val)
    } else {
        None
    }
}

fn ca_f32(id: u32, selector: u32, scope: u32, element: u32) -> Option<f32> {
    let addr = AudioObjectPropertyAddress {
        selector,
        scope,
        element,
    };
    let mut val = 0f32;
    let mut size = 4u32;
    if unsafe {
        AudioObjectGetPropertyData(
            id,
            &addr,
            0,
            std::ptr::null(),
            &mut size,
            (&mut val as *mut f32).cast::<c_void>(),
        )
    } == 0
        && val.is_finite()
    {
        Some(val)
    } else {
        None
    }
}

fn ca_write_f32(device: u32, selector: u32, element: u32, mut val: f32) -> bool {
    let addr = AudioObjectPropertyAddress {
        selector,
        scope: OUTPUT,
        element,
    };
    unsafe {
        AudioObjectSetPropertyData(
            device,
            &addr,
            0,
            std::ptr::null(),
            4,
            (&mut val as *mut f32).cast::<c_void>(),
        ) == 0
    }
}

fn ca_write_u32(device: u32, selector: u32, element: u32, mut val: u32) -> bool {
    let addr = AudioObjectPropertyAddress {
        selector,
        scope: OUTPUT,
        element,
    };
    unsafe {
        AudioObjectSetPropertyData(
            device,
            &addr,
            0,
            std::ptr::null(),
            4,
            (&mut val as *mut u32).cast::<c_void>(),
        ) == 0
    }
}

fn ca_exists(device: u32, selector: u32, element: u32) -> bool {
    let addr = AudioObjectPropertyAddress {
        selector,
        scope: OUTPUT,
        element,
    };
    unsafe { AudioObjectHasProperty(device, &addr) != 0 }
}

fn ca_writable(device: u32, selector: u32, element: u32) -> bool {
    let addr = AudioObjectPropertyAddress {
        selector,
        scope: OUTPUT,
        element,
    };
    let mut settable = 0u8;
    unsafe { AudioObjectIsPropertySettable(device, &addr, &mut settable) == 0 && settable != 0 }
}

fn can_control_device(device: u32) -> bool {
    (ca_writable(device, VIRTUAL_MAIN, 0)
        || ca_writable(device, VOLUME, 0)
        || ca_writable(device, VOLUME, 1)
        || ca_writable(device, VOLUME, 2))
        && ca_writable(device, MUTE, 0)
}

fn device_name(device: u32) -> Option<String> {
    let addr = AudioObjectPropertyAddress {
        selector: NAME,
        scope: GLOBAL,
        element: 0,
    };
    let mut cf_ptr: *const c_void = std::ptr::null();
    let mut size = std::mem::size_of::<*const c_void>() as u32;
    if unsafe {
        AudioObjectGetPropertyData(
            device,
            &addr,
            0,
            std::ptr::null(),
            &mut size,
            (&mut cf_ptr as *mut *const c_void).cast::<c_void>(),
        )
    } != 0
        || cf_ptr.is_null()
    {
        return None;
    }
    let s = unsafe { cfstring_to_string(cf_ptr) };
    unsafe { CFRelease(cf_ptr) };
    s
}

fn read_selected_output() -> Option<SelectedOutput> {
    let dev = ca_u32(AUDIO_SYSTEM_OBJECT, DEFAULT_OUTPUT, GLOBAL, 0)?;
    if dev == 0 {
        return None;
    }
    let mut scalar = ca_f32(dev, VIRTUAL_MAIN, OUTPUT, 0).or_else(|| ca_f32(dev, VOLUME, OUTPUT, 0));
    if scalar.is_none() {
        let ch: Vec<f32> = [ca_f32(dev, VOLUME, OUTPUT, 1), ca_f32(dev, VOLUME, OUTPUT, 2)]
            .into_iter()
            .flatten()
            .collect();
        if !ch.is_empty() {
            scalar = Some(ch.iter().sum::<f32>() / ch.len() as f32);
        }
    }
    let muted = ca_u32(dev, MUTE, OUTPUT, 0).map(|m| m != 0);
    Some(SelectedOutput {
        id: dev,
        name: device_name(dev).unwrap_or_default(),
        volume: scalar.map(|s| (s.clamp(0.0, 1.0) * 100.0).round() as i32),
        muted,
    })
}

pub fn scale_channels(current: &[f32], target: f32) -> Vec<f32> {
    if current.is_empty() {
        return Vec::new();
    }
    let avg = current.iter().sum::<f32>() / current.len() as f32;
    if avg <= 0.0 {
        return vec![target; current.len()];
    }
    let factor = target / avg;
    let mut levels: Vec<f32> = current.iter().map(|&c| (c * factor).clamp(0.0, 1.0)).collect();
    for _ in 0..levels.len() {
        let sum: f32 = levels.iter().sum();
        let missing = target * levels.len() as f32 - sum;
        let open = levels.iter().filter(|&&l| l < 1.0).count();
        if missing <= 1e-6 || open == 0 {
            break;
        }
        let add = missing / open as f32;
        for l in &mut levels {
            if *l < 1.0 {
                *l = (*l + add).min(1.0);
            }
        }
    }
    levels
}

pub fn effective_level(written: &[f32]) -> i32 {
    if written.is_empty() {
        return 0;
    }
    let avg = written.iter().sum::<f32>() / written.len() as f32;
    (avg.clamp(0.0, 1.0) * 100.0).round() as i32
}

fn set_volume_native(level: i32) -> Option<i32> {
    let dev = ca_u32(AUDIO_SYSTEM_OBJECT, DEFAULT_OUTPUT, GLOBAL, 0)?;
    if dev == 0 {
        return None;
    }
    let clamped = level.clamp(0, 100);
    let val = clamped as f32 / 100.0;
    let mut ok = ca_write_f32(dev, VIRTUAL_MAIN, 0, val) || ca_write_f32(dev, VOLUME, 0, val);
    let mut reached = clamped;
    if !ok {
        let c1 = ca_f32(dev, VOLUME, OUTPUT, 1);
        let c2 = ca_f32(dev, VOLUME, OUTPUT, 2);
        let present: Vec<f32> = [c1, c2].into_iter().flatten().collect();
        if !present.is_empty() {
            let targets = scale_channels(&present, val);
            let mut idx = 0usize;
            let mut all_ok = true;
            for ch in [c1.map(|_| 1u32), c2.map(|_| 2u32)].into_iter().flatten() {
                if !ca_write_f32(dev, VOLUME, ch, targets[idx]) {
                    all_ok = false;
                }
                idx += 1;
            }
            ok = all_ok;
            reached = effective_level(&targets);
        }
    }
    if ok {
        let mute_ok = match ca_u32(dev, MUTE, OUTPUT, 0) {
            Some(m) => m == 0 || ca_write_u32(dev, MUTE, 0, 0),
            None => !ca_exists(dev, MUTE, 0),
        };
        if mute_ok {
            return Some(reached);
        }
    }
    None
}

fn set_volume_on_macos(level: i32) -> Option<i32> {
    if let Some(reached) = set_volume_native(level) {
        return Some(reached);
    }
    let script = format!("set volume output volume {} without output muted", level.clamp(0, 100));
    run_cmd_quick("osascript", &["-e", &script]).map(|_| level.clamp(0, 100))
}

fn toggle_mute_native() -> bool {
    let Some(dev) = ca_u32(AUDIO_SYSTEM_OBJECT, DEFAULT_OUTPUT, GLOBAL, 0) else {
        return false;
    };
    if dev == 0 {
        return false;
    }
    let Some(muted) = ca_u32(dev, MUTE, OUTPUT, 0) else {
        return false;
    };
    ca_write_u32(dev, MUTE, 0, if muted == 0 { 1 } else { 0 })
}

fn toggle_mute_on_macos() -> bool {
    if toggle_mute_native() {
        return true;
    }
    run_cmd_quick(
        "osascript",
        &[
            "-e",
            "set volume output muted (not (output muted of (get volume settings)))",
        ],
    )
    .is_some()
}

fn read_audio_fast() -> Option<AudioSnapshot> {
    let out = read_selected_output()?;
    let vol = out.volume?;
    let muted = out.muted?;
    if can_control_device(out.id) {
        Some(AudioSnapshot {
            volume: vol,
            muted,
            can_control: true,
        })
    } else {
        None
    }
}

fn read_audio_native_or_slow() -> Option<AudioSnapshot> {
    if let Some(fast) = read_audio_fast() {
        return Some(fast);
    }
    let output = read_selected_output();
    if let Some(s) = run_cmd_quick(
        "osascript",
        &[
            "-e",
            "set v to get volume settings\nreturn ((output volume of v) as string) & \",\" & ((output muted of v) as string)",
        ],
    ) {
        let parts: Vec<&str> = s.trim().split(',').collect();
        if parts.len() == 2 {
            if let (Ok(vol), Ok(muted)) = (parts[0].parse::<i32>(), parts[1].parse::<bool>()) {
                return Some(AudioSnapshot {
                    volume: vol,
                    muted,
                    can_control: output.as_ref().is_some_and(|o| can_control_device(o.id)),
                });
            }
        }
    }
    let out = output?;
    let level = out
        .volume
        .or_else(|| display_ddc_volume(out.id, &out.name));
    level.map(|v| AudioSnapshot {
        volume: v,
        muted: out.muted.unwrap_or(false),
        can_control: false,
    })
}

fn display_ddc_volume(device: u32, name: &str) -> Option<i32> {
    if name.trim().is_empty() {
        return None;
    }
    let now = hyperdeck_core::paths::now_unix_ms();
    let idx = {
        let mut cache = DISPLAY_CACHE.lock().unwrap();
        if cache.device != device || cache.name != name || now - cache.at_ms > 30_000 {
            cache.device = device;
            cache.name = name.to_string();
            cache.at_ms = now;
            cache.index = None;
            if let Some(list) = run_cmd_quick("m1ddc", &["display", "list"]) {
                for line in list.lines() {
                    if let Some(cap) = DDC_ROW_RE.captures(line) {
                        if cap[2].trim().eq_ignore_ascii_case(name.trim()) {
                            cache.index = cap[1].parse::<i32>().ok();
                            break;
                        }
                    }
                }
            }
        }
        cache.index
    }?;
    let d_str = idx.to_string();
    let cur = run_cmd_quick("m1ddc", &["display", &d_str, "get", "volume"])?
        .trim()
        .parse::<f64>()
        .ok()?;
    let max = run_cmd_quick("m1ddc", &["display", &d_str, "max", "volume"])?
        .trim()
        .parse::<f64>()
        .ok()?;
    if max > 0.0 {
        Some(((cur / max).clamp(0.0, 1.0) * 100.0).round() as i32)
    } else {
        None
    }
}

fn run_cmd_quick(prog: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(prog).args(args).output().ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_channel_scaling_preserves_balance_and_clips_cleanly() {
        let scaled = scale_channels(&[0.2, 0.8], 0.7);
        assert_eq!(effective_level(&scaled), 70);
        assert!(scaled[0] < scaled[1]);

        let capped = scale_channels(&[0.2, 0.9], 0.9);
        assert!((capped[1] - 1.0).abs() < 1e-5);
        assert_eq!(effective_level(&capped), 90);

        assert_eq!(failed_read_max_age_ms(0), 10_000);
        assert_eq!(failed_read_max_age_ms(1), 10_000);
        assert_eq!(failed_read_max_age_ms(2), 20_000);
        assert_eq!(failed_read_max_age_ms(20), 300_000);
    }

    #[test]
    fn find_device_match_filters_by_stream_direction() {
        // Dual-device or shared-UID candidates: device 10 only has output, device 20 only has input.
        let out_candidates = vec![
            (10, "usb-headset".to_string(), true),
            (20, "usb-headset".to_string(), false),
        ];
        assert_eq!(find_device_match(&out_candidates, "usb-headset"), Some(10));

        let in_candidates = vec![
            (10, "usb-headset".to_string(), false),
            (20, "usb-headset".to_string(), true),
        ];
        assert_eq!(find_device_match(&in_candidates, "usb-headset"), Some(20));
        assert_eq!(find_device_match(&in_candidates, ""), None);
        assert_eq!(parse_prefixed_device_id("in:usb-headset"), (Some(true), "usb-headset"));
        assert_eq!(parse_prefixed_device_id("out:usb-headset"), (Some(false), "usb-headset"));
        assert_eq!(parse_prefixed_device_id("usb-headset"), (None, "usb-headset"));
    }
}

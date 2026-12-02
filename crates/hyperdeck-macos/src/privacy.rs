#![cfg(target_os = "macos")]

use crate::sys_ffi::{
    cfstring_to_string, proc_pidinfo, proc_pidpath, AudioObjectGetPropertyData,
    AudioObjectGetPropertyDataSize, AudioObjectPropertyAddress, CFRelease,
    CMIOObjectGetPropertyData, CMIOObjectGetPropertyDataSize, PROC_PIDPATHINFO_MAXSIZE,
    PROC_PIDTBSDINFO, PROC_PIDTBSDINFO_SIZE,
};
use hyperdeck_core::config::ConfigStore;
use hyperdeck_core::traits::PrivacySnapshot;
use serde_json::Value;
use std::collections::HashSet;
use std::ffi::{c_void, CStr};
use std::sync::{Arc, RwLock};
use std::time::Duration;

const GLOBAL: u32 = 0x676c_6f62; // 'glob'
const INPUT: u32 = 0x696e_7074; // 'inpt'
const OUTPUT: u32 = 0x6f75_7470; // 'outp'
const DEVICES: u32 = 0x6465_7623; // 'dev#'
const PROCESS_LIST: u32 = 0x7072_7323; // 'prs#'
const PROCESS_PID: u32 = 0x7070_6964; // 'ppid'
const PROCESS_BUNDLE_ID: u32 = 0x7062_6964; // 'pbid'
const PROCESS_RUNNING_INPUT: u32 = 0x7069_7269; // 'piri'
const RUNNING_SOMEWHERE: u32 = 0x676f_6e65; // 'gone'
const STREAM_CONFIG: u32 = 0x736c_6179; // 'slay'
const NAME: u32 = 0x6c6e_616d; // 'lnam'
const AUDIO_SYSTEM_OBJECT: u32 = 1;
const MEDIA_SYSTEM_OBJECT: u32 = 1;

#[derive(Clone)]
pub struct PrivacyMonitor {
    cfg: ConfigStore,
    snap: Arc<RwLock<Option<PrivacySnapshot>>>,
}

impl PrivacyMonitor {
    pub fn new(cfg: ConfigStore) -> Self {
        Self {
            cfg,
            snap: Arc::new(RwLock::new(None)),
        }
    }

    pub fn snapshot(&self) -> Option<PrivacySnapshot> {
        self.snap.read().unwrap().clone()
    }

    pub fn snapshot_value(&self) -> Option<Value> {
        self.snapshot()
            .and_then(|s| serde_json::to_value(s).ok())
    }

    pub fn wanted(cfg: &hyperdeck_core::config::AgentConfig) -> (bool, bool) {
        let mut mic = false;
        let mut camera = false;
        for w in cfg.widgets(true) {
            if w.widget_type != "onair" && w.widget_type != "meeting-status" {
                continue;
            }
            let src = w
                .opt_str("source")
                .filter(|s| !s.is_empty())
                .unwrap_or("both");
            mic |= src == "both" || src == "mic";
            camera |= src == "both" || src == "camera";
        }
        for r in &cfg.rules {
            if !r.enabled {
                continue;
            }
            mic |= r.when == "mic-in-use";
            camera |= r.when == "camera-in-use";
        }
        (mic, camera)
    }

    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut last_log: Option<String> = None;
            loop {
                let (want_mic, want_cam) = Self::wanted(&self.cfg.get_arc());
                if !want_mic && !want_cam {
                    *self.snap.write().unwrap() = None;
                    last_log = None;
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
                let (mic, cam) = tokio::task::spawn_blocking(read_mac_privacy)
                    .await
                    .unwrap_or_default();
                let snap = PrivacySnapshot {
                    mic: Some(!mic.is_empty()),
                    camera: Some(!cam.is_empty()),
                    mic_apps: mic.clone(),
                    camera_apps: cam.clone(),
                };
                *self.snap.write().unwrap() = Some(snap);
                let line = format!(
                    "mic: {}, camera: {}",
                    if mic.is_empty() {
                        "off".to_string()
                    } else {
                        mic.join(", ")
                    },
                    if cam.is_empty() {
                        "off".to_string()
                    } else {
                        cam.join(", ")
                    }
                );
                if last_log.as_ref().is_some_and(|prev| prev != &line) {
                    tracing::info!("{}", line);
                }
                last_log = Some(line);
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        })
    }
}

pub fn read_mac_privacy() -> (Vec<String>, Vec<String>) {
    (read_microphone(), read_camera())
}

fn read_microphone() -> Vec<String> {
    if let Some(apps) = capturing_processes() {
        return apps;
    }
    for id in audio_objects(AUDIO_SYSTEM_OBJECT, DEVICES) {
        if audio_u32(id, RUNNING_SOMEWHERE) == Some(1)
            && channels(id, INPUT) > 0
            && channels(id, OUTPUT) == 0
        {
            return vec!["microphone".to_string()];
        }
    }
    Vec::new()
}

fn capturing_processes() -> Option<Vec<String>> {
    let addr = AudioObjectPropertyAddress {
        selector: PROCESS_LIST,
        scope: GLOBAL,
        element: 0,
    };
    let mut size = 0u32;
    if unsafe { AudioObjectGetPropertyDataSize(AUDIO_SYSTEM_OBJECT, &addr, 0, std::ptr::null(), &mut size) }
        != 0
    {
        return None;
    }
    let self_pid = std::process::id() as i32;
    let mut apps = Vec::new();
    for id in audio_objects(AUDIO_SYSTEM_OBJECT, PROCESS_LIST) {
        if audio_u32(id, PROCESS_RUNNING_INPUT).unwrap_or(0) == 0 {
            continue;
        }
        let pid = audio_u32(id, PROCESS_PID).map(|p| p as i32);
        if pid == Some(self_pid) {
            continue;
        }
        let bundle = audio_cfstring(id, PROCESS_BUNDLE_ID);
        apps.push(app_name(pid, bundle.as_deref()));
    }
    Some(distinct_ignore_case(apps))
}

fn read_camera() -> Vec<String> {
    let addr = AudioObjectPropertyAddress {
        selector: DEVICES,
        scope: GLOBAL,
        element: 0,
    };
    let mut size = 0u32;
    if unsafe {
        CMIOObjectGetPropertyDataSize(MEDIA_SYSTEM_OBJECT, &addr, 0, std::ptr::null(), &mut size)
    } != 0
        || size < 4
    {
        return Vec::new();
    }
    let count = (size as usize) / 4;
    let mut ids = vec![0u32; count];
    let mut used = 0u32;
    if unsafe {
        CMIOObjectGetPropertyData(
            MEDIA_SYSTEM_OBJECT,
            &addr,
            0,
            std::ptr::null(),
            size,
            &mut used,
            ids.as_mut_ptr().cast::<c_void>(),
        )
    } != 0
    {
        return Vec::new();
    }
    let actual = (used.min(size) as usize) / 4;
    let mut cams = Vec::new();
    for &id in &ids[..actual] {
        if media_u32(id, RUNNING_SOMEWHERE).unwrap_or(0) > 0 {
            cams.push(media_cfstring(id, NAME).unwrap_or_else(|| "camera".to_string()));
        }
    }
    distinct_ignore_case(cams)
}

fn app_name(pid: Option<i32>, bundle_id: Option<&str>) -> String {
    if let Some(p) = pid.filter(|&p| p > 0) {
        if let Some(name) = process_name_for_pid(p) {
            return name;
        }
    }
    if let Some(bid) = bundle_id.filter(|s| !s.is_empty()) {
        if let Some((_, tail)) = bid.rsplit_once('.') {
            return tail.to_string();
        }
        return bid.to_string();
    }
    "microphone".to_string()
}

fn process_name_for_pid(pid: i32) -> Option<String> {
    let mut path_buf = [0u8; PROC_PIDPATHINFO_MAXSIZE as usize];
    let len = unsafe {
        proc_pidpath(
            pid,
            path_buf.as_mut_ptr().cast::<c_void>(),
            PROC_PIDPATHINFO_MAXSIZE,
        )
    };
    if len > 0 {
        if let Ok(path) = std::str::from_utf8(&path_buf[..len as usize]) {
            if let Some(name) = std::path::Path::new(path)
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|s| !s.is_empty())
            {
                return Some(name.to_string());
            }
        }
    }
    let mut bsd = [0u8; PROC_PIDTBSDINFO_SIZE as usize];
    let rc = unsafe {
        proc_pidinfo(
            pid,
            PROC_PIDTBSDINFO,
            0,
            bsd.as_mut_ptr().cast::<c_void>(),
            PROC_PIDTBSDINFO_SIZE,
        )
    };
    if rc == PROC_PIDTBSDINFO_SIZE {
        if let Ok(name) = CStr::from_bytes_until_nul(&bsd[64..96]) {
            let s = name.to_string_lossy().trim().to_string();
            if !s.is_empty() {
                return Some(s);
            }
        }
        if let Ok(comm) = CStr::from_bytes_until_nul(&bsd[48..64]) {
            let s = comm.to_string_lossy().trim().to_string();
            if !s.is_empty() {
                return Some(s);
            }
        }
    }
    None
}

fn distinct_ignore_case(items: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            continue;
        }
        if seen.insert(trimmed.to_ascii_lowercase()) {
            out.push(trimmed.to_string());
        }
    }
    out
}

fn audio_objects(owner: u32, selector: u32) -> Vec<u32> {
    let addr = AudioObjectPropertyAddress {
        selector,
        scope: GLOBAL,
        element: 0,
    };
    let mut size = 0u32;
    if unsafe { AudioObjectGetPropertyDataSize(owner, &addr, 0, std::ptr::null(), &mut size) } != 0
        || size < 4
    {
        return Vec::new();
    }
    let mut ids = vec![0u32; (size as usize) / 4];
    if unsafe {
        AudioObjectGetPropertyData(
            owner,
            &addr,
            0,
            std::ptr::null(),
            &mut size,
            ids.as_mut_ptr().cast::<c_void>(),
        )
    } != 0
    {
        return Vec::new();
    }
    ids.truncate((size as usize) / 4);
    ids
}

fn audio_u32(id: u32, selector: u32) -> Option<u32> {
    let addr = AudioObjectPropertyAddress {
        selector,
        scope: GLOBAL,
        element: 0,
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

fn audio_cfstring(id: u32, selector: u32) -> Option<String> {
    let addr = AudioObjectPropertyAddress {
        selector,
        scope: GLOBAL,
        element: 0,
    };
    let mut ptr_val: *const c_void = std::ptr::null();
    let mut size = std::mem::size_of::<*const c_void>() as u32;
    if unsafe {
        AudioObjectGetPropertyData(
            id,
            &addr,
            0,
            std::ptr::null(),
            &mut size,
            (&mut ptr_val as *mut *const c_void).cast::<c_void>(),
        )
    } != 0
        || ptr_val.is_null()
    {
        return None;
    }
    let s = unsafe { cfstring_to_string(ptr_val) };
    unsafe { CFRelease(ptr_val) };
    s
}

fn media_u32(id: u32, selector: u32) -> Option<u32> {
    let addr = AudioObjectPropertyAddress {
        selector,
        scope: GLOBAL,
        element: 0,
    };
    let mut val = 0u32;
    let mut used = 0u32;
    if unsafe {
        CMIOObjectGetPropertyData(
            id,
            &addr,
            0,
            std::ptr::null(),
            4,
            &mut used,
            (&mut val as *mut u32).cast::<c_void>(),
        )
    } == 0
    {
        Some(val)
    } else {
        None
    }
}

fn media_cfstring(id: u32, selector: u32) -> Option<String> {
    let addr = AudioObjectPropertyAddress {
        selector,
        scope: GLOBAL,
        element: 0,
    };
    let mut ptr_val: *const c_void = std::ptr::null();
    let mut used = 0u32;
    if unsafe {
        CMIOObjectGetPropertyData(
            id,
            &addr,
            0,
            std::ptr::null(),
            std::mem::size_of::<*const c_void>() as u32,
            &mut used,
            (&mut ptr_val as *mut *const c_void).cast::<c_void>(),
        )
    } != 0
        || ptr_val.is_null()
    {
        return None;
    }
    let s = unsafe { cfstring_to_string(ptr_val) };
    unsafe { CFRelease(ptr_val) };
    s
}

fn channels(device: u32, scope: u32) -> u32 {
    let addr = AudioObjectPropertyAddress {
        selector: STREAM_CONFIG,
        scope,
        element: 0,
    };
    let mut size = 0u32;
    if unsafe { AudioObjectGetPropertyDataSize(device, &addr, 0, std::ptr::null(), &mut size) } != 0
        || size < 4
    {
        return 0;
    }
    let mut buf = vec![0u8; size as usize];
    if unsafe {
        AudioObjectGetPropertyData(
            device,
            &addr,
            0,
            std::ptr::null(),
            &mut size,
            buf.as_mut_ptr().cast::<c_void>(),
        )
    } != 0
    {
        return 0;
    }
    let buf_count = u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    let max_fit = if size >= 8 { ((size - 8) / 16) as usize } else { 0 };
    let n = buf_count.min(max_fit);
    let mut total = 0u32;
    for i in 0..n {
        let off = 8 + i * 16;
        total += u32::from_ne_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]);
    }
    total
}

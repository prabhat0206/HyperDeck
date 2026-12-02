#![cfg(target_os = "macos")]

use crate::system::read_memory_bytes;
use crate::sys_ffi::{
    mach_page_size, mach_timebase_info, proc_listallpids, proc_pidinfo, proc_pidpath, sysctl_u64,
    MachTimebaseInfo, CTL_KERN, KERN_PROCARGS2, PROC_PIDPATHINFO_MAXSIZE, PROC_PIDTASKINFO,
    PROC_PIDTASKINFO_SIZE, PROC_PIDTBSDINFO, PROC_PIDTBSDINFO_SIZE,
};
use hyperdeck_core::traits::{KillResult, ProcDetail, ProcGroup, ProcInstance, ProcessSessionLookup};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{c_void, CStr};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::{Duration, Instant};

static PROTECTED: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        // Linux
        "systemd",
        "init",
        "kthreadd",
        "Xorg",
        "Xwayland",
        "gnome-shell",
        "gnome-session-binary",
        "plasmashell",
        "kwin_x11",
        "kwin_wayland",
        "mutter",
        "pipewire",
        "pipewire-pulse",
        "wireplumber",
        "pulseaudio",
        "dbus-daemon",
        "dbus-broker",
        "sshd",
        "login",
        "gdm",
        "sddm",
        "lightdm",
        "NetworkManager",
        "polkitd",
        "udisksd",
        "upowerd",
        // macOS
        "kernel_task",
        "launchd",
        "WindowServer",
        "loginwindow",
        "Dock",
        "Finder",
        "SystemUIServer",
        "coreaudiod",
        "mds",
        "mds_stores",
        "cfprefsd",
        "distnoted",
        "ControlCenter",
        "NotificationCenter",
        // HyperDeck, legacy DeskBox/PhoneBox & toolchain
        "hyperdeck",
        "HyperDeck",
        "deskbox",
        "DeskBox",
        "PhoneBoxAgent",
        "phonebox-agent",
        "adb",
        "dotnet",
    ]
    .into_iter()
    .collect()
});

#[derive(Clone)]
struct ProcMeta {
    title: String,
    path: Option<String>,
}

#[derive(Clone)]
struct RawProc {
    pid: i32,
    ppid: i32,
    uid: u32,
    name: String,
    path: Option<String>,
    rss_bytes: u64,
    cpu_ns: u64,
    started_at_ms: i64,
}

pub struct ProcessMonitor {
    self_pid: i32,
    self_uid: u32,
    cores: f64,
    timebase: MachTimebaseInfo,
    mem_total: u64,
    page_size: u64,
    last_request_ms: AtomicI64,
    last_ts: Mutex<Option<Instant>>,
    last_cpu_ns: Mutex<HashMap<i32, u64>>,
    pid_cpu: RwLock<HashMap<i32, f64>>,
    groups: RwLock<Vec<ProcGroup>>,
    meta: RwLock<HashMap<String, ProcMeta>>,
    icons: Mutex<HashMap<String, Option<Vec<u8>>>>,
    args_cache: Mutex<HashMap<i32, Option<String>>>,
    session_lookup: RwLock<Option<Arc<dyn ProcessSessionLookup>>>,
}

impl ProcessMonitor {
    pub fn new() -> Arc<Self> {
        let mut tb = MachTimebaseInfo::default();
        unsafe {
            mach_timebase_info(&mut tb);
        }
        if tb.denom == 0 {
            tb.numer = 1;
            tb.denom = 1;
        }
        let cores = std::thread::available_parallelism()
            .map(|n| n.get() as f64)
            .unwrap_or(1.0);
        let self_uid = unsafe { libc::getuid() };
        Arc::new(Self {
            self_pid: std::process::id() as i32,
            self_uid,
            cores,
            timebase: tb,
            mem_total: sysctl_u64("hw.memsize").unwrap_or(0),
            page_size: mach_page_size(),
            last_request_ms: AtomicI64::new(i64::MIN / 2),
            last_ts: Mutex::new(None),
            last_cpu_ns: Mutex::new(HashMap::new()),
            pid_cpu: RwLock::new(HashMap::new()),
            groups: RwLock::new(Vec::new()),
            meta: RwLock::new(HashMap::new()),
            icons: Mutex::new(HashMap::new()),
            args_cache: Mutex::new(HashMap::new()),
            session_lookup: RwLock::new(None),
        })
    }

    pub fn set_session_lookup(&self, lookup: Arc<dyn ProcessSessionLookup>) {
        *self.session_lookup.write().unwrap() = Some(lookup);
    }

    pub fn touch(&self) {
        self.last_request_ms
            .store(hyperdeck_core::paths::now_unix_ms(), Ordering::Release);
    }

    pub fn snapshot(&self) -> Vec<ProcGroup> {
        self.touch();
        self.groups.read().unwrap().clone()
    }

    pub fn process_names(&self) -> HashSet<String> {
        self.list_all_raw(false)
            .into_iter()
            .map(|p| p.name.to_ascii_lowercase())
            .collect()
    }

    pub fn is_protected(name: &str) -> bool {
        PROTECTED.iter().any(|p| p.eq_ignore_ascii_case(name))
    }

    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                let active = hyperdeck_core::paths::now_unix_ms()
                    - self.last_request_ms.load(Ordering::Acquire)
                    < 15_000;
                if active {
                    let cold = self.last_ts.lock().unwrap().is_none();
                    if cold {
                        let s = self.clone();
                        let _ = tokio::task::spawn_blocking(move || s.sample()).await;
                        tokio::time::sleep(Duration::from_millis(700)).await;
                    }
                    let s = self.clone();
                    let _ = tokio::task::spawn_blocking(move || s.sample()).await;
                    tokio::time::sleep(Duration::from_secs(2)).await;
                } else {
                    if self.last_ts.lock().unwrap().is_some() {
                        *self.last_ts.lock().unwrap() = None;
                        self.last_cpu_ns.lock().unwrap().clear();
                        self.pid_cpu.write().unwrap().clear();
                        self.groups.write().unwrap().clear();
                        self.args_cache.lock().unwrap().clear();
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            }
        })
    }

    pub fn sample(&self) {
        let now = Instant::now();
        let elapsed = {
            let mut ts = self.last_ts.lock().unwrap();
            let el = ts.map(|prev| now.duration_since(prev).as_secs_f64()).unwrap_or(0.0);
            *ts = Some(now);
            el
        };

        let procs = self.list_all_raw(true);
        let mut cpu_now = HashMap::with_capacity(procs.len());
        let mut pid_cpu = HashMap::with_capacity(procs.len());
        let prev_cpu = self.last_cpu_ns.lock().unwrap().clone();

        // Keyed case-insensitively
        struct GroupAcc {
            canonical_name: String,
            count: usize,
            cpu: f64,
            mem_bytes: u64,
            locked: bool,
            sample_pid: i32,
            sample_path: Option<String>,
        }
        let mut acc: HashMap<String, GroupAcc> = HashMap::new();

        for p in procs {
            cpu_now.insert(p.pid, p.cpu_ns);
            let cpu = if elapsed > 0.0 {
                if let Some(&prev_ns) = prev_cpu.get(&p.pid) {
                    if p.cpu_ns >= prev_ns {
                        let delta_sec = (p.cpu_ns - prev_ns) as f64 / 1e9;
                        ((delta_sec / elapsed / self.cores) * 100.0).max(0.0)
                    } else {
                        0.0
                    }
                } else {
                    0.0
                }
            } else {
                0.0
            };
            pid_cpu.insert(p.pid, cpu);

            let locked = p.pid == 0
                || p.pid == self.self_pid
                || Self::is_protected(&p.name)
                || p.uid != self.self_uid;

            let key = p.name.to_ascii_lowercase();
            let entry = acc.entry(key).or_insert_with(|| GroupAcc {
                canonical_name: p.name.clone(),
                count: 0,
                cpu: 0.0,
                mem_bytes: 0,
                locked: false,
                sample_pid: p.pid,
                sample_path: p.path.clone(),
            });
            entry.count += 1;
            entry.cpu += cpu;
            entry.mem_bytes = entry.mem_bytes.saturating_add(p.rss_bytes);
            entry.locked |= locked;
            if entry.sample_path.is_none() && p.path.is_some() {
                entry.sample_path = p.path;
            }
        }

        *self.last_cpu_ns.lock().unwrap() = cpu_now;
        *self.pid_cpu.write().unwrap() = pid_cpu;

        let mut list: Vec<ProcGroup> = acc
            .into_iter()
            .map(|(k, a)| {
                let meta = {
                    let cached = self.meta.read().unwrap().get(&k).cloned();
                    match cached {
                        Some(m) if m.path.is_some() => m,
                        _ => {
                            let path = a.sample_path.or_else(|| read_pid_path(a.sample_pid));
                            let m = ProcMeta {
                                title: title_for_process(&a.canonical_name, path.as_deref()),
                                path,
                            };
                            if m.path.is_some() {
                                self.meta.write().unwrap().insert(k, m.clone());
                            }
                            m
                        }
                    }
                };
                ProcGroup {
                    name: a.canonical_name,
                    title: meta.title,
                    count: a.count,
                    cpu: (a.cpu * 10.0).round() / 10.0,
                    mem_mb: (a.mem_bytes as f64 / 1_048_576.0).round(),
                    locked: a.locked,
                    has_icon: meta.path.as_deref().is_some_and(|p| p.contains(".app/")),
                }
            })
            .collect();

        list.sort_by(|a, b| {
            b.cpu
                .partial_cmp(&a.cpu)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| {
                    b.mem_mb
                        .partial_cmp(&a.mem_mb)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
        });
        *self.groups.write().unwrap() = list;
    }

    pub fn detail(&self, name: &str) -> ProcDetail {
        self.touch();
        let cpu_map = self.pid_cpu.read().unwrap().clone();
        let session_lookup = self.session_lookup.read().unwrap().clone();
        let all = self.list_all_raw(false);
        let mut instances = Vec::new();
        let mut found_path: Option<String> = None;

        for p in all {
            if !p.name.eq_ignore_ascii_case(name) {
                continue;
            }
            if found_path.is_none() {
                found_path = p.path.clone().or_else(|| read_pid_path(p.pid));
            }
            let locked = p.pid == 0
                || p.pid == self.self_pid
                || Self::is_protected(&p.name)
                || p.uid != self.self_uid;
            let cpu = cpu_map.get(&p.pid).copied().unwrap_or(0.0);
            let args = {
                let mut cache = self.args_cache.lock().unwrap();
                if let Some(cached) = cache.get(&p.pid) {
                    cached.clone()
                } else {
                    let read = read_pid_args(p.pid);
                    cache.insert(p.pid, read.clone());
                    read
                }
            };
            let session = session_lookup
                .as_ref()
                .and_then(|l| l.session_name_for_pid(p.pid));
            instances.push(ProcInstance {
                pid: p.pid,
                cpu: (cpu * 10.0).round() / 10.0,
                mem_mb: (p.rss_bytes as f64 / 1_048_576.0).round(),
                started_at: (p.started_at_ms > 0).then_some(p.started_at_ms),
                session,
                window: None,
                args,
                locked,
            });
        }

        let key = name.to_ascii_lowercase();
        let meta = {
            let existing = self.meta.read().unwrap().get(&key).cloned();
            match existing {
                Some(m) if m.path.is_some() => m,
                _ => {
                    let m = ProcMeta {
                        title: title_for_process(name, found_path.as_deref()),
                        path: found_path,
                    };
                    if m.path.is_some() {
                        self.meta.write().unwrap().insert(key, m.clone());
                    }
                    m
                }
            }
        };

        let group_locked = Self::is_protected(name)
            || (!instances.is_empty() && instances.iter().all(|i| i.locked));
        instances.sort_by(|a, b| {
            b.cpu
                .partial_cmp(&a.cpu)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| {
                    b.mem_mb
                        .partial_cmp(&a.mem_mb)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
        });

        ProcDetail {
            name: name.to_string(),
            title: meta.title,
            locked: group_locked,
            instances,
        }
    }

    pub fn kill_by_name(&self, name: &str) -> KillResult {
        if name.trim().is_empty() {
            return KillResult {
                killed: 0,
                failed: 0,
                error: Some("no name given".to_string()),
            };
        }
        if Self::is_protected(name) {
            return KillResult {
                killed: 0,
                failed: 0,
                error: Some(format!("{} is protected and cannot be terminated", name)),
            };
        }

        let mut killed = 0usize;
        let mut failed = 0usize;
        for p in self.list_all_raw(false) {
            if !p.name.eq_ignore_ascii_case(name) {
                continue;
            }
            if p.pid == 0
                || p.pid == self.self_pid
                || Self::is_protected(&p.name)
                || p.uid != self.self_uid
            {
                failed += 1;
                continue;
            }
            let rc = unsafe { libc::kill(p.pid, libc::SIGKILL) };
            if rc == 0 {
                killed += 1;
            } else {
                failed += 1;
            }
        }
        tracing::info!(
            "terminated all {}: {} ok, {} failed",
            name,
            killed,
            failed
        );
        if killed == 0 && failed == 0 {
            return KillResult {
                killed: 0,
                failed: 0,
                error: Some("process not found".to_string()),
            };
        }
        KillResult {
            killed,
            failed,
            error: if killed == 0 {
                Some("access denied (it may be running as administrator)".to_string())
            } else {
                None
            },
        }
    }

    pub fn kill_pid(&self, pid: i32) -> KillResult {
        if pid == 0 {
            return KillResult {
                killed: 0,
                failed: 0,
                error: Some("PID 0 is protected and cannot be terminated".to_string()),
            };
        }
        if pid == self.self_pid {
            return KillResult {
                killed: 0,
                failed: 0,
                error: Some("that is the HyperDeck agent itself".to_string()),
            };
        }

        let all = self.list_all_raw(false);
        let by_pid: HashMap<i32, RawProc> = all.iter().cloned().map(|p| (p.pid, p)).collect();
        let Some(target) = by_pid.get(&pid) else {
            return KillResult {
                killed: 0,
                failed: 0,
                error: Some("process not found".to_string()),
            };
        };
        if Self::is_protected(&target.name) {
            return KillResult {
                killed: 0,
                failed: 0,
                error: Some(format!(
                    "{} is protected and cannot be terminated",
                    target.name
                )),
            };
        }
        if target.uid != self.self_uid {
            return KillResult {
                killed: 0,
                failed: 0,
                error: Some("process belongs to another session or user".to_string()),
            };
        }

        let descendants = collect_descendants(pid, &all);
        if unsafe { libc::kill(pid, libc::SIGKILL) } != 0 {
            return KillResult {
                killed: 0,
                failed: 1,
                error: Some("could not terminate process".to_string()),
            };
        }
        let mut killed = 1usize;
        let mut skipped = 0usize;
        for d in descendants {
            let Some(child) = by_pid.get(&d) else {
                continue;
            };
            if d == self.self_pid
                || Self::is_protected(&child.name)
                || child.uid != self.self_uid
            {
                skipped += 1;
                continue;
            }
            if unsafe { libc::kill(d, libc::SIGKILL) } == 0 {
                killed += 1;
            } else {
                let err = std::io::Error::last_os_error().raw_os_error();
                if err != Some(libc::ESRCH) {
                    skipped += 1;
                }
            }
        }
        tracing::info!(
            "terminated {} (pid {}) and {} child processes ({} left running)",
            target.name,
            pid,
            killed.saturating_sub(1),
            skipped
        );
        KillResult {
            killed,
            failed: skipped,
            error: None,
        }
    }

    pub fn icon(&self, name: &str) -> Option<Vec<u8>> {
        let key = name.to_ascii_lowercase();
        {
            let cache = self.icons.lock().unwrap();
            if let Some(Some(bytes)) = cache.get(&key) {
                return Some(bytes.clone());
            }
        }
        let mut path = self
            .meta
            .read()
            .unwrap()
            .get(&key)
            .and_then(|m| m.path.clone());
        if path.is_none() {
            for p in self.list_all_raw(false) {
                if p.name.eq_ignore_ascii_case(name) {
                    path = p.path.or_else(|| read_pid_path(p.pid));
                    if let Some(ref resolved) = path {
                        self.meta.write().unwrap().insert(
                            key.clone(),
                            ProcMeta {
                                title: title_for_process(&p.name, Some(resolved)),
                                path: Some(resolved.clone()),
                            },
                        );
                        break;
                    }
                }
            }
        }
        let png = extract_app_icon_png(name, path.as_deref());
        if let Some(ref bytes) = png {
            self.icons.lock().unwrap().insert(key, Some(bytes.clone()));
        }
        png
    }

    fn list_all_raw(&self, resolve_paths: bool) -> Vec<RawProc> {
        let count_hint = unsafe { proc_listallpids(std::ptr::null_mut(), 0) };
        if count_hint <= 0 {
            return Vec::new();
        }
        let cap = (count_hint as usize) + 64;
        let mut pids = vec![0i32; cap];
        let count = unsafe {
            proc_listallpids(
                pids.as_mut_ptr().cast::<c_void>(),
                (pids.len() * std::mem::size_of::<i32>()) as i32,
            )
        };
        if count <= 0 {
            return Vec::new();
        }
        let n = (count as usize).min(pids.len());
        let mut out = Vec::with_capacity(n);
        let kernel_wired = if resolve_paths {
            read_kernel_wired_bytes(self.mem_total, self.page_size)
        } else {
            0
        };

        let mut seen = HashSet::with_capacity(n);
        for &pid in &pids[..n] {
            if !seen.insert(pid) {
                continue;
            }
            if pid == 0 {
                out.push(RawProc {
                    pid: 0,
                    ppid: 0,
                    uid: 0,
                    name: "kernel_task".to_string(),
                    path: None,
                    rss_bytes: kernel_wired,
                    cpu_ns: 0,
                    started_at_ms: 0,
                });
                continue;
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
            if rc != PROC_PIDTBSDINFO_SIZE {
                continue;
            }
            let ppid = i32::from_ne_bytes(bsd[16..20].try_into().unwrap());
            let uid = u32::from_ne_bytes(bsd[20..24].try_into().unwrap());
            let start_sec = u64::from_ne_bytes(bsd[120..128].try_into().unwrap());
            let start_usec = u64::from_ne_bytes(bsd[128..136].try_into().unwrap());
            let started_at_ms =
                (start_sec as i64) * 1000 + (start_usec as i64) / 1000;

            let pbi_name = CStr::from_bytes_until_nul(&bsd[64..96])
                .ok()
                .map(|c| c.to_string_lossy().into_owned())
                .filter(|s| !s.is_empty());
            let pbi_comm = CStr::from_bytes_until_nul(&bsd[48..64])
                .ok()
                .map(|c| c.to_string_lossy().into_owned())
                .filter(|s| !s.is_empty());

            let path = if resolve_paths {
                read_pid_path(pid)
            } else {
                None
            };
            let name = path
                .as_deref()
                .and_then(|p| Path::new(p).file_name().and_then(|f| f.to_str()))
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or(pbi_name)
                .or(pbi_comm)
                .unwrap_or_default();
            if name.is_empty() {
                continue;
            }

            let mut task = [0u8; PROC_PIDTASKINFO_SIZE as usize];
            let trc = unsafe {
                proc_pidinfo(
                    pid,
                    PROC_PIDTASKINFO,
                    0,
                    task.as_mut_ptr().cast::<c_void>(),
                    PROC_PIDTASKINFO_SIZE,
                )
            };
            let (rss_bytes, cpu_ns) = if trc == PROC_PIDTASKINFO_SIZE {
                let rss = u64::from_ne_bytes(task[8..16].try_into().unwrap());
                let user = u64::from_ne_bytes(task[16..24].try_into().unwrap());
                let sys = u64::from_ne_bytes(task[24..32].try_into().unwrap());
                let ticks = user.saturating_add(sys);
                let ns = (ticks as u128 * self.timebase.numer as u128
                    / self.timebase.denom as u128) as u64;
                (rss, ns)
            } else {
                (0, 0)
            };

            out.push(RawProc {
                pid,
                ppid,
                uid,
                name,
                path,
                rss_bytes,
                cpu_ns,
                started_at_ms,
            });
        }
        out
    }
}

fn read_kernel_wired_bytes(mem_total: u64, page_size: u64) -> u64 {
    let mut buf = [0u8; 416];
    let mut count = crate::sys_ffi::HOST_VM_INFO64_COUNT;
    let rc = unsafe {
        crate::sys_ffi::host_statistics64(
            crate::sys_ffi::mach_host_self(),
            crate::sys_ffi::HOST_VM_INFO64,
            buf.as_mut_ptr(),
            &mut count,
        )
    };
    if rc != 0 {
        let _ = read_memory_bytes(mem_total, page_size);
        return 0;
    }
    let wired = u32::from_ne_bytes(buf[12..16].try_into().unwrap()) as u64;
    wired * page_size
}

fn read_pid_path(pid: i32) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    let mut buf = [0u8; PROC_PIDPATHINFO_MAXSIZE as usize];
    let len = unsafe {
        proc_pidpath(
            pid,
            buf.as_mut_ptr().cast::<c_void>(),
            PROC_PIDPATHINFO_MAXSIZE,
        )
    };
    if len <= 0 {
        return None;
    }
    String::from_utf8(buf[..len as usize].to_vec())
        .ok()
        .filter(|s| !s.is_empty())
}

pub fn shorten_args(cmd: &str) -> Option<String> {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return None;
    }
    let rest = if let Some(after_quote) = trimmed.strip_prefix('"') {
        match after_quote.find('"') {
            Some(q) => &after_quote[q + 1..],
            None => "",
        }
    } else {
        match trimmed.find([' ', '\t']) {
            Some(i) => &trimmed[i..],
            None => "",
        }
    }
    .trim();
    if rest.is_empty() {
        return None;
    }
    let char_count = rest.chars().count();
    if char_count > 140 {
        let prefix: String = rest.chars().take(137).collect();
        Some(format!("{}…", prefix))
    } else {
        Some(rest.to_string())
    }
}

fn read_pid_args(pid: i32) -> Option<String> {
    let argv = read_pid_argv(pid)?;
    if argv.len() <= 1 {
        return None;
    }
    let joined = argv[1..].join(" ");
    let trimmed = joined.trim();
    if trimmed.is_empty() {
        return None;
    }
    let char_count = trimmed.chars().count();
    if char_count > 140 {
        let prefix: String = trimmed.chars().take(137).collect();
        Some(format!("{}…", prefix))
    } else {
        Some(trimmed.to_string())
    }
}

pub fn read_pid_full_cmdline(pid: i32) -> Option<String> {
    let argv = read_pid_argv(pid)?;
    if argv.is_empty() {
        return None;
    }
    let joined = argv.join(" ");
    let trimmed = joined.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn read_pid_argv(pid: i32) -> Option<Vec<String>> {
    if pid <= 0 {
        return None;
    }
    let mut mib = [CTL_KERN, KERN_PROCARGS2, pid];
    let mut size: usize = 0;
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
        || size < 4
    {
        return None;
    }
    let mut buf = vec![0u8; size];
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr().cast::<c_void>(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
        || size < 4
    {
        return None;
    }
    let argc = i32::from_ne_bytes(buf[0..4].try_into().ok()?);
    if argc <= 0 {
        return None;
    }
    let mut pos = 4;
    // Skip exec_path (NUL-terminated)
    while pos < size && buf[pos] != 0 {
        pos += 1;
    }
    // Skip trailing NUL padding
    while pos < size && buf[pos] == 0 {
        pos += 1;
    }
    let mut argv = Vec::new();
    while pos < size && argv.len() < argc as usize {
        let start = pos;
        while pos < size && buf[pos] != 0 {
            pos += 1;
        }
        let arg = String::from_utf8_lossy(&buf[start..pos]).into_owned();
        argv.push(arg);
        pos += 1;
    }
    (!argv.is_empty()).then_some(argv)
}

pub fn is_pid_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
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
    rc == PROC_PIDTBSDINFO_SIZE
}

pub fn pid_start_time_ms(pid: i32) -> Option<i64> {
    if pid <= 0 {
        return None;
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
    if rc != PROC_PIDTBSDINFO_SIZE {
        return None;
    }
    let start_sec = u64::from_ne_bytes(bsd[120..128].try_into().ok()?);
    let start_usec = u64::from_ne_bytes(bsd[128..136].try_into().ok()?);
    Some((start_sec as i64) * 1000 + (start_usec as i64) / 1000)
}

fn list_all_pids() -> Vec<i32> {
    let hint = unsafe { proc_listallpids(std::ptr::null_mut(), 0) };
    if hint <= 0 {
        return Vec::new();
    }
    let cap = (hint as usize) + 64;
    let mut pids = vec![0i32; cap];
    let count = unsafe {
        proc_listallpids(
            pids.as_mut_ptr().cast::<c_void>(),
            (pids.len() * std::mem::size_of::<i32>()) as i32,
        )
    };
    if count <= 0 {
        return Vec::new();
    }
    pids.truncate((count as usize).min(pids.len()));
    pids
}

fn pid_process_names(pid: i32) -> Option<(String, Option<String>)> {
    if pid <= 0 {
        return None;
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
    if rc != PROC_PIDTBSDINFO_SIZE {
        return None;
    }
    let pbi_name = CStr::from_bytes_until_nul(&bsd[64..96])
        .ok()
        .map(|c| c.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty());
    let pbi_comm = CStr::from_bytes_until_nul(&bsd[48..64])
        .ok()
        .map(|c| c.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty());
    let path = read_pid_path(pid);
    let exe_name = path
        .as_deref()
        .and_then(|p| Path::new(p).file_name().and_then(|f| f.to_str()))
        .map(str::to_string);
    let primary = exe_name.or(pbi_name).or(pbi_comm)?;
    Some((primary, path))
}

pub fn any_process_named(names: &[&str]) -> bool {
    for pid in list_all_pids() {
        if let Some((pname, path)) = pid_process_names(pid) {
            if names.iter().any(|n| {
                pname.eq_ignore_ascii_case(n)
                    || path
                        .as_deref()
                        .is_some_and(|p| p.contains(&format!("/{}.app/", n)))
            }) {
                return true;
            }
        }
    }
    false
}

pub fn list_process_cmdlines_for_names(names: &[&str]) -> Vec<(i32, String)> {
    let mut out = Vec::new();
    for pid in list_all_pids() {
        if let Some((pname, _)) = pid_process_names(pid) {
            if names.iter().any(|n| pname.eq_ignore_ascii_case(n)) {
                if let Some(cmd) = read_pid_full_cmdline(pid) {
                    out.push((pid, cmd));
                }
            }
        }
    }
    out
}

pub fn title_for_process(name: &str, path: Option<&str>) -> String {
    if let Some(p) = path {
        if let Some(idx) = p.find(".app/") {
            let app_root = &p[..idx];
            if let Some(stem) = Path::new(app_root).file_name().and_then(|n| n.to_str()) {
                return stem.to_string();
            }
        }
    }
    name.to_string()
}

pub fn extract_app_icon_png(name: &str, path: Option<&str>) -> Option<Vec<u8>> {
    let p = path?;
    let idx = p.find(".app/")?;
    let app_dir = &p[..idx + 4];
    let res_dir = Path::new(app_dir).join("Contents").join("Resources");
    let mut icns_files: Vec<String> = std::fs::read_dir(&res_dir)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            path.extension()
                .and_then(|ext| ext.to_str())
                .filter(|ext| ext.eq_ignore_ascii_case("icns"))
                .map(|_| path.to_string_lossy().into_owned())
        })
        .collect();
    icns_files.sort_by_key(|f| f.len());
    let icns = icns_files.into_iter().next()?;
    let safe_hash = sha2_short(name);
    let out_path = std::env::temp_dir().join(format!("hyperdeck-icon-{}.png", safe_hash));
    if out_path.is_file() {
        if let Ok(bytes) = std::fs::read(&out_path) {
            if !bytes.is_empty() {
                return Some(bytes);
            }
        }
    }
    let ok = Command::new("/usr/bin/sips")
        .args([
            "-s",
            "format",
            "png",
            "--resampleWidth",
            "64",
            &icns,
            "--out",
            &out_path.to_string_lossy(),
        ])
        .output()
        .ok()
        .is_some_and(|o| o.status.success());
    if ok {
        std::fs::read(&out_path).ok().filter(|b| !b.is_empty())
    } else {
        None
    }
}

fn sha2_short(s: &str) -> String {
    use sha2::{Digest, Sha256};
    let d = Sha256::digest(s.as_bytes());
    let mut out = String::with_capacity(16);
    for b in &d[..8] {
        out.push_str(&format!("{:02x}", b));
    }
    out
}

fn collect_descendants(root: i32, all: &[RawProc]) -> Vec<i32> {
    let mut started: HashMap<i32, i64> = HashMap::new();
    let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
    for p in all {
        started.insert(p.pid, p.started_at_ms);
        if p.ppid != p.pid {
            children.entry(p.ppid).or_default().push(p.pid);
        }
    }
    let mut result = Vec::new();
    let mut seen = HashSet::from([root]);
    let mut q = VecDeque::from([root]);
    while let Some(parent) = q.pop_front() {
        let Some(kids) = children.get(&parent) else {
            continue;
        };
        let Some(&p_start) = started.get(&parent) else {
            continue;
        };
        for &kid in kids {
            if started.get(&kid).is_some_and(|&ks| ks >= p_start) && seen.insert(kid) {
                result.push(kid);
                q.push_back(kid);
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_title_args_and_live_sample_work() {
        assert_eq!(
            title_for_process(
                "Electron",
                Some("/Applications/Visual Studio Code.app/Contents/MacOS/Electron")
            ),
            "Visual Studio Code"
        );
        assert_eq!(title_for_process("zsh", Some("/bin/zsh")), "zsh");
        assert_eq!(
            shorten_args("\"/usr/bin/foo\" --port 8765"),
            Some("--port 8765".to_string())
        );
        assert_eq!(shorten_args("/bin/zsh"), None);
        assert!(ProcessMonitor::is_protected("WindowServer"));
        assert!(ProcessMonitor::is_protected("finder"));

        let pm = ProcessMonitor::new();
        pm.sample();
        let groups = pm.snapshot();
        assert!(!groups.is_empty());
    }
}

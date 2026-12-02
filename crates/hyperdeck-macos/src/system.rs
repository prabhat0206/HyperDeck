#![cfg(target_os = "macos")]

use crate::smc::AppleSmc;
use crate::sys_ffi::{
    cfdict_get_dict, cfdict_get_f64, cfdict_get_i64, cfdict_get_string, host_statistics,
    host_statistics64, mach_host_self, mach_page_size, sysctl_string, sysctl_u64,
    IOIteratorNext, IOObjectRelease, IORegistryEntryCreateCFProperties,
    IOServiceGetMatchingServices, IOServiceMatching, CTL_NET, HOST_CPU_LOAD_INFO,
    HOST_CPU_LOAD_INFO_COUNT, HOST_VM_INFO64, HOST_VM_INFO64_COUNT, NET_RT_IFLIST2, RTM_IFINFO2,
};
use hyperdeck_core::config::ConfigStore;
use hyperdeck_core::traits::{DiskInfo, GpuInfo, NetworkAdapterInfo, PcSnapshot, PingSnapshot};
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{c_char, c_void, CStr, CString};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

const GB: f64 = 1024.0 * 1024.0 * 1024.0;
const MAX_DISKS: usize = 26;

#[derive(Clone, Copy, Debug)]
struct NetTotals {
    rx: u64,
    tx: u64,
}

#[derive(Clone, Debug)]
struct NicMeta {
    name: String,
    flags: i32,
    if_type: u8,
    rx: u64,
    tx: u64,
}

pub struct SystemMonitor {
    cfg: ConfigStore,
    cpu_name: String,
    mem_total_bytes: u64,
    page_size: u64,
    run_id: String,
    seq: AtomicI64,
    gpu_gen: AtomicU64,
    snap: RwLock<Option<PcSnapshot>>,
    os_gpus: RwLock<Option<Vec<GpuInfo>>>,
    cpu_temp: RwLock<Option<f64>>,
    gpu_temp: RwLock<Option<f64>>,
    disks: RwLock<Vec<DiskInfo>>,
}

impl SystemMonitor {
    pub fn new(cfg: ConfigStore) -> Arc<Self> {
        let cpu_name = sysctl_string("machdep.cpu.brand_string").unwrap_or_else(|| "CPU".into());
        let mem_total_bytes = sysctl_u64("hw.memsize").unwrap_or(0);
        let page_size = mach_page_size();
        let run_id = uuid::Uuid::new_v4().simple().to_string();
        Arc::new(Self {
            cfg,
            cpu_name,
            mem_total_bytes,
            page_size,
            run_id,
            seq: AtomicI64::new(0),
            gpu_gen: AtomicU64::new(1),
            snap: RwLock::new(None),
            os_gpus: RwLock::new(None),
            cpu_temp: RwLock::new(None),
            gpu_temp: RwLock::new(None),
            disks: RwLock::new(Vec::new()),
        })
    }

    pub fn snapshot(&self) -> Option<PcSnapshot> {
        self.snap.read().unwrap().clone()
    }

    pub fn adapters(&self) -> Vec<NetworkAdapterInfo> {
        list_network_adapters()
    }

    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        let gpu_self = self.clone();
        tokio::spawn(async move {
            gpu_self.apple_gpu_loop().await;
        });

        let smc_self = self.clone();
        tokio::spawn(async move {
            smc_self.apple_temp_loop().await;
        });

        tokio::spawn(async move {
            let (mut idle0, mut total0) = read_cpu_times();
            let mut iflist_buf = Vec::new();
            let cfg0 = self.cfg.get_arc();
            let mut net0 = read_net_bytes(&mut iflist_buf, &cfg0.ping.adapters);
            let mut t0 = Instant::now();
            let mut tick = 0u64;
            let mut cached_disk_vals: Vec<Value> = Vec::new();
            let mut cached_gpu_gen: u64 = 0;
            let mut cached_gpu_vals: Vec<Value> = Vec::new();

            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;

                let (idle1, total1) = read_cpu_times();
                let dt = total1.saturating_sub(total0);
                let cpu = if dt > 0 {
                    let di = idle1.saturating_sub(idle0);
                    let pct = 100.0 * (dt.saturating_sub(di) as f64) / (dt as f64);
                    Some((pct.clamp(0.0, 100.0) * 10.0).round() / 10.0)
                } else {
                    None
                };
                idle0 = idle1;
                total0 = total1;

                let cfg_now = self.cfg.get_arc();
                let net1 = read_net_bytes(&mut iflist_buf, &cfg_now.ping.adapters);
                let t1 = Instant::now();
                let secs = t1.duration_since(t0).as_secs_f64().max(0.001);
                let (down, up) = network_rates(&net0, &net1, secs);
                net0 = net1;
                t0 = t1;

                if tick.is_multiple_of(15) {
                    let d = read_disks();
                    cached_disk_vals = d.iter().filter_map(|item| serde_json::to_value(item).ok()).collect();
                    *self.disks.write().unwrap() = d;
                }
                tick = tick.wrapping_add(1);

                let cur_gpu_gen = self.gpu_gen.load(Ordering::Acquire);
                if cur_gpu_gen != cached_gpu_gen {
                    cached_gpu_gen = cur_gpu_gen;
                    let live_gpu_temp = *self.gpu_temp.read().unwrap();
                    let guard = self.os_gpus.read().unwrap();
                    cached_gpu_vals = guard
                        .as_deref()
                        .unwrap_or(&[])
                        .iter()
                        .filter_map(|g| {
                            if g.integrated && g.vendor.as_deref() == Some("apple") {
                                let mut copy = g.clone();
                                copy.temp = live_gpu_temp.or(copy.temp);
                                serde_json::to_value(&copy).ok()
                            } else {
                                serde_json::to_value(g).ok()
                            }
                        })
                        .collect();
                }

                let (used_bytes, total_bytes) = read_memory_bytes(self.mem_total_bytes, self.page_size);
                let first_gpu = cached_gpu_vals.first().cloned();

                let seq = self.seq.fetch_add(1, Ordering::AcqRel) + 1;
                let snap = PcSnapshot {
                    cpu,
                    cpu_temp: *self.cpu_temp.read().unwrap(),
                    cpu_name: self.cpu_name.clone(),
                    ram_used_gb: ((used_bytes as f64 / GB) * 10.0).round() / 10.0,
                    ram_total_gb: ((total_bytes as f64 / GB) * 10.0).round() / 10.0,
                    gpu: first_gpu,
                    net_down_bps: down.round(),
                    net_up_bps: up.round(),
                    disks: cached_disk_vals.clone(),
                    uptime_sec: read_uptime_sec(),
                    gpus: Some(cached_gpu_vals.clone()),
                    cpu_power: None,
                    seq,
                    run_id: Some(self.run_id.clone()),
                };
                *self.snap.write().unwrap() = Some(snap);
            }
        })
    }

    async fn apple_gpu_loop(self: Arc<Self>) {
        loop {
            let total_mem = self.mem_total_bytes as f64;
            let gpu_temp = *self.gpu_temp.read().unwrap();
            let found = tokio::task::spawn_blocking(move || read_ioaccelerator_gpus(total_mem))
                .await
                .unwrap_or_default();
            let merged: Vec<GpuInfo> = found
                .into_iter()
                .map(|mut g| {
                    if g.integrated && g.vendor.as_deref() == Some("apple") {
                        g.temp = gpu_temp.or(g.temp);
                    }
                    g
                })
                .collect();
            *self.os_gpus.write().unwrap() = if merged.is_empty() { None } else { Some(merged) };
            self.gpu_gen.fetch_add(1, Ordering::Release);
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    async fn apple_temp_loop(self: Arc<Self>) {
        let mut smc: Option<AppleSmc> = None;
        loop {
            if smc.is_none() {
                smc = tokio::task::spawn_blocking(AppleSmc::open)
                    .await
                    .ok()
                    .flatten();
                if smc.is_none() {
                    tracing::info!("CPU temperature: no SMC temperature sensors on this Mac");
                    return;
                }
            }
            if let Some(ref handle) = smc {
                match handle.read() {
                    Ok((c, g)) => {
                        *self.cpu_temp.write().unwrap() = c;
                        {
                            let mut prev_gpu = self.gpu_temp.write().unwrap();
                            if *prev_gpu != g {
                                *prev_gpu = g;
                                self.gpu_gen.fetch_add(1, Ordering::Release);
                            }
                        }
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                    Err(e) => {
                        tracing::debug!("apple-smc: {}", e);
                        *self.cpu_temp.write().unwrap() = None;
                        {
                            let mut prev_gpu = self.gpu_temp.write().unwrap();
                            if prev_gpu.is_some() {
                                *prev_gpu = None;
                                self.gpu_gen.fetch_add(1, Ordering::Release);
                            }
                        }
                        smc = None;
                        tokio::time::sleep(Duration::from_secs(30)).await;
                    }
                }
            }
        }
    }
}

pub fn read_cpu_times() -> (u64, u64) {
    let mut ticks = [0i32; 4]; // user, system, idle, nice
    let mut count = HOST_CPU_LOAD_INFO_COUNT;
    let rc = unsafe {
        host_statistics(
            mach_host_self(),
            HOST_CPU_LOAD_INFO,
            ticks.as_mut_ptr(),
            &mut count,
        )
    };
    if rc != 0 {
        return (0, 0);
    }
    let user = ticks[0].max(0) as u64;
    let sys = ticks[1].max(0) as u64;
    let idle = ticks[2].max(0) as u64;
    let nice = ticks[3].max(0) as u64;
    (idle, user + sys + idle + nice)
}

pub fn read_memory_bytes(total_bytes: u64, page_size: u64) -> (u64, u64) {
    let mut buf = [0u8; 416];
    let mut count = HOST_VM_INFO64_COUNT;
    let rc = unsafe {
        host_statistics64(
            mach_host_self(),
            HOST_VM_INFO64,
            buf.as_mut_ptr(),
            &mut count,
        )
    };
    if rc != 0 {
        return (0, total_bytes);
    }
    let read_u32 = |off: usize| u32::from_ne_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]) as u64;
    let active = read_u32(4);
    let wired = read_u32(12);
    let purgeable = read_u32(88);
    let compressor = read_u32(128);
    let internal = read_u32(140);
    let app = if internal > 0 {
        internal.saturating_sub(purgeable)
    } else {
        active
    };
    let used = (app + wired + compressor) * page_size;
    (used.min(total_bytes), total_bytes)
}

pub fn read_uptime_sec() -> i64 {
    let mut mib = [libc::CTL_KERN, libc::KERN_BOOTTIME];
    let mut tv = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    let mut size = std::mem::size_of::<libc::timeval>();
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            (&mut tv as *mut libc::timeval).cast::<c_void>(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || tv.tv_sec <= 0 {
        return 0;
    }
    let now_sec = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    (now_sec - tv.tv_sec as i64).max(0)
}

fn read_all_nics_iflist2_into(buf: &mut Vec<u8>, chosen_filter: Option<&[String]>) -> Vec<NicMeta> {
    let mut mib = [CTL_NET, libc::PF_ROUTE, 0, 0, NET_RT_IFLIST2, 0];
    let mut len: usize = 0;
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            6,
            std::ptr::null_mut(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    } != 0
        || len == 0
    {
        return Vec::new();
    }
    if buf.len() < len {
        buf.resize(len, 0);
    }
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            6,
            buf.as_mut_ptr().cast::<c_void>(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut off = 0usize;
    while off + 4 <= len {
        let msglen = u16::from_ne_bytes([buf[off], buf[off + 1]]) as usize;
        if msglen < 4 || off + msglen > len {
            break;
        }
        let msg_type = buf[off + 3];
        if msg_type == RTM_IFINFO2 && msglen >= 160 {
            let flags = i32::from_ne_bytes([buf[off + 8], buf[off + 9], buf[off + 10], buf[off + 11]]);
            if (flags & libc::IFF_UP) == 0 || (flags & libc::IFF_LOOPBACK) != 0 {
                off += msglen;
                continue;
            }
            let idx = u16::from_ne_bytes([buf[off + 12], buf[off + 13]]) as u32;
            let if_type = buf[off + 32];
            let rx = u64::from_ne_bytes(buf[off + 96..off + 104].try_into().unwrap());
            let tx = u64::from_ne_bytes(buf[off + 104..off + 112].try_into().unwrap());
            let mut name_buf = [0 as c_char; libc::IF_NAMESIZE + 1];
            let ptr = unsafe { libc::if_indextoname(idx, name_buf.as_mut_ptr()) };
            if !ptr.is_null() {
                let raw_name = unsafe { CStr::from_ptr(name_buf.as_ptr()) }.to_string_lossy();
                if let Some(chosen) = chosen_filter {
                    if !is_counted_nic(&raw_name, flags, if_type, chosen) {
                        off += msglen;
                        continue;
                    }
                }
                out.push(NicMeta {
                    name: raw_name.into_owned(),
                    flags,
                    if_type,
                    rx,
                    tx,
                });
            }
        }
        off += msglen;
    }
    out
}

fn read_all_nics_iflist2() -> Vec<NicMeta> {
    let mut buf = Vec::new();
    read_all_nics_iflist2_into(&mut buf, None)
}

fn active_ip_interface_names() -> HashSet<String> {
    let mut set = HashSet::new();
    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut ifap) } != 0 || ifap.is_null() {
        return set;
    }
    let mut cur = ifap;
    while !cur.is_null() {
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        let flags = ifa.ifa_flags as i32;
        if (flags & (libc::IFF_UP | libc::IFF_RUNNING)) != (libc::IFF_UP | libc::IFF_RUNNING)
            || (flags & libc::IFF_LOOPBACK) != 0
            || ifa.ifa_addr.is_null()
            || ifa.ifa_name.is_null()
        {
            continue;
        }
        let family = unsafe { (*ifa.ifa_addr).sa_family } as i32;
        if family == libc::AF_INET || family == libc::AF_INET6 {
            let name = unsafe { CStr::from_ptr(ifa.ifa_name) }
                .to_string_lossy()
                .into_owned();
            set.insert(name);
        }
    }
    unsafe { libc::freeifaddrs(ifap) };
    set
}

pub fn is_counted_nic(name: &str, flags: i32, if_type: u8, chosen: &[String]) -> bool {
    let is_up = (flags & libc::IFF_UP) != 0;
    let is_loopback = (flags & libc::IFF_LOOPBACK) != 0;
    if !is_up || is_loopback {
        return false;
    }
    if !chosen.is_empty() {
        return chosen.iter().any(|c| c.eq_ignore_ascii_case(name));
    }
    // Ethernet / Wi-Fi / IEEE802.3 (IFT_ETHER = 6, IFT_IEEE80211 = 71, IFT_GIGABITETHERNET = 117)
    if !matches!(if_type, 6 | 71 | 117) {
        return false;
    }
    if name.starts_with("docker")
        || name.starts_with("veth")
        || name.starts_with("br-")
        || name.starts_with("virbr")
        || name.starts_with("utun")
        || name.starts_with("awdl")
        || name.starts_with("llw")
    {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    !(lower.contains("virtual")
        || lower.contains("vmware")
        || lower.contains("bluetooth")
        || name.contains("TAP"))
}

pub fn list_network_adapters() -> Vec<NetworkAdapterInfo> {
    let active = active_ip_interface_names();
    let mut out = Vec::new();
    for nic in read_all_nics_iflist2() {
        if !active.contains(&nic.name) {
            continue;
        }
        if (nic.flags & libc::IFF_UP) == 0 || (nic.flags & libc::IFF_LOOPBACK) != 0 {
            continue;
        }
        let auto = is_counted_nic(&nic.name, nic.flags, nic.if_type, &[]);
        out.push(NetworkAdapterInfo {
            name: nic.name.clone(),
            description: nic.name,
            auto,
        });
    }
    out
}

fn read_net_bytes(buf: &mut Vec<u8>, chosen: &[String]) -> HashMap<String, NetTotals> {
    let active = active_ip_interface_names();
    let mut map = HashMap::new();
    for nic in read_all_nics_iflist2_into(buf, Some(chosen)) {
        if !active.contains(&nic.name) {
            continue;
        }
        map.insert(
            nic.name,
            NetTotals {
                rx: nic.rx,
                tx: nic.tx,
            },
        );
    }
    map
}

fn network_rates(
    before: &HashMap<String, NetTotals>,
    after: &HashMap<String, NetTotals>,
    seconds: f64,
) -> (f64, f64) {
    let mut rx_delta = 0u64;
    let mut tx_delta = 0u64;
    for (name, now) in after {
        if let Some(prev) = before.get(name) {
            if now.rx >= prev.rx {
                rx_delta += now.rx - prev.rx;
            }
            if now.tx >= prev.tx {
                tx_delta += now.tx - prev.tx;
            }
        }
    }
    (rx_delta as f64 / seconds, tx_delta as f64 / seconds)
}

pub fn listed_volume(path: &str) -> bool {
    !path.is_empty()
        && (path == "/" || path.starts_with("/Volumes/"))
        && !path.contains("docker")
        && !path.contains("/wsl")
}

pub fn read_disks() -> Vec<DiskInfo> {
    let mut paths = vec!["/".to_string()];
    if let Ok(entries) = std::fs::read_dir("/Volumes") {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                paths.push(p.to_string_lossy().into_owned());
            }
        }
    }

    let mut seen_sizes: HashSet<(u64, u64)> = HashSet::new();
    let mut disks = Vec::new();
    for path in paths {
        if !listed_volume(&path) {
            continue;
        }
        let Ok(cpath) = CString::new(path.as_str()) else {
            continue;
        };
        let mut vfs: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(cpath.as_ptr(), &mut vfs) } != 0 {
            continue;
        }
        let block = if vfs.f_frsize > 0 {
            vfs.f_frsize as u64
        } else {
            vfs.f_bsize as u64
        };
        let total = (vfs.f_blocks as u64).saturating_mul(block);
        let free = (vfs.f_bavail as u64).saturating_mul(block);
        if total <= (2 * 1024 * 1024 * 1024) {
            continue;
        }
        if !seen_sizes.insert((total, free >> 30)) {
            continue;
        }
        let label = if path == "/" {
            "/".to_string()
        } else {
            Path::new(&path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&path)
                .to_string()
        };
        let used_gb = ((total.saturating_sub(free) as f64) / GB).round();
        let total_gb = ((total as f64) / GB).round();
        disks.push(DiskInfo {
            name: label,
            used_gb,
            total_gb,
        });
        if disks.len() >= MAX_DISKS {
            break;
        }
    }
    disks
}

pub fn read_ioaccelerator_gpus(total_mem_bytes: f64) -> Vec<GpuInfo> {
    let mut out = Vec::new();
    let Ok(name) = CString::new("IOAccelerator") else {
        return out;
    };
    let mut iter: u32 = 0;
    let rc = unsafe { IOServiceGetMatchingServices(0, IOServiceMatching(name.as_ptr()), &mut iter) };
    if rc != 0 || iter == 0 {
        return out;
    }

    loop {
        let obj = unsafe { IOIteratorNext(iter) };
        if obj == 0 {
            break;
        }
        let mut props: *const c_void = std::ptr::null();
        if unsafe { IORegistryEntryCreateCFProperties(obj, &mut props, std::ptr::null(), 0) } == 0
            && !props.is_null()
        {
            unsafe {
                let perf = cfdict_get_dict(props, "PerformanceStatistics");
                if !perf.is_null() {
                    if let Some(util) = cfdict_get_f64(perf, "Device Utilization %")
                        .or_else(|| cfdict_get_i64(perf, "Device Utilization %").map(|v| v as f64))
                    {
                        let model = cfdict_get_string(props, "model")
                            .unwrap_or_else(|| "Apple GPU".to_string());
                        let io_class = cfdict_get_string(props, "IOClass").unwrap_or_default();
                        let vid_bytes = cfdict_get_i64(perf, "inUseVidMemoryBytes")
                            .or_else(|| cfdict_get_f64(perf, "inUseVidMemoryBytes").map(|v| v as i64));

                        if let Some(vb) = vid_bytes {
                            let vendor = if io_class.starts_with("AMD") {
                                Some("amd".to_string())
                            } else if io_class.starts_with("Intel") {
                                Some("intel".to_string())
                            } else {
                                None
                            };
                            let stat = |k: &str| {
                                cfdict_get_f64(perf, k)
                                    .or_else(|| cfdict_get_i64(perf, k).map(|v| v as f64))
                                    .filter(|&v| v > 0.0)
                            };
                            out.push(GpuInfo {
                                name: model,
                                util: Some(util),
                                temp: stat("Temperature(C)"),
                                power: stat("Total Power(W)"),
                                vram_used: Some(((vb as f64 / GB) * 10.0).round() / 10.0),
                                fan: stat("Fan Speed(%)"),
                                clock: stat("Core Clock(MHz)"),
                                integrated: vendor.as_deref() == Some("intel"),
                                vendor,
                                source: Some("ioreg".to_string()),
                                mem_clock: stat("Memory Clock(MHz)"),
                                fan_rpm: stat("Fan Speed(RPM)"),
                                ..Default::default()
                            });
                        } else {
                            let alloc = cfdict_get_i64(perf, "Alloc system memory")
                                .or_else(|| cfdict_get_f64(perf, "Alloc system memory").map(|v| v as i64));
                            let shared_used =
                                alloc.map(|a| ((a as f64 / GB) * 10.0).round() / 10.0);
                            let shared_total = if total_mem_bytes > 0.0 {
                                Some(((total_mem_bytes / GB) * 10.0).round() / 10.0)
                            } else {
                                None
                            };
                            out.push(GpuInfo {
                                name: model,
                                util: Some(util),
                                vram_used: shared_used,
                                vram_total: shared_total,
                                vendor: Some("apple".to_string()),
                                source: Some("ioreg".to_string()),
                                integrated: true,
                                ..Default::default()
                            });
                        }
                    }
                }
                crate::sys_ffi::CFRelease(props);
            }
        }
        unsafe { IOObjectRelease(obj) };
    }
    unsafe { IOObjectRelease(iter) };
    out
}

// ---------------------------------------------------------------------------
// PingMonitor using unprivileged Darwin SOCK_DGRAM + IPPROTO_ICMP
// ---------------------------------------------------------------------------

pub struct PingMonitor {
    cfg: ConfigStore,
    snap: RwLock<Option<PingSnapshot>>,
    inner: Mutex<PingInner>,
}

struct PingInner {
    host: Option<String>,
    samples: VecDeque<Option<f64>>,
    seq: u16,
}

impl PingMonitor {
    pub const DEFAULT_HOST: &'static str = "1.1.1.1";

    pub fn new(cfg: ConfigStore) -> Arc<Self> {
        Arc::new(Self {
            cfg,
            snap: RwLock::new(None),
            inner: Mutex::new(PingInner {
                host: None,
                samples: VecDeque::with_capacity(64),
                seq: 0,
            }),
        })
    }

    pub fn snapshot(&self) -> Option<PingSnapshot> {
        let current_host = self.cfg.get().ping.host;
        let snap = self.snap.read().unwrap().clone()?;
        if Some(snap.host.as_str()) == current_host.as_deref() {
            Some(snap)
        } else {
            None
        }
    }

    pub fn record_sample(&self, host: &str, ms: Option<f64>) {
        let mut st = self.inner.lock().unwrap();
        if st.host.as_deref() != Some(host) {
            st.host = Some(host.to_string());
            st.samples.clear();
        }
        st.samples.push_back(ms);
        while st.samples.len() > 60 {
            st.samples.pop_front();
        }
        let count = st.samples.len();
        let ok: Vec<f64> = st.samples.iter().flatten().copied().collect();
        let avg_ms = if ok.is_empty() {
            None
        } else {
            let avg = ok.iter().sum::<f64>() / ok.len() as f64;
            Some((avg * 10.0).round() / 10.0)
        };
        let lost = count - ok.len();
        let loss_pct = ((100.0 * lost as f64 / count as f64) * 10.0).round() / 10.0;
        *self.snap.write().unwrap() = Some(PingSnapshot {
            host: host.to_string(),
            ms,
            avg_ms,
            loss_pct,
        });
    }

    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                let host = self
                    .cfg
                    .get()
                    .ping
                    .host
                    .as_deref()
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if host.is_empty() {
                    {
                        let mut st = self.inner.lock().unwrap();
                        st.host = None;
                        st.samples.clear();
                    }
                    *self.snap.write().unwrap() = None;
                } else {
                    let seq = {
                        let mut st = self.inner.lock().unwrap();
                        if st.host.as_deref() != Some(host.as_str()) {
                            st.host = Some(host.clone());
                            st.samples.clear();
                            *self.snap.write().unwrap() = None;
                        }
                        st.seq = st.seq.wrapping_add(1);
                        st.seq
                    };
                    let target = host.clone();
                    let ms = tokio::task::spawn_blocking(move || icmp_ping_once(&target, seq))
                        .await
                        .ok()
                        .flatten();
                    self.record_sample(&host, ms);
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        })
    }
}

fn resolve_ipv4(host: &str) -> Option<Ipv4Addr> {
    if let Ok(ip) = host.parse::<Ipv4Addr>() {
        return Some(ip);
    }
    (host, 0u16)
        .to_socket_addrs()
        .ok()?
        .find_map(|sa| match sa {
            SocketAddr::V4(v4) => Some(*v4.ip()),
            SocketAddr::V6(_) => None,
        })
}

fn icmp_checksum(data: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    let mut i = 0;
    while i + 1 < data.len() {
        sum += u16::from_be_bytes([data[i], data[i + 1]]) as u32;
        i += 2;
    }
    if i < data.len() {
        sum += (data[i] as u32) << 8;
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

fn icmp_ping_once(host: &str, seq: u16) -> Option<f64> {
    let ip: IpAddr = IpAddr::V4(resolve_ipv4(host)?);
    let IpAddr::V4(v4) = ip else {
        return None;
    };

    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, libc::IPPROTO_ICMP) };
    if fd < 0 {
        return None;
    }
    struct FdGuard(i32);
    impl Drop for FdGuard {
        fn drop(&mut self) {
            unsafe { libc::close(self.0) };
        }
    }
    let guard = FdGuard(fd);

    let ident = (std::process::id() & 0xFFFF) as u16;
    let mut pkt = [0u8; 16];
    pkt[0] = 8; // Echo Request
    pkt[1] = 0;
    pkt[4..6].copy_from_slice(&ident.to_be_bytes());
    pkt[6..8].copy_from_slice(&seq.to_be_bytes());
    pkt[8..16].copy_from_slice(b"hyperdck");
    let csum = icmp_checksum(&pkt);
    pkt[2..4].copy_from_slice(&csum.to_be_bytes());

    let sa = libc::sockaddr_in {
        sin_len: std::mem::size_of::<libc::sockaddr_in>() as u8,
        sin_family: libc::AF_INET as u8,
        sin_port: 0,
        sin_addr: libc::in_addr {
            s_addr: u32::from_ne_bytes(v4.octets()),
        },
        sin_zero: [0; 8],
    };

    let start = Instant::now();
    let sent = unsafe {
        libc::sendto(
            guard.0.as_raw_fd(),
            pkt.as_ptr().cast::<c_void>(),
            pkt.len(),
            0,
            (&sa as *const libc::sockaddr_in).cast::<libc::sockaddr>(),
            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
        )
    };
    if sent < 0 {
        return None;
    }

    let deadline = start + Duration::from_millis(2000);
    let mut buf = [0u8; 256];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        let mut pfd = libc::pollfd {
            fd: guard.0,
            events: libc::POLLIN,
            revents: 0,
        };
        let prc = unsafe { libc::poll(&mut pfd, 1, remaining.as_millis().min(2000) as i32) };
        if prc <= 0 {
            return None;
        }
        let n = unsafe { libc::recv(guard.0, buf.as_mut_ptr().cast::<c_void>(), buf.len(), 0) };
        if n <= 0 {
            return None;
        }
        let slice = &buf[..n as usize];
        // Darwin SOCK_DGRAM ICMP may include 20-byte IP header or start directly at ICMP header
        let icmp = if slice.len() >= 28 && (slice[0] >> 4) == 4 {
            let ihl = ((slice[0] & 0x0F) as usize) * 4;
            if slice.len() > ihl {
                &slice[ihl..]
            } else {
                continue;
            }
        } else {
            slice
        };
        if icmp.len() >= 8 && icmp[0] == 0 {
            let r_seq = u16::from_be_bytes([icmp[6], icmp[7]]);
            if r_seq == seq {
                let ms = start.elapsed().as_secs_f64() * 1000.0;
                return Some((ms * 10.0).round() / 10.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counted_nic_filters_virtual_and_honors_chosen() {
        let up_ether = libc::IFF_UP;
        assert!(is_counted_nic("en0", up_ether, 6, &[]));
        assert!(!is_counted_nic("utun3", up_ether, 6, &[]));
        assert!(!is_counted_nic("awdl0", up_ether, 6, &[]));
        assert!(!is_counted_nic("llw0", up_ether, 6, &[]));
        assert!(!is_counted_nic("lo0", up_ether | libc::IFF_LOOPBACK, 6, &[]));
        assert!(is_counted_nic(
            "utun4",
            up_ether,
            53,
            &["utun4".to_string()]
        ));
    }

    #[test]
    fn live_mach_and_ioaccelerator_reads_on_macos() {
        let (idle, total) = read_cpu_times();
        assert!(total > 0);
        assert!(idle <= total);
        let mem_total = sysctl_u64("hw.memsize").unwrap_or(0);
        let (used, tot) = read_memory_bytes(mem_total, mach_page_size());
        assert!(tot > 0);
        assert!(used > 0 && used <= tot);
        assert!(!read_disks().is_empty());
        // Headless CI macOS VMs may not expose an IOAccelerator device.
        for g in read_ioaccelerator_gpus(mem_total as f64) {
            assert!(!g.name.is_empty());
        }
    }
}

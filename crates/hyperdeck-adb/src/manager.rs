use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, Mutex as AsyncMutex, Notify};

use hyperdeck_core::config::ConfigStore;
use hyperdeck_core::paths::{now_unix_ms, write_private_atomic};
use hyperdeck_core::security::{
    AndroidCompanionSpec, UsbLink, ANDROID_COMPANIONS,
};
use hyperdeck_core::state::{BatteryTracker, PhonePresence};
use hyperdeck_core::traits::SessionLockProvider;

use crate::protocol::{
    adb_server_addr, connect_and_request, find_adb, parse_track_devices, query_devices,
    query_devices_l, read_length_prefixed, reverse_forward, reverse_killforward, reverse_list,
    shell, start_adb_server_once,
};

pub const PANEL_ACTIVITY: &str = "com.prabhat.hyperdeck.panel/.MainActivity";
const RULE: &str = "tcp:8765";
const KEY_RETRY_MS: u128 = 30_000;
const KEY_REFRESH_MS: u128 = 120_000;
const QUIET_AFTER_RESTART_MS: i64 = 120_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Handoff {
    until: i64,
    serials: Vec<String>,
}

struct AdbInner {
    devices: Vec<String>,
    all_devices: Vec<String>,
    missing_app: Vec<String>,
    reverse_set: HashSet<String>,
    sdk: HashMap<String, i32>,
    transport: HashMap<String, String>,
    set_here: HashMap<String, i32>,
    pending: HashSet<String>,
    key_tried_at: HashMap<String, Instant>,
    old_app: HashSet<String>,
    home_set: HashSet<String>,
    awake_set: HashSet<String>,
    seen: HashSet<String>,
    quiet: HashSet<String>,
    quiet_until: Option<Instant>,
    originals: HashMap<String, String>,
    last_state_log: String,
    last_problem: Option<String>,
    standby_no_serial_logged: bool,
    applied_screen: HashMap<String, bool>,
    companions: HashMap<String, &'static AndroidCompanionSpec>,
}

#[derive(Clone)]
pub struct AdbReverse {
    cfg: ConfigStore,
    usb: Arc<UsbLink>,
    presence: Arc<PhonePresence>,
    batteries: Arc<BatteryTracker>,
    lock_provider: Option<Arc<dyn SessionLockProvider>>,
    originals_path: PathBuf,
    handoff_path: PathBuf,
    inner: Arc<RwLock<AdbInner>>,
    round_lock: Arc<AsyncMutex<()>>,
    stopping: Arc<AtomicBool>,
    wake_reconcile: Arc<Notify>,
    state_changed_tx: broadcast::Sender<()>,
}

impl AdbReverse {
    pub fn new(
        cfg: ConfigStore,
        usb: Arc<UsbLink>,
        presence: Arc<PhonePresence>,
        batteries: Arc<BatteryTracker>,
        lock_provider: Option<Arc<dyn SessionLockProvider>>,
    ) -> Self {
        let originals_path = cfg.data_dir().join("standby-originals.json");
        let handoff_path = cfg.data_dir().join("usb-handoff.json");
        let originals = load_originals(&originals_path);
        let (state_changed_tx, _) = broadcast::channel(32);

        let mut inner = AdbInner {
            devices: Vec::new(),
            all_devices: Vec::new(),
            missing_app: Vec::new(),
            reverse_set: HashSet::new(),
            sdk: HashMap::new(),
            transport: HashMap::new(),
            set_here: HashMap::new(),
            pending: HashSet::new(),
            key_tried_at: HashMap::new(),
            old_app: HashSet::new(),
            home_set: HashSet::new(),
            awake_set: HashSet::new(),
            seen: HashSet::new(),
            quiet: HashSet::new(),
            quiet_until: None,
            originals,
            last_state_log: String::new(),
            last_problem: None,
            standby_no_serial_logged: false,
            applied_screen: HashMap::new(),
            companions: HashMap::new(),
        };
        take_handoff(&handoff_path, &mut inner, now_unix_ms());

        Self {
            cfg,
            usb,
            presence,
            batteries,
            lock_provider,
            originals_path,
            handoff_path,
            inner: Arc::new(RwLock::new(inner)),
            round_lock: Arc::new(AsyncMutex::new(())),
            stopping: Arc::new(AtomicBool::new(false)),
            wake_reconcile: Arc::new(Notify::new()),
            state_changed_tx,
        }
    }

    fn target_rule(&self) -> String {
        format!("tcp:{}", self.usb.port)
    }

    pub fn connected(&self) -> bool {
        !self.inner.read().unwrap().devices.is_empty()
    }

    pub fn devices(&self) -> Vec<String> {
        self.inner.read().unwrap().devices.clone()
    }

    pub fn all_devices(&self) -> Vec<String> {
        self.inner.read().unwrap().all_devices.clone()
    }

    pub fn missing_app(&self) -> Vec<String> {
        self.inner.read().unwrap().missing_app.clone()
    }

    pub fn usb_problem(&self) -> Option<String> {
        self.batteries.usb_problem(self.connected())
    }

    pub fn poke_reconcile(&self) {
        self.wake_reconcile.notify_one();
    }

    pub fn subscribe_state_changed(&self) -> broadcast::Receiver<()> {
        self.state_changed_tx.subscribe()
    }

    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        let track_self = self.clone();
        tokio::spawn(async move {
            track_self.track_devices_loop().await;
        });

        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(4));
            loop {
                tokio::select! {
                    _ = interval.tick() => {}
                    _ = self.wake_reconcile.notified() => {}
                }
                if self.stopping.load(Ordering::Acquire) {
                    break;
                }
                let _guard = self.round_lock.lock().await;
                if self.stopping.load(Ordering::Acquire) {
                    break;
                }
                if let Err(e) = self.ensure_round().await {
                    self.report_state(&format!("adb error: {}", e));
                }
            }
        })
    }

    async fn track_devices_loop(&self) {
        let mut server_started_once = false;
        while !self.stopping.load(Ordering::Acquire) {
            let Some(addr) = adb_server_addr() else {
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            };
            match connect_and_request(addr, "host:track-devices", Duration::from_secs(4)).await {
                Ok(mut stream) => {
                    server_started_once = true;
                    while !self.stopping.load(Ordering::Acquire) {
                        match read_length_prefixed(&mut stream).await {
                            Ok(payload) => {
                                let attached = parse_track_devices(&payload);
                                tracing::debug!("adb track-devices update: {:?}", attached);
                                self.wake_reconcile.notify_one();
                            }
                            Err(_) => break,
                        }
                    }
                }
                Err(_) => {
                    if !server_started_once {
                        if let Some(adb_bin) = find_adb(self.cfg.get().adb_path.as_deref()) {
                            server_started_once = true;
                            let _ = start_adb_server_once(&adb_bin).await;
                        }
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    pub async fn ensure_round(&self) -> anyhow::Result<()> {
        let Some(addr) = adb_server_addr() else {
            self.report_state("adb server address unavailable");
            return Ok(());
        };
        let cfg = self.cfg.get();
        let listed = match query_devices(addr).await {
            Ok(d) => d,
            Err(_) => {
                // Attempt starting local adb server once if binary is available
                if let Some(adb_bin) = find_adb(cfg.adb_path.as_deref()) {
                    if start_adb_server_once(&adb_bin).await {
                        match query_devices(addr).await {
                            Ok(d) => d,
                            Err(e) => {
                                self.set_devices(&[]);
                                return Err(e.into());
                            }
                        }
                    } else {
                        self.set_devices(&[]);
                        self.report_state("adb server unavailable");
                        return Ok(());
                    }
                } else {
                    self.set_devices(&[]);
                    self.report_state("adb not found: run 'brew install android-platform-tools' or set adbPath in the settings");
                    return Ok(());
                }
            }
        };

        let devices: Vec<String> = listed
            .iter()
            .filter(|d| cfg.uses_usb_device(d))
            .cloned()
            .collect();

        let ignored: Vec<String> = {
            let mut inner = self.inner.write().unwrap();
            inner.all_devices = listed.clone();
            inner.set_here.retain(|k, _| listed.contains(k));
            listed
                .iter()
                .filter(|d| {
                    cfg.ignored_device_serials.contains(d)
                        && (inner.set_here.contains_key(*d)
                            || inner.reverse_set.contains(*d)
                            || inner.pending.contains(*d))
                })
                .cloned()
                .collect()
        };

        self.set_devices(&devices);

        {
            let mut inner = self.inner.write().unwrap();
            inner.seen.retain(|d| devices.contains(d));
            inner.key_tried_at.retain(|d, _| devices.contains(d));
            inner.old_app.retain(|d| devices.contains(d));
            inner.missing_app.retain(|d| devices.contains(d));
            inner.companions.retain(|d, _| devices.contains(d));
        }
        self.usb.retain(&devices);

        for d in ignored {
            if self.remove_owned_rule(addr, &d).await {
                self.forget_rule(&d);
            }
        }

        let refresh_keys = self.usb.take_unknown_key();
        let problem = self.usb_problem();
        {
            let mut inner = self.inner.write().unwrap();
            if problem != inner.last_problem {
                inner.last_problem = problem.clone();
                if let Some(ref p) = problem {
                    tracing::warn!("USB: {}", p);
                } else if !devices.is_empty() {
                    tracing::info!("USB: the phone is back on USB");
                }
            }
        }

        let restore_targets: Vec<String> = {
            let inner = self.inner.read().unwrap();
            inner
                .all_devices
                .iter()
                .filter(|d| inner.originals.contains_key(*d) && !self.standby_on(d))
                .cloned()
                .collect()
        };
        for d in restore_targets {
            self.restore_stay_on(addr, &d).await;
        }

        if devices.is_empty() {
            self.report_state("no phone connected, waiting...");
            return Ok(());
        }

        let mut unreachable = HashSet::new();
        let mut transports: Option<HashMap<String, String>> = None;

        for d in &devices {
            let mut sdk = self.inner.read().unwrap().sdk.get(d).copied();
            if sdk.is_none() {
                match shell(addr, d, "getprop ro.build.version.sdk").await {
                    Ok(answer) => {
                        if let Ok(parsed) = answer.trim().parse::<i32>() {
                            self.inner.write().unwrap().sdk.insert(d.clone(), parsed);
                            sdk = Some(parsed);
                        }
                    }
                    Err(e) => {
                        tracing::warn!("{}: could not read the Android version ({})", d, e);
                        unreachable.insert(d.clone());
                        continue;
                    }
                }
            }

            let sdk_val = sdk.unwrap_or(0);
            let listable = sdk_val <= 0 || sdk_val > 23;
            let mut list = String::new();
            if listable {
                match reverse_list(addr, d).await {
                    Ok(l) => list = l,
                    Err(e) => {
                        tracing::warn!("{}: could not list adb reverse rules ({})", d, e);
                        unreachable.insert(d.clone());
                        continue;
                    }
                }
            } else {
                if transports.is_none() {
                    transports = query_devices_l(addr).await.ok();
                }
                if let Some(ref tr_map) = transports {
                    if let Some(now_tid) = tr_map.get(d) {
                        let mut inner = self.inner.write().unwrap();
                        if inner.transport.get(d) != Some(now_tid) {
                            inner.reverse_set.remove(d);
                            inner.set_here.remove(d);
                        }
                    }
                }
            }

            let ruled = if listable {
                self.has_own_rule(&list)
            } else {
                self.inner.read().unwrap().reverse_set.contains(d)
            };
            let window = if self.usb.has_key(d) && !refresh_keys {
                KEY_REFRESH_MS
            } else {
                KEY_RETRY_MS
            };
            let keyed = self.key_asked_recently(d, window);
            let is_missing = self.inner.read().unwrap().missing_app.contains(d);

            if ruled && keyed && !is_missing {
                self.light_if_new(addr, d, "phone reconnected").await;
                continue;
            }

            let mut detected_companion: Option<&'static AndroidCompanionSpec> = None;
            for spec in &ANDROID_COMPANIONS {
                if shell(addr, d, &format!("pm path {}", spec.package))
                    .await
                    .map(|o| o.contains("package:"))
                    .unwrap_or(false)
                {
                    detected_companion = Some(spec);
                    break;
                }
            }
            let installed = detected_companion.is_some();
            let prev_companion = {
                let mut inner = self.inner.write().unwrap();
                let prev = inner.companions.get(d).map(|c| c.package);
                if let Some(spec) = detected_companion {
                    inner.companions.insert(d.clone(), spec);
                    inner.missing_app.retain(|x| x != d);
                } else {
                    inner.companions.remove(d);
                    if !inner.missing_app.contains(d) {
                        inner.missing_app.push(d.clone());
                    }
                }
                prev
            };
            if let Some(spec) = detected_companion {
                if prev_companion != Some(spec.package) {
                    self.inner.write().unwrap().key_tried_at.remove(d);
                    self.inner.write().unwrap().home_set.remove(d);
                }
            }
            if !installed {
                self.report_state(&format!(
                    "{}: the HyperDeck companion app is not installed (Settings › General › Install the phone app)",
                    d
                ));
                continue;
            }
            let companion = detected_companion.unwrap();

            if !keyed || prev_companion != Some(companion.package) {
                self.read_key(addr, d, companion).await;
            }
            if ruled {
                self.light_if_new(addr, d, "phone reconnected").await;
                continue;
            }

            let moved = has_any_rule(&list);
            if self.stopping.load(Ordering::Acquire) {
                return Ok(());
            }

            self.inner.write().unwrap().pending.insert(d.clone());
            let fwd_res = reverse_forward(addr, d, RULE, &self.target_rule()).await;
            {
                let mut inner = self.inner.write().unwrap();
                inner.pending.remove(d);
                if fwd_res.is_ok() {
                    inner.reverse_set.insert(d.clone());
                    inner.set_here.insert(d.clone(), sdk_val);
                    if let Some(ref tr_map) = transports {
                        if let Some(t) = tr_map.get(d) {
                            inner.transport.insert(d.clone(), t.clone());
                        }
                    }
                }
            }
            if let Err(e) = fwd_res {
                return Err(e.into());
            }

            if moved {
                tracing::info!("{}: adb reverse moved to this agent", d);
                self.light_if_new(addr, d, "phone reconnected").await;
                continue;
            }

            let is_quiet = {
                let mut inner = self.inner.write().unwrap();
                let still_quiet = inner
                    .quiet_until
                    .is_some_and(|until| Instant::now() < until);
                still_quiet && inner.quiet.remove(d)
            };
            if is_quiet {
                tracing::info!("{}: adb reverse set again after the adb server restart", d);
                self.inner.write().unwrap().seen.insert(d.clone());
                continue;
            }

            if cfg.display.follow_computer_lock && cfg!(target_os = "macos") {
                let _ = self.sync_session(true).await;
            } else if cfg.display.open_on_connect {
                self.light_panel(addr, d, "adb reverse set up").await;
            } else {
                tracing::info!("{}: adb reverse set up", d);
            }
            self.inner.write().unwrap().seen.insert(d.clone());
        }

        if cfg.display.home_screen {
            let candidates: Vec<(String, &'static str)> = {
                let inner = self.inner.read().unwrap();
                devices
                    .iter()
                    .filter(|d| !inner.home_set.contains(*d) && !unreachable.contains(*d))
                    .filter_map(|d| {
                        let alias = inner.companions.get(d.as_str())?.home_alias;
                        Some((d.clone(), alias))
                    })
                    .collect()
            };
            for (d, home_alias) in candidates {
                if let Ok(r) = shell(
                    addr,
                    &d,
                    &format!("cmd package set-home-activity {}", home_alias),
                )
                .await
                {
                    if r.contains("Success") {
                        self.inner.write().unwrap().home_set.insert(d.clone());
                        tracing::info!("{}: HyperDeck panel is now the home app", d);
                    }
                }
            }
        } else {
            self.inner.write().unwrap().home_set.clear();
        }

        let keep_awake = cfg.display.keep_awake;
        let serial_set = cfg
            .device_serial
            .as_deref()
            .is_some_and(|s| !s.is_empty());
        let standby = cfg.display.standby != "off" && serial_set;
        {
            let mut inner = self.inner.write().unwrap();
            if cfg.display.standby != "off" && !serial_set {
                if !inner.standby_no_serial_logged {
                    tracing::warn!(
                        "Standby is on but no phone is chosen (deviceSerial): standby does nothing until one is"
                    );
                    inner.standby_no_serial_logged = true;
                }
            } else {
                inner.standby_no_serial_logged = false;
            }
        }

        let stay_on = if standby { "0" } else { "7" };
        if keep_awake {
            for d in &devices {
                let tag = format!("{}:{}:on", d, stay_on);
                let skip = {
                    let inner = self.inner.read().unwrap();
                    inner.awake_set.contains(&tag)
                        || inner.missing_app.contains(d)
                        || unreachable.contains(d)
                };
                if skip {
                    continue;
                }
                let _ = shell(addr, d, "settings put secure screensaver_enabled 0").await;
                let _ = shell(addr, d, "settings put secure screensaver_activate_on_dock 0").await;
                let _ = shell(addr, d, "settings put secure screensaver_activate_on_sleep 0").await;
                if !standby || self.remember_stay_on(addr, d).await {
                    if shell(
                        addr,
                        d,
                        &format!("settings put global stay_on_while_plugged_in {}", stay_on),
                    )
                    .await
                    .is_ok()
                    {
                        self.inner.write().unwrap().awake_set.insert(tag);
                        tracing::info!("{}: screen saver off, stay_on_while_plugged_in={}", d, stay_on);
                    }
                }
            }
        } else if standby {
            for d in &devices {
                let tag = format!("{}:{}:off", d, stay_on);
                let skip = {
                    let inner = self.inner.read().unwrap();
                    inner.awake_set.contains(&tag)
                        || inner.missing_app.contains(d)
                        || unreachable.contains(d)
                };
                if skip {
                    continue;
                }
                if self.remember_stay_on(addr, d).await {
                    if shell(
                        addr,
                        d,
                        &format!("settings put global stay_on_while_plugged_in {}", stay_on),
                    )
                    .await
                    .is_ok()
                    {
                        self.inner.write().unwrap().awake_set.insert(tag);
                        tracing::info!(
                            "{}: standby cleared stay_on_while_plugged_in (keep awake off)",
                            d
                        );
                    }
                }
            }
        } else {
            self.inner.write().unwrap().awake_set.clear();
        }

        let expected_tags: HashSet<String> = devices
            .iter()
            .map(|d| format!("{}:{}:{}", d, stay_on, if keep_awake { "on" } else { "off" }))
            .collect();
        self.inner
            .write()
            .unwrap()
            .awake_set
            .retain(|k| expected_tags.contains(k));

        self.report_state(&format!("phone connected: {}", devices.join(", ")));
        Ok(())
    }

    fn companion_activity(&self, device: &str) -> &'static str {
        self.inner
            .read()
            .unwrap()
            .companions
            .get(device)
            .map(|c| c.main_activity)
            .unwrap_or(PANEL_ACTIVITY)
    }

    async fn read_key(&self, addr: SocketAddr, d: &str, companion: &AndroidCompanionSpec) {
        self.inner
            .write()
            .unwrap()
            .key_tried_at
            .insert(d.to_string(), Instant::now());
        let dump = shell(addr, d, &format!("dumpsys package {}", companion.package))
            .await
            .unwrap_or_default();
        let key = if UsbLink::owns_key_provider_for(&dump, companion.package) {
            shell(addr, d, &format!("content query --uri {}", companion.key_uri))
                .await
                .ok()
                .and_then(|out| UsbLink::parse_key(&out))
        } else {
            None
        };
        if let Some(k) = key {
            let _ = shell(
                addr,
                d,
                &format!(
                    "content insert --uri {} --bind fp:s:{}",
                    companion.pin_uri, self.usb.pin
                ),
            )
            .await;
            self.usb.set_key(d, &k);
            self.inner.write().unwrap().old_app.remove(d);
            return;
        }
        self.usb.forget(d);
        let first_warn = self.inner.write().unwrap().old_app.insert(d.to_string());
        if first_warn {
            tracing::warn!(
                "{}: the companion app on the phone is too old for this agent's USB connection; update it from the settings page",
                d
            );
            if let Some(ver) = UsbLink::parse_version_name(&dump) {
                self.presence.set_android_version_if_unset(&ver);
            }
        }
    }

    fn key_asked_recently(&self, d: &str, window_ms: u128) -> bool {
        self.inner
            .read()
            .unwrap()
            .key_tried_at
            .get(d)
            .is_some_and(|at| at.elapsed().as_millis() < window_ms)
    }

    fn standby_on(&self, device: &str) -> bool {
        let c = self.cfg.get();
        c.display.standby != "off"
            && c.device_serial.as_deref() == Some(device)
            && c.uses_usb_device(device)
    }

    async fn light_if_new(&self, addr: SocketAddr, device: &str, why: &str) {
        {
            let mut inner = self.inner.write().unwrap();
            if !inner.seen.insert(device.to_string()) {
                return;
            }
        }
        if !self.standby_on(device) || !self.cfg.get().display.open_on_connect {
            return;
        }
        if self.cfg.get().display.follow_computer_lock && cfg!(target_os = "macos") {
            let _ = self.sync_session(true).await;
        } else {
            self.light_panel(addr, device, why).await;
        }
    }

    async fn light_panel(&self, addr: SocketAddr, device: &str, why: &str) {
        let standby = self.standby_on(device);
        let wake_on_unlock = self.cfg.get().display.wake_on_unlock;
        let _ = shell(addr, device, "input keyevent KEYCODE_WAKEUP").await;
        if wake_on_unlock {
            if let Ok(win) = shell(addr, device, "dumpsys window").await {
                if keyguard_showing(&win) {
                    let _ = shell(addr, device, "wm dismiss-keyguard").await;
                }
            }
        }
        let activity = self.companion_activity(device);
        let mut cmd = format!("am start -n {}", activity);
        if standby && wake_on_unlock {
            cmd.push_str(" --ez agentWake true");
        }
        let _ = shell(addr, device, &cmd).await;
        tracing::info!("{}: {}, panel opened", device, why);
    }

    pub async fn open_panel(&self) {
        let Some(addr) = adb_server_addr() else { return };
        for d in self.devices() {
            let activity = self.companion_activity(&d);
            let _ = shell(addr, &d, "input keyevent KEYCODE_WAKEUP").await;
            let _ = shell(addr, &d, &format!("am start -n {}", activity)).await;
        }
    }

    pub async fn install_apk(&self, apk_path: &Path) -> Result<usize, String> {
        let adb_bin = find_adb(self.cfg.get().adb_path.as_deref())
            .ok_or_else(|| "adb not found: install android-platform-tools or set adbPath".to_string())?;
        let mut targets = self.devices();
        if targets.is_empty() {
            targets = self.all_devices();
        }
        if targets.is_empty() {
            return Err("No connected ADB device found".to_string());
        }
        let mut installed_count = 0usize;
        for d in &targets {
            let output = tokio::process::Command::new(&adb_bin)
                .arg("-s")
                .arg(d)
                .arg("install")
                .arg("-r")
                .arg(apk_path)
                .output()
                .await
                .map_err(|e| format!("failed to run adb install: {}", e))?;
            if !output.status.success() {
                let msg = String::from_utf8_lossy(&output.stderr).trim().to_string();
                let out = String::from_utf8_lossy(&output.stdout).trim().to_string();
                return Err(format!(
                    "adb install failed on {}: {}",
                    d,
                    if !msg.is_empty() { msg } else { out }
                ));
            }
            installed_count += 1;
            let mut inner = self.inner.write().unwrap();
            inner.missing_app.retain(|x| x != d);
            inner.companions.remove(d);
            inner.key_tried_at.remove(d);
        }
        self.poke_reconcile();
        Ok(installed_count)
    }

    pub async fn sleep_phones(&self) {
        let Some(addr) = adb_server_addr() else { return };
        let _guard = self.round_lock.lock().await;
        for d in self.devices() {
            if self.stopping.load(Ordering::Acquire) {
                return;
            }
            if shell(addr, &d, "input keyevent KEYCODE_SLEEP").await.is_ok() {
                tracing::info!("{}: phone screen asleep (lock shortcut)", d);
            }
        }
    }

    pub async fn sync_session(&self, force: bool) -> bool {
        let Some(ref lp) = self.lock_provider else {
            return true;
        };
        let Some(addr) = adb_server_addr() else {
            return false;
        };
        let devices = self.devices();
        let mut available = true;
        for device in devices {
            let Some(locked) = lp.is_locked() else {
                available = false;
                self.inner.write().unwrap().applied_screen.remove(&device);
                continue;
            };
            if !force
                && self
                    .inner
                    .read()
                    .unwrap()
                    .applied_screen
                    .get(&device)
                    .copied()
                    == Some(locked)
            {
                continue;
            }
            let res = if locked {
                shell(addr, &device, "input keyevent KEYCODE_SLEEP").await
            } else {
                let activity = self.companion_activity(&device);
                let _ = shell(addr, &device, "input keyevent KEYCODE_WAKEUP").await;
                let _ = shell(addr, &device, "wm dismiss-keyguard").await;
                shell(addr, &device, &format!("am start -n {}", activity)).await
            };
            if res.is_ok() {
                self.inner
                    .write()
                    .unwrap()
                    .applied_screen
                    .insert(device.clone(), locked);
                tracing::info!(
                    "{}: phone screen {}",
                    device,
                    if locked { "asleep" } else { "awake" }
                );
            } else {
                self.inner.write().unwrap().applied_screen.remove(&device);
            }
        }
        available
    }

    pub fn reset_session(&self) {
        self.inner.write().unwrap().applied_screen.clear();
    }

    async fn remember_stay_on(&self, addr: SocketAddr, d: &str) -> bool {
        if self.inner.read().unwrap().originals.contains_key(d) {
            return true;
        }
        let Ok(raw) = shell(addr, d, "settings get global stay_on_while_plugged_in").await else {
            return false;
        };
        let v = raw.trim().to_string();
        if v != "null" && v.parse::<i32>().is_err() {
            tracing::warn!(
                "{}: could not read stay_on_while_plugged_in ({}); leaving it alone",
                d,
                v
            );
            return false;
        }
        let saved = {
            let mut inner = self.inner.write().unwrap();
            inner.originals.insert(d.to_string(), v);
            save_originals(&self.originals_path, &inner.originals)
        };
        if !saved {
            self.inner.write().unwrap().originals.remove(d);
        }
        saved
    }

    async fn restore_stay_on(&self, addr: SocketAddr, d: &str) {
        let v = {
            let inner = self.inner.read().unwrap();
            inner.originals.get(d).cloned()
        };
        let Some(v) = v else { return };
        let cmd = if v == "null" {
            "settings delete global stay_on_while_plugged_in".to_string()
        } else {
            format!("settings put global stay_on_while_plugged_in {}", v)
        };
        if shell(addr, d, &cmd).await.is_ok() {
            let mut inner = self.inner.write().unwrap();
            inner.awake_set.retain(|k| !k.starts_with(&format!("{}:", d)));
            inner.originals.remove(d);
            let _ = save_originals(&self.originals_path, &inner.originals);
            tracing::info!("{}: stay_on_while_plugged_in restored", d);
        }
    }

    pub async fn remove_own_rules_on_stop(&self) {
        self.stopping.store(true, Ordering::Release);
        let _guard = tokio::time::timeout(Duration::from_secs(2), self.round_lock.lock()).await;
        let Some(addr) = adb_server_addr() else { return };
        let phones: Vec<String> = {
            let inner = self.inner.read().unwrap();
            let mut set: HashSet<String> = inner.devices.iter().cloned().collect();
            for k in inner.set_here.keys() {
                if inner.all_devices.contains(k) {
                    set.insert(k.clone());
                }
            }
            for k in &inner.pending {
                if inner.all_devices.contains(k) {
                    set.insert(k.clone());
                }
            }
            set.into_iter().collect()
        };
        if phones.is_empty() {
            return;
        }
        let mut handed_over = Vec::new();
        for d in phones {
            if self.remove_owned_rule(addr, &d).await {
                self.forget_rule(&d);
                handed_over.push(d);
            }
        }
        if !handed_over.is_empty() {
            let handoff = Handoff {
                until: now_unix_ms() + QUIET_AFTER_RESTART_MS,
                serials: handed_over,
            };
            if let Ok(json) = serde_json::to_string(&handoff) {
                let _ = write_private_atomic(&self.handoff_path, json.as_bytes());
            }
        }
    }

    async fn remove_owned_rule(&self, addr: SocketAddr, device: &str) -> bool {
        let remembered = {
            let inner = self.inner.read().unwrap();
            let sdk = inner
                .sdk
                .get(device)
                .copied()
                .or_else(|| inner.set_here.get(device).copied())
                .unwrap_or(0);
            if sdk > 23 {
                None
            } else {
                Some(
                    inner.reverse_set.contains(device)
                        || inner.set_here.contains_key(device)
                        || inner.pending.contains(device),
                )
            }
        };
        let has_rule = match remembered {
            Some(b) => b,
            None => match reverse_list(addr, device).await {
                Ok(l) => self.has_own_rule(&l),
                Err(_) => false,
            },
        };
        if !has_rule {
            return false;
        }
        match reverse_killforward(addr, device, RULE).await {
            Ok(_) => {
                tracing::info!("{}: adb reverse removed", device);
                true
            }
            Err(e) => {
                tracing::info!("{}: could not remove adb reverse ({})", device, e);
                false
            }
        }
    }

    fn forget_rule(&self, device: &str) {
        let mut inner = self.inner.write().unwrap();
        inner.reverse_set.remove(device);
        inner.set_here.remove(device);
        inner.pending.remove(device);
    }

    fn has_own_rule(&self, list: &str) -> bool {
        let target = self.target_rule();
        list.lines().any(|line| {
            let p: Vec<&str> = line.split_whitespace().collect();
            p.len() >= 2 && p[p.len() - 2] == RULE && p[p.len() - 1] == target
        })
    }

    fn set_devices(&self, next: &[String]) {
        let changed = {
            let mut inner = self.inner.write().unwrap();
            inner
                .awake_set
                .retain(|k| next.iter().any(|d| k.starts_with(&format!("{}:", d))));
            inner.reverse_set.retain(|d| next.contains(d));
            let pending = inner.pending.clone();
            inner
                .sdk
                .retain(|d, _| next.contains(d) || pending.contains(d));
            inner.transport.retain(|d, _| next.contains(d));
            let changed = inner.devices != next;
            inner.devices = next.to_vec();
            changed
        };
        if changed {
            let _ = self.state_changed_tx.send(());
        }
    }

    fn report_state(&self, state: &str) {
        let mut inner = self.inner.write().unwrap();
        if inner.last_state_log != state {
            inner.last_state_log = state.to_string();
            tracing::info!("{}", state);
        }
    }
}

pub fn has_any_rule(list: &str) -> bool {
    list.lines().any(|line| {
        let p: Vec<&str> = line.split_whitespace().collect();
        p.len() >= 2 && p[p.len() - 2] == RULE
    })
}

pub fn keyguard_showing(dumpsys_window: &str) -> bool {
    dumpsys_window.contains("mShowingLockscreen=true")
        || dumpsys_window.contains("isKeyguardShowing=true")
        || dumpsys_window
            .lines()
            .any(|line| line.trim() == "showing=true")
}

fn load_originals(path: &PathBuf) -> HashMap<String, String> {
    if !path.exists() {
        return HashMap::new();
    }
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_originals(path: &PathBuf, originals: &HashMap<String, String>) -> bool {
    serde_json::to_string(originals)
        .ok()
        .and_then(|json| write_private_atomic(path, json.as_bytes()).ok())
        .is_some()
}

fn take_handoff(path: &PathBuf, inner: &mut AdbInner, now_ms: i64) {
    if !path.exists() {
        return;
    }
    let parsed: Option<Handoff> = std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok());
    let _ = std::fs::remove_file(path);
    if let Some(h) = parsed {
        let diff = h.until - now_ms;
        if diff > 0 && diff <= QUIET_AFTER_RESTART_MS && !h.serials.is_empty() {
            for s in h.serials {
                if !s.is_empty() {
                    inner.quiet.insert(s);
                }
            }
            inner.quiet_until = Some(Instant::now() + Duration::from_millis(diff as u64));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_reverse_rules_and_keyguard() {
        let list = "host-22 tcp:8765 tcp:53792\n";
        assert!(has_any_rule(list));
        assert!(keyguard_showing("  isKeyguardShowing=true\n"));
        assert!(keyguard_showing("showing=true\n"));
        assert!(!keyguard_showing("showingAndNotOccluded=true\n"));
    }
}

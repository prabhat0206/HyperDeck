use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use hyperdeck_core::config::{
    SmartDevicesConfig, SmartLightConfig, SmartLightMusicSyncConfig,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex as AsyncMutex, Notify, oneshot};
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use super::audio_source::{AudioTapInfo, AudioTapSource, default_audio_source};
use super::dsp::AudioDspAnalyzer;
use super::modes::{ModeCatalog, catalog_for_family};
use super::music_sync::{MusicSyncEngine, MusicSyncSnapshot, SyncOutputFrame};
use super::protocol::{
    FamilyCapabilities, ProtocolFamily, encode_brightness, encode_direction, encode_handshake,
    encode_mic_mode, encode_mic_sensitivity, encode_mode, encode_play_pause, encode_power,
    encode_rgb, encode_speed, encode_spi_config, encode_white, resolve_protocol_family,
};
use super::transport::{
    BleAdapterStatus, BleDiscoveredDevice, BleTransport, default_ble_transport,
};

const DEFAULT_MIN_WRITE_INTERVAL: Duration = Duration::from_millis(35);
const DEFAULT_SYNC_TICK_INTERVAL: Duration = Duration::from_millis(33);
const DEFAULT_POST_CONNECT_SETTLE: Duration = Duration::from_millis(300);
const DEFAULT_CONNECT_TIMEOUT_SEC: f64 = 12.0;
const DEFAULT_WRITE_TIMEOUT_SEC: f64 = 5.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SmartLightError {
    Disabled,
    NotFound(String),
    InvalidCommand(String),
    Ble(String),
    Audio(String),
}

impl std::fmt::Display for SmartLightError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disabled => write!(f, "Smart devices are disabled in settings"),
            Self::NotFound(id) => write!(f, "Smart light '{id}' not found"),
            Self::InvalidCommand(msg) => write!(f, "{msg}"),
            Self::Ble(msg) => write!(f, "{msg}"),
            Self::Audio(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for SmartLightError {}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct MusicSyncPatch {
    pub mode: Option<String>,
    pub primary_color: Option<String>,
    pub palette: Option<Vec<String>>,
    pub floor_brightness: Option<u8>,
    pub max_brightness: Option<u8>,
    pub sensitivity: Option<u8>,
    pub smoothing: Option<u8>,
    pub beat_punch: Option<u8>,
    pub effect_mode: Option<u8>,
    pub delay_ms: Option<u16>,
    pub auto_delay: Option<bool>,
    pub auto_pause_silence: Option<bool>,
    pub app_filter: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "action", rename_all = "camelCase")]
pub enum LightCommand {
    Power {
        on: bool,
    },
    Toggle,
    Color {
        r: u8,
        g: u8,
        b: u8,
        #[serde(default = "default_white_byte")]
        w: u8,
    },
    Brightness {
        value: u8,
    },
    White {
        warm: u8,
        cool: u8,
    },
    Mode {
        mode: u8,
    },
    Speed {
        value: u8,
    },
    Direction {
        reverse: bool,
    },
    PlayPause {
        playing: bool,
    },
    MicMode {
        mode: u8,
    },
    MicSensitivity {
        value: u8,
    },
    Spi {
        pixels: u16,
        order: u8,
        chip: u8,
    },
    MusicSyncStart {
        #[serde(flatten)]
        patch: MusicSyncPatch,
    },
    MusicSyncStop,
    MusicSyncConfig {
        #[serde(flatten)]
        patch: MusicSyncPatch,
    },
}

fn default_white_byte() -> u8 {
    0xFF
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LightStateSnapshot {
    pub power: bool,
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub brightness: u8,
    pub mode: u8,
    pub speed: u8,
    pub reverse: bool,
    pub playing: bool,
    pub mic_mode: u8,
    pub mic_sensitivity: u8,
    pub active_kind: String,
    pub spi_chip: u8,
    pub spi_pixels: u16,
    pub spi_order: u8,
    pub music_sync: MusicSyncSnapshot,
}

impl LightStateSnapshot {
    fn from_config(cfg: &SmartLightConfig, family: ProtocolFamily) -> Self {
        Self {
            power: false,
            r: 255,
            g: 160,
            b: 64,
            brightness: 100,
            mode: if family.is_dmx() { 1 } else { 135 },
            speed: 50,
            reverse: false,
            playing: true,
            mic_mode: 0,
            mic_sensitivity: 60,
            active_kind: "color".to_string(),
            spi_chip: cfg.spi_chip,
            spi_pixels: cfg.spi_pixels,
            spi_order: cfg.spi_order,
            music_sync: MusicSyncSnapshot::from_config(cfg.music_sync.clone()),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LightSnapshot {
    pub id: String,
    pub name: String,
    pub ble_name: String,
    pub family: String,
    pub capabilities: FamilyCapabilities,
    pub connected: bool,
    pub connecting: bool,
    pub write_without_response: bool,
    pub last_error: Option<String>,
    pub state: LightStateSnapshot,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredSmartLight {
    pub peripheral_id: String,
    pub name: String,
    pub rssi: i32,
    pub services: Vec<String>,
    pub has_ffe0: bool,
    pub detected_family: String,
    pub configured: bool,
    pub configured_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum CoalesceSlot {
    Rgb,
    Brightness,
    Speed,
    MicSensitivity,
}

struct DiscreteItem {
    frame: [u8; 9],
    ack: oneshot::Sender<Result<(), String>>,
}

struct WriterQueue {
    discrete: VecDeque<DiscreteItem>,
    coalesced: HashMap<CoalesceSlot, [u8; 9]>,
    coalesce_order: VecDeque<CoalesceSlot>,
    closed: bool,
}

impl WriterQueue {
    fn new() -> Self {
        Self {
            discrete: VecDeque::new(),
            coalesced: HashMap::new(),
            coalesce_order: VecDeque::new(),
            closed: false,
        }
    }

    fn push_coalesced(&mut self, slot: CoalesceSlot, frame: [u8; 9]) {
        if !self.coalesced.contains_key(&slot) {
            self.coalesce_order.push_back(slot);
        }
        self.coalesced.insert(slot, frame);
    }

    fn pop_next(&mut self) -> Option<NextWrite> {
        if let Some(item) = self.discrete.pop_front() {
            return Some(NextWrite::Discrete(item));
        }
        while let Some(slot) = self.coalesce_order.pop_front() {
            if let Some(frame) = self.coalesced.remove(&slot) {
                return Some(NextWrite::Coalesced(frame));
            }
        }
        None
    }

    fn is_empty(&self) -> bool {
        self.discrete.is_empty() && self.coalesced.is_empty()
    }
}

enum NextWrite {
    Discrete(DiscreteItem),
    Coalesced([u8; 9]),
}

struct WriterHandle {
    queue: Arc<StdMutex<WriterQueue>>,
    notify: Arc<Notify>,
    drained: Arc<Notify>,
    task: JoinHandle<()>,
}

impl WriterHandle {
    fn shutdown(self) {
        if let Ok(mut q) = self.queue.lock() {
            q.closed = true;
            while let Some(item) = q.discrete.pop_front() {
                let _ = item.ack.send(Err("Disconnected".to_string()));
            }
            q.coalesced.clear();
            q.coalesce_order.clear();
        }
        self.notify.notify_one();
        self.task.abort();
    }
}

struct DeviceEntry {
    config: SmartLightConfig,
    family: ProtocolFamily,
    connected: bool,
    connecting: bool,
    write_without_response: bool,
    last_error: Option<String>,
    state: LightStateSnapshot,
    writer: Option<WriterHandle>,
    music_sync_active: bool,
    music_engine: MusicSyncEngine,
    pre_sync_brightness: Option<u8>,
}

impl DeviceEntry {
    fn new(config: SmartLightConfig) -> Self {
        let family = resolve_protocol_family(
            &config.ble_name,
            if config.family.is_empty() || config.family.eq_ignore_ascii_case("auto") {
                None
            } else {
                Some(config.family.as_str())
            },
        );
        let state = LightStateSnapshot::from_config(&config, family);
        let music_engine = MusicSyncEngine::new(config.music_sync.clone());
        Self {
            config,
            family,
            connected: false,
            connecting: false,
            write_without_response: true,
            last_error: None,
            state,
            writer: None,
            music_sync_active: false,
            music_engine,
            pre_sync_brightness: None,
        }
    }

    fn stop_music_sync_local(&mut self) {
        self.music_sync_active = false;
        self.music_engine.reset_stream();
        self.state.music_sync.active = false;
        self.state.music_sync.status = "off".to_string();
        self.state.music_sync.error = None;
        self.state.music_sync.level = 0;
        self.state.music_sync.beat = false;
        if self.state.active_kind == "musicSync" {
            self.state.active_kind = if self.state.music_sync.config.mode == "effectModulate" {
                "effect".to_string()
            } else {
                "color".to_string()
            };
        }
    }

    fn snapshot(&self) -> LightSnapshot {
        LightSnapshot {
            id: self.config.id.clone(),
            name: self.config.name.clone(),
            ble_name: self.config.ble_name.clone(),
            family: self.family.as_str().to_string(),
            capabilities: self.family.capabilities(),
            connected: self.connected,
            connecting: self.connecting,
            write_without_response: self.write_without_response,
            last_error: self.last_error.clone(),
            state: self.state.clone(),
        }
    }
}

fn apply_music_sync_patch(cur: &SmartLightMusicSyncConfig, patch: MusicSyncPatch) -> SmartLightMusicSyncConfig {
    let mut next = cur.clone();
    if let Some(m) = patch.mode {
        next.mode = m;
    }
    if let Some(c) = patch.primary_color {
        next.primary_color = c;
    }
    if let Some(p) = patch.palette {
        next.palette = p;
    }
    if let Some(v) = patch.floor_brightness {
        next.floor_brightness = v;
    }
    if let Some(v) = patch.max_brightness {
        next.max_brightness = v;
    }
    if let Some(v) = patch.sensitivity {
        next.sensitivity = v;
    }
    if let Some(v) = patch.smoothing {
        next.smoothing = v;
    }
    if let Some(v) = patch.beat_punch {
        next.beat_punch = v;
    }
    if let Some(v) = patch.effect_mode {
        next.effect_mode = Some(v);
    }
    if let Some(v) = patch.delay_ms {
        next.delay_ms = v;
    }
    if let Some(v) = patch.auto_delay {
        next.auto_delay = v;
    }
    if let Some(v) = patch.auto_pause_silence {
        next.auto_pause_silence = v;
    }
    if let Some(v) = patch.app_filter {
        next.app_filter = v;
    }
    SmartLightMusicSyncConfig::normalized(next)
}

struct ManagerState {
    enabled: bool,
    order: Vec<String>,
    devices: HashMap<String, DeviceEntry>,
    tap_running: bool,
    tap_app_filter: String,
    tap_info: AudioTapInfo,
    sync_task: Option<JoinHandle<()>>,
}

pub struct SmartLightsManager {
    transport: Arc<dyn BleTransport>,
    audio_source: Arc<dyn AudioTapSource>,
    min_write_interval: Duration,
    post_connect_settle: Duration,
    inner: Arc<StdMutex<ManagerState>>,
    connect_lock: AsyncMutex<()>,
    audio_lock: AsyncMutex<()>,
}

impl SmartLightsManager {
    pub fn new(initial_config: SmartDevicesConfig) -> Arc<Self> {
        Self::with_transport_and_audio(
            default_ble_transport(),
            default_audio_source(),
            initial_config,
            DEFAULT_MIN_WRITE_INTERVAL,
            DEFAULT_POST_CONNECT_SETTLE,
        )
    }

    pub fn with_transport(
        transport: Arc<dyn BleTransport>,
        initial_config: SmartDevicesConfig,
        min_write_interval: Duration,
        post_connect_settle: Duration,
    ) -> Arc<Self> {
        Self::with_transport_and_audio(
            transport,
            default_audio_source(),
            initial_config,
            min_write_interval,
            post_connect_settle,
        )
    }

    pub fn with_transport_and_audio(
        transport: Arc<dyn BleTransport>,
        audio_source: Arc<dyn AudioTapSource>,
        initial_config: SmartDevicesConfig,
        min_write_interval: Duration,
        post_connect_settle: Duration,
    ) -> Arc<Self> {
        let normalized = SmartDevicesConfig::normalized(initial_config);
        let mut order = Vec::with_capacity(normalized.lights.len());
        let mut devices = HashMap::with_capacity(normalized.lights.len());
        for light in normalized.lights {
            order.push(light.id.clone());
            devices.insert(light.id.clone(), DeviceEntry::new(light));
        }
        Arc::new(Self {
            transport,
            audio_source,
            min_write_interval,
            post_connect_settle,
            inner: Arc::new(StdMutex::new(ManagerState {
                enabled: normalized.enabled,
                order,
                devices,
                tap_running: false,
                tap_app_filter: String::new(),
                tap_info: AudioTapInfo::default(),
                sync_task: None,
            })),
            connect_lock: AsyncMutex::new(()),
            audio_lock: AsyncMutex::new(()),
        })
    }

    pub fn is_enabled(&self) -> bool {
        self.inner.lock().unwrap().enabled
    }

    pub fn has_light(&self, id: &str) -> bool {
        self.inner.lock().unwrap().devices.contains_key(id)
    }

    pub fn list_lights(&self) -> Vec<LightSnapshot> {
        let g = self.inner.lock().unwrap();
        g.order
            .iter()
            .filter_map(|id| g.devices.get(id).map(DeviceEntry::snapshot))
            .collect()
    }

    pub fn get_light(&self, id: &str) -> Option<LightSnapshot> {
        let g = self.inner.lock().unwrap();
        g.devices.get(id).map(DeviceEntry::snapshot)
    }

    pub fn modes_for_family(&self, family_str: Option<&str>, light_id: Option<&str>) -> ModeCatalog {
        let family = if let Some(id) = light_id {
            self.inner
                .lock()
                .unwrap()
                .devices
                .get(id)
                .map(|d| d.family)
                .unwrap_or(ProtocolFamily::Leddmx03)
        } else if let Some(fs) = family_str {
            resolve_protocol_family(fs, Some(fs))
        } else {
            ProtocolFamily::Leddmx03
        };
        catalog_for_family(family)
    }

    pub async fn adapter_status(&self, init_if_needed: bool) -> BleAdapterStatus {
        self.transport.adapter_status(init_if_needed).await
    }

    pub async fn scan(
        &self,
        timeout_sec: f64,
        include_all: bool,
    ) -> Result<Vec<DiscoveredSmartLight>, SmartLightError> {
        let clamped = timeout_sec.clamp(1.0, 15.0);
        let raw = self
            .transport
            .scan(clamped, include_all)
            .await
            .map_err(SmartLightError::Ble)?;

        let configured_by_uuid: HashMap<String, String> = {
            let g = self.inner.lock().unwrap();
            g.devices
                .values()
                .map(|d| (d.config.peripheral_id.to_ascii_uppercase(), d.config.id.clone()))
                .collect()
        };

        Ok(raw
            .into_iter()
            .map(|d: BleDiscoveredDevice| {
                let fam = resolve_protocol_family(&d.name, None);
                let cfg_id = configured_by_uuid
                    .get(&d.peripheral_id.to_ascii_uppercase())
                    .cloned();
                DiscoveredSmartLight {
                    peripheral_id: d.peripheral_id,
                    name: d.name,
                    rssi: d.rssi,
                    services: d.services,
                    has_ffe0: d.has_ffe0,
                    detected_family: fam.as_str().to_string(),
                    configured: cfg_id.is_some(),
                    configured_id: cfg_id,
                }
            })
            .collect())
    }

    pub async fn audio_status(&self) -> AudioTapInfo {
        let src = Arc::clone(&self.audio_source);
        let info = tokio::task::spawn_blocking(move || src.status())
            .await
            .unwrap_or_default();
        let mut g = self.inner.lock().unwrap();
        g.tap_info = info.clone();
        info
    }

    pub async fn apply_config(self: &Arc<Self>, cfg: SmartDevicesConfig) {
        let normalized = SmartDevicesConfig::normalized(cfg);
        let mut to_disconnect: Vec<(String, Option<WriterHandle>)> = Vec::new();
        {
            let mut g = self.inner.lock().unwrap();
            g.enabled = normalized.enabled;

            let mut next_order = Vec::with_capacity(normalized.lights.len());
            let mut next_devices = HashMap::with_capacity(normalized.lights.len());

            for light in normalized.lights {
                next_order.push(light.id.clone());
                if let Some(mut existing) = g.devices.remove(&light.id) {
                    let uuid_changed = !existing
                        .config
                        .peripheral_id
                        .eq_ignore_ascii_case(&light.peripheral_id);
                    if uuid_changed || !normalized.enabled {
                        existing.stop_music_sync_local();
                        to_disconnect.push((
                            existing.config.peripheral_id.clone(),
                            existing.writer.take(),
                        ));
                        next_devices.insert(light.id.clone(), DeviceEntry::new(light));
                    } else {
                        existing.family = resolve_protocol_family(
                            &light.ble_name,
                            if light.family.is_empty() || light.family.eq_ignore_ascii_case("auto") {
                                None
                            } else {
                                Some(light.family.as_str())
                            },
                        );
                        existing.state.spi_chip = light.spi_chip;
                        existing.state.spi_pixels = light.spi_pixels;
                        existing.state.spi_order = light.spi_order;
                        existing.music_engine.update_config(light.music_sync.clone());
                        existing.state.music_sync.config = light.music_sync.clone();
                        if !light.music_sync.enabled && existing.music_sync_active {
                            existing.stop_music_sync_local();
                        }
                        existing.config = light;
                        next_devices.insert(existing.config.id.clone(), existing);
                    }
                } else {
                    next_devices.insert(light.id.clone(), DeviceEntry::new(light));
                }
            }

            for (_old_id, mut removed) in g.devices.drain() {
                removed.stop_music_sync_local();
                to_disconnect.push((removed.config.peripheral_id, removed.writer.take()));
            }

            g.order = next_order;
            g.devices = next_devices;
        }

        for (uuid, writer) in to_disconnect {
            if let Some(w) = writer {
                w.shutdown();
            }
            let _ = self.transport.disconnect(uuid).await;
        }
        let _ = self.reconcile_audio_sync().await;
    }

    pub async fn connect(self: &Arc<Self>, light_id: &str) -> Result<LightSnapshot, SmartLightError> {
        let _guard = self.connect_lock.lock().await;
        let (peripheral_id, family, already_connected) = {
            let mut g = self.inner.lock().unwrap();
            if !g.enabled {
                return Err(SmartLightError::Disabled);
            }
            let Some(entry) = g.devices.get_mut(light_id) else {
                return Err(SmartLightError::NotFound(light_id.to_string()));
            };
            if entry.connected && entry.writer.is_some() {
                (entry.config.peripheral_id.clone(), entry.family, true)
            } else {
                entry.connecting = true;
                entry.last_error = None;
                (entry.config.peripheral_id.clone(), entry.family, false)
            }
        };

        if already_connected {
            if self.transport.is_connected(peripheral_id.clone()).await {
                return self
                    .get_light(light_id)
                    .ok_or_else(|| SmartLightError::NotFound(light_id.to_string()));
            }
            // Connection dropped underneath; clean up stale writer before reconnecting.
            let old_writer = {
                let mut g = self.inner.lock().unwrap();
                if let Some(entry) = g.devices.get_mut(light_id) {
                    entry.connected = false;
                    entry.connecting = true;
                    entry.writer.take()
                } else {
                    None
                }
            };
            if let Some(w) = old_writer {
                w.shutdown();
            }
        }

        let info = match self
            .transport
            .connect(peripheral_id.clone(), DEFAULT_CONNECT_TIMEOUT_SEC)
            .await
        {
            Ok(info) => info,
            Err(err) => {
                let mut g = self.inner.lock().unwrap();
                if let Some(entry) = g.devices.get_mut(light_id) {
                    entry.connecting = false;
                    entry.connected = false;
                    entry.last_error = Some(err.clone());
                }
                return Err(SmartLightError::Ble(err));
            }
        };

        // Post-connect settle delay + time-sync handshake (matching LED LAMP app).
        if !self.post_connect_settle.is_zero() {
            tokio::time::sleep(self.post_connect_settle).await;
        }
        let with_response = !info.write_without_response;
        for frame in encode_handshake(family) {
            if let Err(err) = self
                .transport
                .write_ffe1(
                    peripheral_id.clone(),
                    frame.to_vec(),
                    with_response,
                    DEFAULT_WRITE_TIMEOUT_SEC,
                )
                .await
            {
                warn!(light_id = %light_id, error = %err, "BLE handshake write failed");
            }
            if !self.min_write_interval.is_zero() {
                tokio::time::sleep(self.min_write_interval).await;
            }
        }

        let writer = self.spawn_writer(
            light_id.to_string(),
            peripheral_id,
            with_response,
        );

        let (snap, should_start_sync) = {
            let mut g = self.inner.lock().unwrap();
            let Some(entry) = g.devices.get_mut(light_id) else {
                writer.shutdown();
                return Err(SmartLightError::NotFound(light_id.to_string()));
            };
            if let Some(old) = entry.writer.replace(writer) {
                old.shutdown();
            }
            if !info.name.is_empty() && entry.config.ble_name.is_empty() {
                entry.config.ble_name = info.name;
            }
            entry.connected = true;
            entry.connecting = false;
            entry.write_without_response = info.write_without_response;
            entry.last_error = None;
            let auto_sync = entry.config.music_sync.enabled;
            if auto_sync {
                entry.music_sync_active = true;
                entry.state.music_sync.active = true;
                entry.state.music_sync.status = "running".to_string();
                entry.state.active_kind = "musicSync".to_string();
                entry.music_engine.reset_stream();
            }
            (entry.snapshot(), auto_sync)
        };

        if should_start_sync {
            if let Err(err) = self.reconcile_audio_sync().await {
                let mut g = self.inner.lock().unwrap();
                if let Some(entry) = g.devices.get_mut(light_id) {
                    entry.stop_music_sync_local();
                    entry.state.music_sync.status = "error".to_string();
                    entry.state.music_sync.error = Some(err.to_string());
                }
            }
            return self
                .get_light(light_id)
                .ok_or_else(|| SmartLightError::NotFound(light_id.to_string()));
        }

        Ok(snap)
    }

    pub async fn disconnect(self: &Arc<Self>, light_id: &str) -> Result<LightSnapshot, SmartLightError> {
        let (peripheral_id, writer) = {
            let mut g = self.inner.lock().unwrap();
            let Some(entry) = g.devices.get_mut(light_id) else {
                return Err(SmartLightError::NotFound(light_id.to_string()));
            };
            entry.connected = false;
            entry.connecting = false;
            entry.stop_music_sync_local();
            (entry.config.peripheral_id.clone(), entry.writer.take())
        };

        if let Some(w) = writer {
            w.shutdown();
        }
        let _ = self.transport.disconnect(peripheral_id).await;
        let _ = self.reconcile_audio_sync().await;

        self.get_light(light_id)
            .ok_or_else(|| SmartLightError::NotFound(light_id.to_string()))
    }

    pub async fn send_command(
        self: &Arc<Self>,
        light_id: &str,
        cmd: LightCommand,
    ) -> Result<LightSnapshot, SmartLightError> {
        // Ensure enabled & exists, auto-connect if disconnected.
        let need_connect = {
            let g = self.inner.lock().unwrap();
            if !g.enabled {
                return Err(SmartLightError::Disabled);
            }
            let Some(entry) = g.devices.get(light_id) else {
                return Err(SmartLightError::NotFound(light_id.to_string()));
            };
            !entry.connected || entry.writer.is_none()
        };

        if need_connect {
            self.connect(light_id).await?;
        }

        enum Enqueued {
            None,
            Discrete(Vec<oneshot::Receiver<Result<(), String>>>),
            Coalesced,
        }

        let (enqueued, need_audio_reconcile, starting_sync, snapshot) = {
            let mut g = self.inner.lock().unwrap();
            let Some(entry) = g.devices.get_mut(light_id) else {
                return Err(SmartLightError::NotFound(light_id.to_string()));
            };
            let fam = entry.family;
            let mut coalesce_slot: Option<CoalesceSlot> = None;
            let mut discrete_frames: Vec<[u8; 9]> = Vec::new();
            let mut need_reconcile = false;
            let mut starting_sync = false;

            match cmd {
                LightCommand::Power { on } => {
                    entry.state.power = on;
                    if !on && entry.music_sync_active {
                        entry.stop_music_sync_local();
                        need_reconcile = true;
                    }
                    discrete_frames.push(encode_power(fam, on, 0));
                }
                LightCommand::Toggle => {
                    let next = !entry.state.power;
                    entry.state.power = next;
                    if !next && entry.music_sync_active {
                        entry.stop_music_sync_local();
                        need_reconcile = true;
                    }
                    discrete_frames.push(encode_power(fam, next, 0));
                }
                LightCommand::Color { r, g: gr, b, w } => {
                    if entry.music_sync_active {
                        entry.stop_music_sync_local();
                        need_reconcile = true;
                    }
                    entry.state.power = true;
                    entry.state.r = r;
                    entry.state.g = gr;
                    entry.state.b = b;
                    entry.state.active_kind = "color".to_string();
                    coalesce_slot = Some(CoalesceSlot::Rgb);
                    discrete_frames.push(encode_rgb(fam, r, gr, b, w, 0));
                }
                LightCommand::Brightness { value } => {
                    let val = value.min(100);
                    entry.state.brightness = val;
                    coalesce_slot = Some(CoalesceSlot::Brightness);
                    discrete_frames.push(encode_brightness(
                        fam,
                        val,
                        entry.state.active_kind == "mic"
                            || (entry.music_sync_active
                                && entry.state.music_sync.config.mode == "effectModulate"),
                        0,
                    ));
                }
                LightCommand::White { warm, cool } => {
                    if entry.music_sync_active {
                        entry.stop_music_sync_local();
                        need_reconcile = true;
                    }
                    entry.state.power = true;
                    entry.state.active_kind = "white".to_string();
                    discrete_frames.push(encode_white(fam, warm, cool));
                }
                LightCommand::Mode { mode } => {
                    if entry.music_sync_active {
                        entry.stop_music_sync_local();
                        need_reconcile = true;
                    }
                    entry.state.power = true;
                    entry.state.mode = mode;
                    entry.state.active_kind = "effect".to_string();
                    discrete_frames.push(encode_mode(fam, mode, 0));
                }
                LightCommand::Speed { value } => {
                    let spd = value.clamp(1, 100);
                    entry.state.speed = spd;
                    coalesce_slot = Some(CoalesceSlot::Speed);
                    discrete_frames.push(encode_speed(fam, spd, false, 0));
                }
                LightCommand::Direction { reverse } => {
                    entry.state.reverse = reverse;
                    discrete_frames.push(encode_direction(fam, reverse));
                }
                LightCommand::PlayPause { playing } => {
                    entry.state.playing = playing;
                    discrete_frames.push(encode_play_pause(fam, playing));
                }
                LightCommand::MicMode { mode } => {
                    if entry.music_sync_active {
                        entry.stop_music_sync_local();
                        need_reconcile = true;
                    }
                    entry.state.power = true;
                    entry.state.mic_mode = mode;
                    entry.state.active_kind = "mic".to_string();
                    discrete_frames.push(encode_mic_mode(fam, mode, 0));
                }
                LightCommand::MicSensitivity { value } => {
                    let sens = value.clamp(1, 100);
                    entry.state.mic_sensitivity = sens;
                    coalesce_slot = Some(CoalesceSlot::MicSensitivity);
                    discrete_frames.push(encode_mic_sensitivity(fam, sens));
                }
                LightCommand::Spi {
                    pixels,
                    order,
                    chip,
                } => {
                    let p = pixels.clamp(1, 1024);
                    let o = order.clamp(1, 12);
                    let c = chip.clamp(1, 20);
                    entry.state.spi_pixels = p;
                    entry.state.spi_order = o;
                    entry.state.spi_chip = c;
                    discrete_frames.push(encode_spi_config(fam, p, o, c));
                }
                LightCommand::MusicSyncStart { patch } => {
                    let mut next_cfg = apply_music_sync_patch(&entry.config.music_sync, patch);
                    next_cfg.enabled = true;
                    entry.config.music_sync = next_cfg.clone();
                    entry.state.music_sync.config = next_cfg.clone();
                    entry.music_engine.update_config(next_cfg.clone());
                    entry.music_engine.reset_stream();

                    if !entry.state.power {
                        entry.state.power = true;
                        discrete_frames.push(encode_power(fam, true, 0));
                    }
                    if next_cfg.mode == "effectModulate" {
                        let target_mode = next_cfg.effect_mode.unwrap_or(entry.state.mode);
                        if entry.state.active_kind != "effect" || entry.state.mode != target_mode {
                            entry.state.mode = target_mode;
                            discrete_frames.push(encode_mode(fam, target_mode, 0));
                        }
                    } else if entry.state.brightness != 100 {
                        if entry.pre_sync_brightness.is_none() {
                            entry.pre_sync_brightness = Some(entry.state.brightness);
                        }
                        entry.state.brightness = 100;
                        discrete_frames.push(encode_brightness(fam, 100, false, 0));
                    }
                    entry.state.active_kind = "musicSync".to_string();
                    entry.music_sync_active = true;
                    entry.state.music_sync.active = true;
                    entry.state.music_sync.status = "running".to_string();
                    entry.state.music_sync.error = None;
                    need_reconcile = true;
                    starting_sync = true;
                }
                LightCommand::MusicSyncStop => {
                    let was_effect = entry.state.music_sync.config.mode == "effectModulate";
                    entry.config.music_sync.enabled = false;
                    entry.state.music_sync.config.enabled = false;
                    entry.stop_music_sync_local();
                    if !was_effect {
                        if let Some(prev_b) = entry.pre_sync_brightness.take()
                            && prev_b != entry.state.brightness
                        {
                            entry.state.brightness = prev_b;
                            discrete_frames.push(encode_brightness(fam, prev_b, false, 0));
                        }
                    } else {
                        entry.pre_sync_brightness = None;
                    }
                    need_reconcile = true;
                }
                LightCommand::MusicSyncConfig { patch } => {
                    let prev_filter = entry.config.music_sync.app_filter.clone();
                    let prev_mode = entry.config.music_sync.mode.clone();
                    let mut next_cfg = apply_music_sync_patch(&entry.config.music_sync, patch);
                    next_cfg.enabled = entry.music_sync_active;
                    entry.config.music_sync = next_cfg.clone();
                    entry.state.music_sync.config = next_cfg.clone();
                    entry.music_engine.update_config(next_cfg.clone());
                    if entry.music_sync_active {
                        if next_cfg.mode == "effectModulate" {
                            let target_mode = next_cfg.effect_mode.unwrap_or(entry.state.mode);
                            if prev_mode != "effectModulate" || target_mode != entry.state.mode {
                                entry.state.mode = target_mode;
                                discrete_frames.push(encode_mode(fam, target_mode, 0));
                            }
                        } else if next_cfg.mode != "effectModulate"
                            && prev_mode == "effectModulate"
                            && entry.state.brightness != 100
                        {
                            entry.state.brightness = 100;
                            discrete_frames.push(encode_brightness(fam, 100, false, 0));
                        }
                        if next_cfg.app_filter != prev_filter {
                            need_reconcile = true;
                        }
                    }
                }
            }

            let Some(writer) = entry.writer.as_ref() else {
                return Err(SmartLightError::Ble("Light is not connected".to_string()));
            };

            let enq = if let Some(slot) = coalesce_slot {
                if let Some(frame) = discrete_frames.into_iter().next() {
                    writer.queue.lock().unwrap().push_coalesced(slot, frame);
                    writer.notify.notify_one();
                }
                Enqueued::Coalesced
            } else if !discrete_frames.is_empty() {
                let mut rxs = Vec::with_capacity(discrete_frames.len());
                {
                    let mut q = writer.queue.lock().unwrap();
                    for frame in discrete_frames {
                        let (tx, rx) = oneshot::channel();
                        q.discrete.push_back(DiscreteItem { frame, ack: tx });
                        rxs.push(rx);
                    }
                }
                writer.notify.notify_one();
                Enqueued::Discrete(rxs)
            } else {
                Enqueued::None
            };

            (enq, need_reconcile, starting_sync, entry.snapshot())
        };

        if let Enqueued::Discrete(rxs) = enqueued {
            for rx in rxs {
                match tokio::time::timeout(Duration::from_secs(6), rx).await {
                    Ok(Ok(Ok(()))) => {}
                    Ok(Ok(Err(err))) => return Err(SmartLightError::Ble(err)),
                    Ok(Err(_)) => return Err(SmartLightError::Ble("Light disconnected".to_string())),
                    Err(_) => return Err(SmartLightError::Ble("BLE command timed out".to_string())),
                }
            }
        }

        if need_audio_reconcile {
            if let Err(err) = self.reconcile_audio_sync().await
                && starting_sync
            {
                {
                    let mut g = self.inner.lock().unwrap();
                    if let Some(entry) = g.devices.get_mut(light_id) {
                        entry.stop_music_sync_local();
                        entry.config.music_sync.enabled = false;
                        entry.state.music_sync.config.enabled = false;
                        entry.state.music_sync.status = "error".to_string();
                        entry.state.music_sync.error = Some(err.to_string());
                    }
                }
                return Err(err);
            }
            return self
                .get_light(light_id)
                .ok_or_else(|| SmartLightError::NotFound(light_id.to_string()));
        }

        Ok(snapshot)
    }

    pub async fn flush(&self, light_id: &str) {
        let handles = {
            let g = self.inner.lock().unwrap();
            g.devices
                .get(light_id)
                .and_then(|d| d.writer.as_ref())
                .map(|w| (Arc::clone(&w.queue), Arc::clone(&w.drained)))
        };
        if let Some((queue, drained)) = handles {
            loop {
                if queue.lock().unwrap().is_empty() {
                    break;
                }
                drained.notified().await;
            }
        }
    }

    async fn reconcile_audio_sync(self: &Arc<Self>) -> Result<(), SmartLightError> {
        let _guard = self.audio_lock.lock().await;
        let (desired_filter, cur_running, cur_filter, existing_task) = {
            let mut g = self.inner.lock().unwrap();
            let active_filter = if g.enabled {
                g.order
                    .iter()
                    .filter_map(|id| g.devices.get(id))
                    .find(|d| d.connected && d.writer.is_some() && d.music_sync_active)
                    .map(|d| d.config.music_sync.app_filter.clone())
            } else {
                None
            };
            let task = if active_filter.is_none() {
                g.sync_task.take()
            } else {
                None
            };
            (active_filter, g.tap_running, g.tap_app_filter.clone(), task)
        };

        if let Some(t) = existing_task {
            t.abort();
        }

        let Some(filter) = desired_filter else {
            if cur_running {
                let src = Arc::clone(&self.audio_source);
                let _ = tokio::task::spawn_blocking(move || src.stop()).await;
                let mut g = self.inner.lock().unwrap();
                g.tap_running = false;
                g.tap_app_filter.clear();
            }
            return Ok(());
        };

        if !cur_running || cur_filter != filter {
            let src = Arc::clone(&self.audio_source);
            let f_clone = filter.clone();
            let res = tokio::task::spawn_blocking(move || {
                let arg = if f_clone.is_empty() {
                    None
                } else {
                    Some(f_clone.as_str())
                };
                src.start(arg)
            })
            .await
            .map_err(|e| SmartLightError::Audio(e.to_string()))?;

            match res {
                Ok(info) => {
                    let mut g = self.inner.lock().unwrap();
                    g.tap_running = true;
                    g.tap_app_filter = filter;
                    g.tap_info = info.clone();
                    for d in g.devices.values_mut() {
                        if d.music_sync_active {
                            d.state.music_sync.recommended_delay_ms = info.recommended_delay_ms;
                            d.state.music_sync.output_transport = info.output_transport.clone();
                            d.state.music_sync.effective_delay_ms = if d.config.music_sync.auto_delay {
                                info.recommended_delay_ms.min(500) as u16
                            } else {
                                d.config.music_sync.delay_ms
                            };
                        }
                    }
                }
                Err(err) => {
                    let mut g = self.inner.lock().unwrap();
                    g.tap_running = false;
                    g.tap_app_filter.clear();
                    return Err(SmartLightError::Audio(err));
                }
            }
        }

        let mut g = self.inner.lock().unwrap();
        let need_spawn = g.sync_task.as_ref().is_none_or(|t| t.is_finished());
        if need_spawn {
            g.sync_task = Some(self.spawn_sync_worker());
        }
        Ok(())
    }

    fn spawn_sync_worker(self: &Arc<Self>) -> JoinHandle<()> {
        let mgr = Arc::clone(self);
        tokio::spawn(async move {
            let mut dsp = AudioDspAnalyzer::new();
            let mut sample_buf = vec![0.0f32; 8192];
            let mut tick = tokio::time::interval(DEFAULT_SYNC_TICK_INTERVAL);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut status_counter: u32 = 0;
            let mut tap_info = { mgr.inner.lock().unwrap().tap_info.clone() };

            loop {
                tick.tick().await;
                status_counter = status_counter.wrapping_add(1);
                if status_counter.is_multiple_of(36) {
                    let src = Arc::clone(&mgr.audio_source);
                    if let Ok(info) = tokio::task::spawn_blocking(move || src.status()).await {
                        tap_info = info;
                    }
                }

                let active_beat_sens = {
                    let g = mgr.inner.lock().unwrap();
                    g.devices
                        .values()
                        .filter(|d| d.connected && d.music_sync_active && d.writer.is_some())
                        .map(|d| d.config.music_sync.sensitivity)
                        .max()
                        .unwrap_or(100)
                };
                let (n, rate_hz) = mgr.audio_source.drain_samples(&mut sample_buf);
                let analysis = dsp.feed_samples_with_sens(
                    &sample_buf[..n],
                    rate_hz,
                    100,
                    active_beat_sens,
                    DEFAULT_SYNC_TICK_INTERVAL.as_millis() as u64,
                );
                let now = Instant::now();

                let mut any_active = false;
                {
                    let mut g = mgr.inner.lock().unwrap();
                    if !g.enabled {
                        break;
                    }
                    g.tap_info = tap_info.clone();
                    for entry in g.devices.values_mut() {
                        if !entry.connected || !entry.music_sync_active || entry.writer.is_none() {
                            continue;
                        }
                        any_active = true;
                        let effective_delay_ms = if entry.config.music_sync.auto_delay {
                            tap_info.recommended_delay_ms.min(500) as u16
                        } else {
                            entry.config.music_sync.delay_ms
                        };
                        let maybe_frame = entry.music_engine.step(analysis, now, effective_delay_ms);
                        entry.state.music_sync.active = true;
                        entry.state.music_sync.effective_delay_ms = effective_delay_ms;
                        entry.state.music_sync.recommended_delay_ms = tap_info.recommended_delay_ms;
                        entry.state.music_sync.output_transport = tap_info.output_transport.clone();
                        entry.state.music_sync.level = entry.music_engine.last_level_pct;
                        entry.state.music_sync.beat = entry.music_engine.last_beat;
                        entry.state.music_sync.status = if !tap_info.supported {
                            "unsupported".to_string()
                        } else if tap_info.permission == "denied" {
                            "permissionDenied".to_string()
                        } else if tap_info.silent_suspected {
                            "permissionOrSilent".to_string()
                        } else if analysis.is_silent {
                            "waitingForAudio".to_string()
                        } else {
                            "running".to_string()
                        };

                        if let Some(frame) = maybe_frame {
                            let fam = entry.family;
                            if let Some(writer) = entry.writer.as_ref() {
                                match frame {
                                    SyncOutputFrame::Rgb(r, g_ch, b) => {
                                        entry.state.r = r;
                                        entry.state.g = g_ch;
                                        entry.state.b = b;
                                        let pkt = encode_rgb(fam, r, g_ch, b, 0xFF, 0);
                                        writer.queue.lock().unwrap().push_coalesced(CoalesceSlot::Rgb, pkt);
                                        writer.notify.notify_one();
                                    }
                                    SyncOutputFrame::Brightness(pct) => {
                                        entry.state.brightness = pct;
                                        let pkt = encode_brightness(fam, pct, true, 0);
                                        writer.queue.lock().unwrap().push_coalesced(CoalesceSlot::Brightness, pkt);
                                        writer.notify.notify_one();
                                    }
                                }
                            }
                        }
                    }
                }

                if !any_active {
                    break;
                }
            }

            let src = Arc::clone(&mgr.audio_source);
            let _ = tokio::task::spawn_blocking(move || src.stop()).await;
            let mut g = mgr.inner.lock().unwrap();
            g.tap_running = false;
            g.tap_app_filter.clear();
            g.sync_task = None;
        })
    }

    pub async fn shutdown(&self) {
        let (writers, sync_task, was_running) = {
            let mut g = self.inner.lock().unwrap();
            let was_running = g.tap_running;
            g.tap_running = false;
            g.tap_app_filter.clear();
            let sync_task = g.sync_task.take();
            let writers = g
                .devices
                .values_mut()
                .filter_map(|d| {
                    d.stop_music_sync_local();
                    d.connected = false;
                    d.connecting = false;
                    d.writer.take()
                })
                .collect::<Vec<WriterHandle>>();
            (writers, sync_task, was_running)
        };
        if let Some(t) = sync_task {
            t.abort();
        }
        if was_running {
            let src = Arc::clone(&self.audio_source);
            let _ = tokio::task::spawn_blocking(move || src.stop()).await;
        }
        for w in writers {
            w.shutdown();
        }
        self.transport.disconnect_all().await;
    }

    pub fn spawn_auto_connect(self: &Arc<Self>) {
        let targets: Vec<String> = {
            let g = self.inner.lock().unwrap();
            if !g.enabled {
                return;
            }
            g.order
                .iter()
                .filter_map(|id| g.devices.get(id))
                .filter(|d| d.config.auto_connect && !d.connected && !d.connecting)
                .map(|d| d.config.id.clone())
                .collect()
        };
        if targets.is_empty() {
            return;
        }
        let mgr = Arc::clone(self);
        tokio::spawn(async move {
            for id in targets {
                if let Err(err) = mgr.connect(&id).await {
                    debug!(light_id = %id, error = %err, "auto-connect smart light skipped");
                }
            }
        });
    }

    fn spawn_writer(
        &self,
        light_id: String,
        peripheral_id: String,
        with_response: bool,
    ) -> WriterHandle {
        let queue = Arc::new(StdMutex::new(WriterQueue::new()));
        let notify = Arc::new(Notify::new());
        let drained = Arc::new(Notify::new());
        let transport = Arc::clone(&self.transport);
        let inner = Arc::clone(&self.inner);
        let min_interval = self.min_write_interval;

        let q_clone = Arc::clone(&queue);
        let n_clone = Arc::clone(&notify);
        let d_clone = Arc::clone(&drained);

        let task = tokio::spawn(async move {
            let mut last_write: Option<Instant> = None;
            loop {
                let next = {
                    let mut q = q_clone.lock().unwrap();
                    if q.closed {
                        break;
                    }
                    q.pop_next()
                };

                let Some(item) = next else {
                    d_clone.notify_waiters();
                    n_clone.notified().await;
                    continue;
                };

                if let Some(prev) = last_write {
                    let elapsed = prev.elapsed();
                    if elapsed < min_interval {
                        tokio::time::sleep(min_interval - elapsed).await;
                    }
                }

                let frame = match &item {
                    NextWrite::Discrete(d) => d.frame,
                    NextWrite::Coalesced(f) => *f,
                };

                let res = transport
                    .write_ffe1(
                        peripheral_id.clone(),
                        frame.to_vec(),
                        with_response,
                        DEFAULT_WRITE_TIMEOUT_SEC,
                    )
                    .await;
                last_write = Some(Instant::now());

                if let Err(ref err) = res {
                    debug!(light_id = %light_id, error = %err, "BLE FFE1 write failed");
                    let still_connected = transport.is_connected(peripheral_id.clone()).await;
                    let mut g = inner.lock().unwrap();
                    if let Some(entry) = g.devices.get_mut(&light_id) {
                        entry.last_error = Some(err.clone());
                        if !still_connected {
                            entry.connected = false;
                        }
                    }
                } else {
                    let mut g = inner.lock().unwrap();
                    if let Some(entry) = g.devices.get_mut(&light_id) {
                        entry.last_error = None;
                    }
                }

                if let NextWrite::Discrete(d) = item {
                    let _ = d.ack.send(res);
                }

                if q_clone.lock().unwrap().is_empty() {
                    d_clone.notify_waiters();
                }
            }
        });

        WriterHandle {
            queue,
            notify,
            drained,
            task,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smart_lights::audio_source::MockAudioTapSource;
    use crate::smart_lights::transport::MockBleTransport;

    fn sample_config(enabled: bool) -> SmartDevicesConfig {
        SmartDevicesConfig {
            enabled,
            lights: vec![SmartLightConfig {
                id: "desk-strip".to_string(),
                name: "Desk Strip".to_string(),
                peripheral_id: "11111111-2222-3333-4444-555555555555".to_string(),
                ble_name: "LEDDMX-03-BDE8".to_string(),
                family: "auto".to_string(),
                auto_connect: false,
                spi_chip: 1,
                spi_pixels: 300,
                spi_order: 1,
                music_sync: SmartLightMusicSyncConfig::default(),
            }],
        }
    }

    #[tokio::test]
    async fn connects_sends_handshake_and_executes_commands() {
        let mock = MockBleTransport::new();
        let mgr = SmartLightsManager::with_transport(
            mock.clone(),
            sample_config(true),
            Duration::from_millis(5),
            Duration::from_millis(0),
        );

        let snap = mgr
            .send_command("desk-strip", LightCommand::Power { on: true })
            .await
            .unwrap();
        assert!(snap.connected);
        assert!(snap.state.power);
        assert_eq!(snap.family, "LEDDMX-03-");

        let writes = mock.recorded_writes();
        assert_eq!(writes.len(), 2);
        // 1st write is time-sync handshake
        assert_eq!(writes[0].1[0], 0x2A);
        assert_eq!(writes[0].1[8], 0xAF);
        // 2nd write is LEDDMX-03 power ON
        assert_eq!(
            writes[1].1,
            vec![0x7B, 0xFF, 0x04, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xBF]
        );
        // write_without_response = true => with_response = false
        assert!(!writes[1].2);

        mgr.shutdown().await;
    }

    #[tokio::test]
    async fn coalesces_rapid_slider_updates_to_latest_value() {
        let mock = MockBleTransport::new();
        let mgr = SmartLightsManager::with_transport(
            mock.clone(),
            sample_config(true),
            Duration::from_millis(40),
            Duration::from_millis(0),
        );

        mgr.connect("desk-strip").await.unwrap();
        mock.clear_writes();

        // Blast 20 rapid brightness commands within a single 40ms window.
        for v in 10..=29 {
            mgr.send_command("desk-strip", LightCommand::Brightness { value: v })
                .await
                .unwrap();
        }
        mgr.flush("desk-strip").await;
        // Allow in-flight write to complete.
        tokio::time::sleep(Duration::from_millis(60)).await;

        let writes = mock.recorded_writes();
        // Coalesced down to far fewer than 20 writes, and the last write MUST be 29%.
        assert!(writes.len() <= 3, "expected coalescing, got {} writes", writes.len());
        let last = &writes.last().unwrap().1;
        assert_eq!(last[0], 0x7B);
        assert_eq!(last[2], 0x01);
        assert_eq!(last[4], 29);

        mgr.shutdown().await;
    }

    #[tokio::test]
    async fn disabled_config_blocks_commands_and_disconnects_on_reload() {
        let mock = MockBleTransport::new();
        let mgr = SmartLightsManager::with_transport(
            mock.clone(),
            sample_config(true),
            Duration::from_millis(5),
            Duration::from_millis(0),
        );

        mgr.connect("desk-strip").await.unwrap();
        assert!(mgr.get_light("desk-strip").unwrap().connected);

        mgr.apply_config(sample_config(false)).await;
        assert!(!mgr.get_light("desk-strip").unwrap().connected);

        let err = mgr
            .send_command("desk-strip", LightCommand::Power { on: true })
            .await
            .unwrap_err();
        assert_eq!(err, SmartLightError::Disabled);
    }

    #[tokio::test]
    async fn music_sync_streams_user_colors_and_preempts_on_manual_color() {
        let mock_ble = MockBleTransport::new();
        let mock_audio = MockAudioTapSource::new();
        mock_audio.set_bluetooth_hint(0);
        let mgr = SmartLightsManager::with_transport_and_audio(
            mock_ble.clone(),
            mock_audio.clone(),
            sample_config(true),
            Duration::from_millis(5),
            Duration::from_millis(0),
        );

        let snap = mgr
            .send_command(
                "desk-strip",
                LightCommand::MusicSyncStart {
                    patch: MusicSyncPatch {
                        mode: Some("pulse".to_string()),
                        primary_color: Some("#00ff88".to_string()),
                        floor_brightness: Some(15),
                        max_brightness: Some(100),
                        smoothing: Some(0),
                        ..Default::default()
                    },
                },
            )
            .await
            .unwrap();
        assert!(snap.state.power);
        assert!(snap.state.music_sync.active);
        assert_eq!(snap.state.music_sync.config.mode, "pulse");
        assert_eq!(snap.state.music_sync.config.primary_color, "#00ff88");
        assert_eq!(mock_audio.counts(), (1, 0, true));

        // Feed an energetic 80Hz kick waveform and let the sync worker tick
        let kick: Vec<f32> = (0..2048)
            .map(|i| 0.85 * (2.0 * std::f32::consts::PI * 80.0 * (i as f32) / 48_000.0).sin())
            .collect();
        mock_audio.push_samples(&kick);
        tokio::time::sleep(Duration::from_millis(90)).await;
        mgr.flush("desk-strip").await;

        let writes = mock_ble.recorded_writes();
        assert!(
            writes
                .iter()
                .any(|w| w.1[0] == 0x7B && w.1[2] == 0x07 && w.1[3] == 0 && (w.1[4] > 0 || w.1[5] > 0)),
            "expected reactive RGB frame using #00ff88, got {:?}",
            writes
        );

        // Sending a manual color must stop Music Sync and stop the shared audio tap.
        let after = mgr
            .send_command(
                "desk-strip",
                LightCommand::Color {
                    r: 255,
                    g: 0,
                    b: 0,
                    w: 255,
                },
            )
            .await
            .unwrap();
        assert!(!after.state.music_sync.active);
        assert_eq!(after.state.active_kind, "color");
        assert_eq!(mock_audio.counts(), (1, 1, false));

        mgr.shutdown().await;
    }

    #[tokio::test]
    async fn music_sync_auto_delay_tracks_bluetooth_recommendation() {
        let mock_ble = MockBleTransport::new();
        let mock_audio = MockAudioTapSource::new();
        mock_audio.set_bluetooth_hint(175);
        let mgr = SmartLightsManager::with_transport_and_audio(
            mock_ble,
            mock_audio.clone(),
            sample_config(true),
            Duration::from_millis(5),
            Duration::from_millis(0),
        );

        let snap = mgr
            .send_command(
                "desk-strip",
                LightCommand::MusicSyncStart {
                    patch: MusicSyncPatch {
                        auto_delay: Some(true),
                        ..Default::default()
                    },
                },
            )
            .await
            .unwrap();
        assert_eq!(snap.state.music_sync.recommended_delay_ms, 175);
        assert_eq!(snap.state.music_sync.effective_delay_ms, 175);
        assert_eq!(snap.state.music_sync.output_transport, "bluetooth");

        let stopped = mgr
            .send_command("desk-strip", LightCommand::MusicSyncStop)
            .await
            .unwrap();
        assert!(!stopped.state.music_sync.active);
        assert!(!mock_audio.counts().2);

        mgr.shutdown().await;
    }
}

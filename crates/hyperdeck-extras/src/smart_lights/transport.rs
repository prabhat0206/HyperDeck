use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BleAdapterStatus {
    pub initialized: bool,
    pub authorization: String,
    pub state: String,
    pub ready: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BleDiscoveredDevice {
    pub peripheral_id: String,
    pub name: String,
    pub rssi: i32,
    pub services: Vec<String>,
    pub has_ffe0: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BleConnectInfo {
    pub write_without_response: bool,
    pub write_with_response: bool,
    pub name: String,
}

pub trait BleTransport: Send + Sync {
    fn adapter_status(&self, init_if_needed: bool) -> BoxFuture<'_, BleAdapterStatus>;
    fn scan(
        &self,
        timeout_sec: f64,
        include_all: bool,
    ) -> BoxFuture<'_, Result<Vec<BleDiscoveredDevice>, String>>;
    fn connect(
        &self,
        peripheral_id: String,
        timeout_sec: f64,
    ) -> BoxFuture<'_, Result<BleConnectInfo, String>>;
    fn disconnect(&self, peripheral_id: String) -> BoxFuture<'_, Result<(), String>>;
    fn is_connected(&self, peripheral_id: String) -> BoxFuture<'_, bool>;
    fn write_ffe1(
        &self,
        peripheral_id: String,
        data: Vec<u8>,
        with_response: bool,
        timeout_sec: f64,
    ) -> BoxFuture<'_, Result<(), String>>;
    fn disconnect_all(&self) -> BoxFuture<'_, ()>;
}

#[cfg(target_os = "macos")]
#[derive(Debug, Default)]
pub struct MacBleTransport;

#[cfg(target_os = "macos")]
impl BleTransport for MacBleTransport {
    fn adapter_status(&self, init_if_needed: bool) -> BoxFuture<'_, BleAdapterStatus> {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let st = hyperdeck_macos::ble::adapter_status(init_if_needed);
                BleAdapterStatus {
                    initialized: st.initialized,
                    authorization: st.authorization,
                    state: st.state,
                    ready: st.ready,
                }
            })
            .await
            .unwrap_or(BleAdapterStatus {
                initialized: false,
                authorization: "unknown".to_string(),
                state: "unknown".to_string(),
                ready: false,
            })
        })
    }

    fn scan(
        &self,
        timeout_sec: f64,
        include_all: bool,
    ) -> BoxFuture<'_, Result<Vec<BleDiscoveredDevice>, String>> {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                hyperdeck_macos::ble::scan_devices(timeout_sec, include_all).map(|list| {
                    list.into_iter()
                        .map(|d| BleDiscoveredDevice {
                            peripheral_id: d.peripheral_id,
                            name: d.name,
                            rssi: d.rssi,
                            services: d.services,
                            has_ffe0: d.has_ffe0,
                        })
                        .collect()
                })
            })
            .await
            .map_err(|e| format!("BLE scan task failed: {e}"))?
        })
    }

    fn connect(
        &self,
        peripheral_id: String,
        timeout_sec: f64,
    ) -> BoxFuture<'_, Result<BleConnectInfo, String>> {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                hyperdeck_macos::ble::connect_device(&peripheral_id, timeout_sec).map(|info| {
                    BleConnectInfo {
                        write_without_response: info.write_without_response,
                        write_with_response: info.write_with_response,
                        name: info.name,
                    }
                })
            })
            .await
            .map_err(|e| format!("BLE connect task failed: {e}"))?
        })
    }

    fn disconnect(&self, peripheral_id: String) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                hyperdeck_macos::ble::disconnect_device(&peripheral_id)
            })
            .await
            .map_err(|e| format!("BLE disconnect task failed: {e}"))?
        })
    }

    fn is_connected(&self, peripheral_id: String) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || hyperdeck_macos::ble::is_connected(&peripheral_id))
                .await
                .unwrap_or(false)
        })
    }

    fn write_ffe1(
        &self,
        peripheral_id: String,
        data: Vec<u8>,
        with_response: bool,
        timeout_sec: f64,
    ) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                hyperdeck_macos::ble::write_ffe1(&peripheral_id, &data, with_response, timeout_sec)
            })
            .await
            .map_err(|e| format!("BLE write task failed: {e}"))?
        })
    }

    fn disconnect_all(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let _ = tokio::task::spawn_blocking(hyperdeck_macos::ble::disconnect_all).await;
        })
    }
}

#[cfg(not(target_os = "macos"))]
#[derive(Debug, Default)]
pub struct UnsupportedBleTransport;

#[cfg(not(target_os = "macos"))]
impl BleTransport for UnsupportedBleTransport {
    fn adapter_status(&self, _init_if_needed: bool) -> BoxFuture<'_, BleAdapterStatus> {
        Box::pin(async {
            BleAdapterStatus {
                initialized: false,
                authorization: "unsupported".to_string(),
                state: "unsupported".to_string(),
                ready: false,
            }
        })
    }

    fn scan(
        &self,
        _timeout_sec: f64,
        _include_all: bool,
    ) -> BoxFuture<'_, Result<Vec<BleDiscoveredDevice>, String>> {
        Box::pin(async { Err("BLE smart lights are only supported on macOS".to_string()) })
    }

    fn connect(
        &self,
        _peripheral_id: String,
        _timeout_sec: f64,
    ) -> BoxFuture<'_, Result<BleConnectInfo, String>> {
        Box::pin(async { Err("BLE smart lights are only supported on macOS".to_string()) })
    }

    fn disconnect(&self, _peripheral_id: String) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    fn is_connected(&self, _peripheral_id: String) -> BoxFuture<'_, bool> {
        Box::pin(async { false })
    }

    fn write_ffe1(
        &self,
        _peripheral_id: String,
        _data: Vec<u8>,
        _with_response: bool,
        _timeout_sec: f64,
    ) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async { Err("BLE smart lights are only supported on macOS".to_string()) })
    }

    fn disconnect_all(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

pub fn default_ble_transport() -> Arc<dyn BleTransport> {
    #[cfg(target_os = "macos")]
    {
        Arc::new(MacBleTransport)
    }
    #[cfg(not(target_os = "macos"))]
    {
        Arc::new(UnsupportedBleTransport)
    }
}

/// Deterministic in-memory BLE transport for unit & integration testing.
#[derive(Debug, Default)]
pub struct MockBleTransport {
    state: Mutex<MockBleState>,
}

#[derive(Debug)]
struct MockBleState {
    status: BleAdapterStatus,
    discovered: Vec<BleDiscoveredDevice>,
    connected: HashSet<String>,
    names: HashMap<String, String>,
    writes: Vec<(String, Vec<u8>, bool)>,
    fail_connect: bool,
    fail_write: bool,
}

impl Default for MockBleState {
    fn default() -> Self {
        Self {
            status: BleAdapterStatus {
                initialized: true,
                authorization: "allowed".to_string(),
                state: "poweredOn".to_string(),
                ready: true,
            },
            discovered: vec![BleDiscoveredDevice {
                peripheral_id: "11111111-2222-3333-4444-555555555555".to_string(),
                name: "LEDDMX-03-BDE8".to_string(),
                rssi: -52,
                services: vec!["FFE0".to_string()],
                has_ffe0: true,
            }],
            connected: HashSet::new(),
            names: HashMap::new(),
            writes: Vec::new(),
            fail_connect: false,
            fail_write: false,
        }
    }
}

impl MockBleTransport {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn set_discovered(&self, devices: Vec<BleDiscoveredDevice>) {
        let mut g = self.state.lock().unwrap();
        g.discovered = devices;
    }

    pub fn set_fail_connect(&self, fail: bool) {
        self.state.lock().unwrap().fail_connect = fail;
    }

    pub fn set_fail_write(&self, fail: bool) {
        self.state.lock().unwrap().fail_write = fail;
    }

    pub fn recorded_writes(&self) -> Vec<(String, Vec<u8>, bool)> {
        self.state.lock().unwrap().writes.clone()
    }

    pub fn clear_writes(&self) {
        self.state.lock().unwrap().writes.clear();
    }
}

impl BleTransport for MockBleTransport {
    fn adapter_status(&self, _init_if_needed: bool) -> BoxFuture<'_, BleAdapterStatus> {
        let st = self.state.lock().unwrap().status.clone();
        Box::pin(async move { st })
    }

    fn scan(
        &self,
        _timeout_sec: f64,
        _include_all: bool,
    ) -> BoxFuture<'_, Result<Vec<BleDiscoveredDevice>, String>> {
        let list = self.state.lock().unwrap().discovered.clone();
        Box::pin(async move { Ok(list) })
    }

    fn connect(
        &self,
        peripheral_id: String,
        _timeout_sec: f64,
    ) -> BoxFuture<'_, Result<BleConnectInfo, String>> {
        let res = {
            let mut g = self.state.lock().unwrap();
            if g.fail_connect {
                Err("Mock connect failure".to_string())
            } else {
                g.connected.insert(peripheral_id.clone());
                let name = g
                    .discovered
                    .iter()
                    .find(|d| d.peripheral_id == peripheral_id)
                    .map(|d| d.name.clone())
                    .or_else(|| g.names.get(&peripheral_id).cloned())
                    .unwrap_or_else(|| "LEDDMX-03-MOCK".to_string());
                Ok(BleConnectInfo {
                    write_without_response: true,
                    write_with_response: true,
                    name,
                })
            }
        };
        Box::pin(async move { res })
    }

    fn disconnect(&self, peripheral_id: String) -> BoxFuture<'_, Result<(), String>> {
        self.state.lock().unwrap().connected.remove(&peripheral_id);
        Box::pin(async { Ok(()) })
    }

    fn is_connected(&self, peripheral_id: String) -> BoxFuture<'_, bool> {
        let ok = self.state.lock().unwrap().connected.contains(&peripheral_id);
        Box::pin(async move { ok })
    }

    fn write_ffe1(
        &self,
        peripheral_id: String,
        data: Vec<u8>,
        with_response: bool,
        _timeout_sec: f64,
    ) -> BoxFuture<'_, Result<(), String>> {
        let res = {
            let mut g = self.state.lock().unwrap();
            if g.fail_write {
                Err("Mock write failure".to_string())
            } else if !g.connected.contains(&peripheral_id) {
                Err("Mock peripheral not connected".to_string())
            } else {
                g.writes.push((peripheral_id, data, with_response));
                Ok(())
            }
        };
        Box::pin(async move { res })
    }

    fn disconnect_all(&self) -> BoxFuture<'_, ()> {
        self.state.lock().unwrap().connected.clear();
        Box::pin(async {})
    }
}

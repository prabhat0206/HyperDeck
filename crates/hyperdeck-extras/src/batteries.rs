use hyperdeck_core::config::ConfigStore;
use hyperdeck_integrations::tool_process::run_tool;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

const NO_REQUEST: i64 = i64::MIN;
const ACTIVE_REFRESH_MS: i64 = 20_000;
const MAC_REFRESH_MS: i64 = 60_000;

static RE_HEADPHONES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)buds|airpods|headphone|headset|earbud|earphone|\bwh-|\bwf-|jabra|bose|beats|sennheiser|soundcore|\bqc\d|xm\d|arctis|hyperx cloud|blackshark|barracuda|kraken|nari|kaira|opus").unwrap()
});
static RE_MOUSE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)mouse|mx master|mx anywhere|pebble|trackball|trackpad|\bm\d{3}\b|g\d{3} |basilisk|viper|deathadder|naga|orochi|cobra|lancehead|mamba").unwrap()
});
static RE_KEYBOARD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)keyboard|keys|\bk\d{3}\b|slim|craft|magic keyboard|blackwidow|huntsman|deathstalker|ornata|tartarus").unwrap()
});
static RE_CONTROLLER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)controller|gamepad|xbox|dualsense|dualshock|joy-con|8bitdo").unwrap()
});
static RE_PEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)pencil|stylus|pen\b").unwrap());
static RE_PRODUCT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""Product"\s*=\s*"(.+)""#).unwrap());
static RE_PCT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""BatteryPercent"\s*=\s*(\d+)"#).unwrap());

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DeviceBattery {
    pub name: String,
    pub level: i32,
    pub kind: String,
    pub charging: Option<bool>,
}

pub struct BatteryMonitor {
    #[allow(dead_code)]
    config: ConfigStore,
    devices: RwLock<Vec<DeviceBattery>>,
    last_request_ms: AtomicI64,
    read_at_ms: Mutex<Option<i64>>,
    shutdown: Arc<Notify>,
}

impl BatteryMonitor {
    pub fn new(config: ConfigStore) -> Arc<Self> {
        Arc::new(Self {
            config,
            devices: RwLock::new(Vec::new()),
            last_request_ms: AtomicI64::new(NO_REQUEST),
            read_at_ms: Mutex::new(None),
            shutdown: Arc::new(Notify::new()),
        })
    }

    pub fn stop(&self) {
        self.shutdown.notify_waiters();
    }

    pub fn snapshot(&self) -> Vec<DeviceBattery> {
        self.last_request_ms.store(mono_ms(), Ordering::Release);
        self.devices.read().unwrap().clone()
    }

    pub fn kind_of(name: &str) -> &'static str {
        if RE_HEADPHONES.is_match(name) {
            "headphones"
        } else if RE_MOUSE.is_match(name) {
            "mouse"
        } else if RE_KEYBOARD.is_match(name) {
            "keyboard"
        } else if RE_CONTROLLER.is_match(name) {
            "controller"
        } else if RE_PEN.is_match(name) {
            "pen"
        } else {
            "other"
        }
    }

    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let interval = if cfg!(target_os = "macos") {
                MAC_REFRESH_MS
            } else {
                ACTIVE_REFRESH_MS
            };
            loop {
                let last_req = self.last_request_ms.load(Ordering::Acquire);
                let now = mono_ms();
                let wanted = last_req != NO_REQUEST && now - last_req < 120_000;
                let due = wanted && {
                    let g = self.read_at_ms.lock().unwrap();
                    g.is_none_or(|at| now - at > interval)
                };
                if due {
                    *self.read_at_ms.lock().unwrap() = Some(now);
                    let list = Self::read_devices().await;
                    *self.devices.write().unwrap() = list;
                }
                tokio::select! {
                    _ = self.shutdown.notified() => break,
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
            }
        })
    }

    async fn read_devices() -> Vec<DeviceBattery> {
        let mut list = Vec::new();
        if cfg!(target_os = "macos") {
            if let Ok(io) = run_tool(
                "ioreg",
                &["-r", "-l", "-k", "BatteryPercent"],
                Duration::from_secs(4),
                None,
                &[],
            )
            .await
            {
                if io.exit_code == 0 {
                    Self::parse_ioreg(&io.output, &mut list);
                }
            }
            if let Ok(sp) = run_tool(
                "system_profiler",
                &["SPBluetoothDataType", "-json"],
                Duration::from_secs(8),
                None,
                &[],
            )
            .await
            {
                if sp.exit_code == 0 {
                    if let Ok(doc) = serde_json::from_str::<Value>(&sp.output) {
                        Self::add_mac_bluetooth_batteries(&doc, &mut list);
                    }
                }
            }
        }
        list.sort_by(|a, b| {
            (a.kind == "laptop")
                .cmp(&(b.kind == "laptop"))
                .then_with(|| a.name.cmp(&b.name))
        });
        list
    }

    pub fn parse_ioreg(raw: &str, list: &mut Vec<DeviceBattery>) {
        let mut product: Option<String> = None;
        for line in raw.lines().map(str::trim) {
            if let Some(cap) = RE_PRODUCT.captures(line) {
                product = Some(cap[1].to_string());
            }
            if let Some(cap) = RE_PCT.captures(line) {
                if let (Some(name), Ok(lvl)) = (product.take(), cap[1].parse::<i32>()) {
                    list.push(DeviceBattery {
                        kind: Self::kind_of(&name).to_string(),
                        name,
                        level: lvl.clamp(0, 100),
                        charging: None,
                    });
                }
            }
        }
    }

    pub fn add_mac_bluetooth_batteries(root: &Value, list: &mut Vec<DeviceBattery>) {
        let Some(sections) = root.get("SPBluetoothDataType").and_then(|v| v.as_array()) else {
            return;
        };
        for section in sections {
            let Some(connected) = section.get("device_connected").and_then(|v| v.as_array()) else {
                continue;
            };
            for dev in connected {
                let Some(obj) = dev.as_object() else {
                    continue;
                };
                for (name, props) in obj {
                    let Some(pobj) = props.as_object() else {
                        continue;
                    };
                    let lvl = |k: &str| {
                        pobj.get(k)
                            .and_then(|v| v.as_str())
                            .and_then(|s| s.trim_end_matches('%').trim().parse::<i32>().ok())
                    };
                    let levels: Vec<i32> = [
                        lvl("device_batteryLevelLeft"),
                        lvl("device_batteryLevelRight"),
                        lvl("device_batteryLevelMain"),
                    ]
                    .into_iter()
                    .flatten()
                    .collect();
                    if levels.is_empty() || list.iter().any(|d| &d.name == name) {
                        continue;
                    }
                    let kind = Self::kind_of(name);
                    list.push(DeviceBattery {
                        name: name.clone(),
                        level: *levels.iter().min().unwrap(),
                        kind: if kind == "other" { "headphones" } else { kind }.to_string(),
                        charging: None,
                    });
                }
            }
        }
    }
}

fn mono_ms() -> i64 {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    START.elapsed().as_millis() as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_ioreg_and_bluetooth_json() {
        let mut out = Vec::new();
        BatteryMonitor::parse_ioreg(
            r#"
            "Product" = "Magic Trackpad"
            "BatteryPercent" = 82
            "#,
            &mut out,
        );
        BatteryMonitor::add_mac_bluetooth_batteries(
            &json!({
                "SPBluetoothDataType": [{
                    "device_connected": [{
                        "AirPods Pro": {
                            "device_batteryLevelLeft": "75%",
                            "device_batteryLevelRight": "65%"
                        }
                    }]
                }]
            }),
            &mut out,
        );
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].kind, "mouse");
        assert_eq!(out[0].level, 82);
        assert_eq!(out[1].kind, "headphones");
        assert_eq!(out[1].level, 65);
    }
}

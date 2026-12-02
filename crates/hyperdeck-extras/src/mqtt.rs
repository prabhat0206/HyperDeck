use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use futures_util::{SinkExt, StreamExt};
use hyperdeck_core::config::{AgentConfig, ConfigStore, MqttAction, MqttConfig, MqttSubscription, WidgetConfig};
use hyperdeck_core::helpers::{check_plain_number, clamp_range, find_panel_widget, format_plain_decimal, ValueRateGate};
use hyperdeck_core::paths::now_unix_ms;
use hyperdeck_core::push::PushStore;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::ring::default_provider;
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, WebPkiSupportedAlgorithms};
use rustls::{CertificateError, DigitallySignedStruct, Error as TlsError, RootCertStore, SignatureScheme};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, Notify};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as WsMessage;

const MAX_SUBSCRIPTIONS: usize = 32;
const MAX_ACTIONS: usize = 32;
const MAX_MESSAGE_BYTES: usize = 64 * 1024;
const MAX_ACTION_PAYLOAD: usize = 1024;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct MqttStatus {
    pub state: String,
    pub last_message_at: Option<i64>,
    pub error_kind: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MqttTestResult {
    pub ok: bool,
    pub error_kind: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedSub {
    pub topic: String,
    pub key: String,
    pub field: Option<String>,
    pub unit: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedMqttConfig {
    pub enabled: bool,
    pub host: String,
    pub port: u16,
    pub websocket: bool,
    pub ws_path: String,
    pub tls: bool,
    pub ca_file: String,
    pub pin_sha256: String,
    pub client_id: String,
    pub username: String,
    pub password: String,
    pub keep_alive_sec: u16,
    pub clean_session: bool,
    pub will_topic: Option<String>,
    pub will_payload: Option<String>,
    pub will_qos: u8,
    pub will_retain: bool,
    pub subscriptions: Vec<NormalizedSub>,
}

impl NormalizedMqttConfig {
    pub fn endpoint_key(&self) -> String {
        let mut s = format!(
            "{}:{}:{}:{}:{}:{}:{}:{}:{}:{}:{}:{}:{}:{}|{}|{}|{}",
            self.host,
            self.port,
            self.websocket,
            self.ws_path,
            self.tls,
            self.ca_file,
            self.pin_sha256,
            self.client_id,
            self.username,
            self.password,
            self.keep_alive_sec,
            self.clean_session,
            self.will_qos,
            self.will_retain,
            self.will_topic.as_deref().unwrap_or(""),
            self.will_payload.as_deref().unwrap_or(""),
            self.subscriptions.len()
        );
        for t in &self.subscriptions {
            s.push('|');
            s.push_str(&t.topic);
            s.push(':');
            s.push_str(&t.key);
        }
        s
    }

    pub fn normalize(raw: &MqttConfig) -> Result<Self, String> {
        let host_raw = raw.host.as_deref().unwrap_or("").trim();
        let host = clean_host(host_raw)
            .ok_or_else(|| "broker host must be a bare host name or IP address".to_string())?;
        let port = if (1..=65535).contains(&raw.port) {
            raw.port as u16
        } else {
            1883
        };
        let websocket = raw.transport.trim().eq_ignore_ascii_case("websocket");
        let ws_path = normalize_ws_path(&raw.web_socket_path);
        let ca_file = clean_field(raw.ca_file.as_deref(), 1024).unwrap_or_default();
        let pin_sha256 = match raw.pinned_fingerprint.as_deref().map(str::trim) {
            Some(p) if !p.is_empty() => normalize_pin(p)?,
            _ => String::new(),
        };
        let mut client_id = clean_field(raw.client_id.as_deref(), 128).unwrap_or_default();
        if client_id.is_empty() {
            client_id = format!("hyperdeck-{}", hostname_tag());
        }
        let username = clean_field(raw.username.as_deref(), 256).unwrap_or_default();
        let password = raw
            .password
            .as_deref()
            .filter(|p| !p.is_empty())
            .map(|p| p.chars().take(1024).collect())
            .unwrap_or_default();
        let keep_alive_sec = if raw.keep_alive_sec <= 0 {
            60
        } else {
            raw.keep_alive_sec.clamp(5, 600) as u16
        };
        let will_topic = clean_field(raw.will_topic.as_deref(), 256)
            .filter(|w| !w.contains('+') && !w.contains('#') && !w.contains('\0'));
        let will_payload = if will_topic.is_some() {
            raw.will_payload
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|s| s.chars().take(1024).collect())
        } else {
            None
        };
        let will_qos = raw.will_qos.clamp(0, 2) as u8;
        let will_retain = will_topic.is_some() && raw.will_retain;
        let subscriptions = normalize_subscriptions(&raw.subscriptions);

        Ok(Self {
            enabled: raw.enabled,
            host,
            port,
            websocket,
            ws_path,
            tls: raw.tls,
            ca_file,
            pin_sha256,
            client_id,
            username,
            password,
            keep_alive_sec,
            clean_session: raw.clean_session,
            will_topic,
            will_payload,
            will_qos,
            will_retain,
            subscriptions,
        })
    }
}

fn clean_host(raw: &str) -> Option<String> {
    let mut h = raw.trim();
    if h.starts_with('[') && h.ends_with(']') && h.len() >= 2 {
        h = &h[1..h.len() - 1];
    }
    if h.is_empty()
        || h.len() > 253
        || h.chars().any(|c| {
            c.is_control() || matches!(c, '/' | '\\' | '@' | '?' | '#' | ' ' | '[' | ']')
        })
    {
        return None;
    }
    Some(h.to_string())
}

fn normalize_ws_path(raw: &str) -> String {
    let mut p = raw.trim().to_string();
    if p.is_empty() {
        return "/mqtt".to_string();
    }
    if !p.starts_with('/') {
        p.insert(0, '/');
    }
    if p.len() > 200
        || p.chars()
            .any(|c| c.is_control() || matches!(c, ' ' | '?' | '#' | '\\'))
    {
        "/mqtt".to_string()
    } else {
        p
    }
}

fn clean_field(raw: Option<&str>, max: usize) -> Option<String> {
    let t: String = raw?
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_string();
    if t.is_empty() {
        None
    } else {
        Some(t.chars().take(max).collect())
    }
}

fn hostname_tag() -> String {
    let raw = std::process::Command::new("hostname")
        .arg("-s")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .unwrap_or_else(|| "host".to_string());
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(24)
        .collect();
    if cleaned.is_empty() {
        "host".to_string()
    } else {
        cleaned
    }
}

fn normalize_pin(pin: &str) -> Result<String, String> {
    let hex: String = pin
        .chars()
        .filter(|c| *c != ':' && *c != ' ' && *c != '-')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if hex.len() != 64 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("pinnedFingerprint must be 64 hex characters".to_string());
    }
    Ok(hex)
}

fn normalize_subscriptions(subs: &[MqttSubscription]) -> Vec<NormalizedSub> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for s in subs {
        if out.len() >= MAX_SUBSCRIPTIONS {
            break;
        }
        let Some(topic) = s.topic.as_deref().map(str::trim).filter(|t| validate_topic_filter(t)) else {
            continue;
        };
        let Some(key) = s.key.as_deref().map(str::trim).filter(|k| PushStore::valid_key(k)) else {
            continue;
        };
        if !seen.insert(key.to_string()) {
            continue;
        }
        out.push(NormalizedSub {
            topic: topic.to_string(),
            key: key.to_string(),
            field: clean_field(s.field.as_deref(), 128),
            unit: clean_field(s.unit.as_deref(), 16),
        });
    }
    out
}

pub fn validate_topic_filter(filter: &str) -> bool {
    if filter.is_empty()
        || filter.len() > 256
        || filter.chars().any(char::is_control)
        || filter.starts_with("$share/")
    {
        return false;
    }
    let parts: Vec<&str> = filter.split('/').collect();
    for (i, seg) in parts.iter().enumerate() {
        if seg.contains('#') {
            if *seg != "#" || i != parts.len() - 1 {
                return false;
            }
        } else if seg.contains('+') && *seg != "+" {
            return false;
        }
    }
    true
}

pub fn valid_publish_topic(topic: &str) -> bool {
    !topic.is_empty()
        && topic.len() <= 256
        && !topic.starts_with('$')
        && !topic
            .chars()
            .any(|c| c.is_control() || c == '+' || c == '#')
}

pub fn topic_matches(filter: &str, topic: &str) -> bool {
    if filter == "#" {
        return !topic.starts_with('$');
    }
    let f_parts: Vec<&str> = filter.split('/').collect();
    let t_parts: Vec<&str> = topic.split('/').collect();
    if f_parts.first() == Some(&"+") || f_parts.first() == Some(&"#") {
        if topic.starts_with('$') {
            return false;
        }
    }
    for i in 0..f_parts.len() {
        if f_parts[i] == "#" {
            return true;
        }
        if i >= t_parts.len() {
            return false;
        }
        if f_parts[i] != "+" && f_parts[i] != t_parts[i] {
            return false;
        }
    }
    f_parts.len() == t_parts.len()
}

pub struct MqttFeed {
    push: PushStore,
    rules: RwLock<Vec<NormalizedSub>>,
    slots: Mutex<HashMap<String, (Option<Instant>, Option<Value>)>>,
}

impl MqttFeed {
    pub fn new(push: PushStore) -> Arc<Self> {
        Arc::new(Self {
            push,
            rules: RwLock::new(Vec::new()),
            slots: Mutex::new(HashMap::new()),
        })
    }

    pub fn set_subscriptions(&self, subs: Vec<NormalizedSub>) {
        *self.rules.write().unwrap() = subs;
    }

    pub fn on_message(&self, topic: &str, payload: &[u8]) {
        if payload.len() > MAX_MESSAGE_BYTES {
            return;
        }
        let rules = self.rules.read().unwrap().clone();
        if rules.is_empty() {
            return;
        }
        let Ok(raw_text) = std::str::from_utf8(payload) else {
            return;
        };
        for rule in &rules {
            if !topic_matches(&rule.topic, topic) {
                continue;
            }
            let Some(val) = Self::value_of(raw_text, rule.field.as_deref(), rule.unit.as_deref())
            else {
                continue;
            };
            self.offer(&rule.key, val);
        }
    }

    fn offer(&self, key: &str, val: Value) {
        let write_now = {
            let mut slots = self.slots.lock().unwrap();
            let slot = slots.entry(key.to_string()).or_insert((None, None));
            let due = slot
                .0
                .is_none_or(|at| at.elapsed() >= Duration::from_secs(1));
            if due {
                slot.1 = None;
                slot.0 = Some(Instant::now());
                true
            } else {
                slot.1 = Some(val.clone());
                false
            }
        };
        if write_now {
            let _ = self.push.set(key, val, None);
        }
    }

    pub fn flush(&self, all: bool) {
        let ready: Vec<(String, Value)> = {
            let mut slots = self.slots.lock().unwrap();
            let mut out = Vec::new();
            for (k, slot) in slots.iter_mut() {
                let due = slot
                    .0
                    .is_none_or(|at| at.elapsed() >= Duration::from_secs(1));
                if (all || due) && slot.1.is_some() {
                    if let Some(v) = slot.1.take() {
                        slot.0 = Some(Instant::now());
                        out.push((k.clone(), v));
                    }
                }
            }
            out
        };
        if ready.is_empty() {
            return;
        }
        for (k, v) in ready {
            let _ = self.push.set(&k, v, None);
        }
    }

    pub fn value_of(payload: &str, field: Option<&str>, unit: Option<&str>) -> Option<Value> {
        let text = payload.trim();
        if text.is_empty() {
            return None;
        }
        let val = if let Some(dot_path) = field.filter(|s| !s.is_empty()) {
            let json: Value = serde_json::from_str(text).ok()?;
            let mut cur = &json;
            for seg in dot_path.split('.') {
                if let Some(obj) = cur.as_object() {
                    cur = obj.get(seg)?;
                } else if let Some(arr) = cur.as_array() {
                    let idx: usize = seg.parse().ok()?;
                    cur = arr.get(idx)?;
                } else {
                    return None;
                }
            }
            if cur.is_null() {
                return None;
            }
            cur.clone()
        } else if text.starts_with('{') || text.starts_with('[') {
            serde_json::from_str::<Value>(text).unwrap_or_else(|_| PushStore::parse_scalar_value(text))
        } else {
            PushStore::parse_scalar_value(text)
        };
        if let Some(u) = unit.filter(|s| !s.is_empty()) {
            if val.is_number() || val.is_string() {
                return Some(json!({ "value": val, "unit": u }));
            }
        }
        Some(val)
    }
}

#[derive(Debug, Clone)]
pub struct MqttRefusal {
    pub status: u16,
    pub code: String,
    pub error: String,
}

pub struct MqttActions {
    config: ConfigStore,
    push: PushStore,
    conn: Arc<MqttConnection>,
    gate: ValueRateGate,
}

impl MqttActions {
    pub fn new(config: ConfigStore, push: PushStore, conn: Arc<MqttConnection>) -> Arc<Self> {
        Arc::new(Self {
            config,
            push,
            conn,
            gate: ValueRateGate::default(),
        })
    }

    pub fn listed_in(w: &WidgetConfig) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for item in w.opt_str("actions").unwrap_or("").split(',') {
            let t = item.trim();
            if !t.is_empty() && seen.insert(t.to_string()) {
                out.push(t.to_string());
            }
        }
        out
    }

    pub fn allowed(
        cfg: &AgentConfig,
        device_id: Option<&str>,
        widget: Option<&str>,
        id: &str,
    ) -> Option<MqttAction> {
        let w_id = widget.filter(|s| !s.is_empty())?;
        let found = find_panel_widget(cfg, device_id, Some(w_id), "mqtt")?;
        if found.opt_bool("control") != Some(true) {
            return None;
        }
        if !Self::listed_in(&found).iter().any(|s| s == id) {
            return None;
        }
        cfg.mqtt
            .actions
            .iter()
            .take(MAX_ACTIONS)
            .find(|a| a.id.as_deref() == Some(id) && a.topic.as_deref().is_some_and(valid_publish_topic))
            .cloned()
    }

    pub fn payload_for(
        &self,
        act: &MqttAction,
        value: Option<&str>,
    ) -> Result<String, MqttRefusal> {
        let kind = act.kind.as_deref().unwrap_or("button").to_ascii_lowercase();
        let payload = act.payload.as_deref().unwrap_or("");
        match kind.as_str() {
            "slider" => {
                let Some(raw) = value else {
                    return Err(MqttRefusal {
                        status: 400,
                        code: "value".to_string(),
                        error: "This action needs a value.".to_string(),
                    });
                };
                let Some(range) = act.range.as_ref() else {
                    return Err(MqttRefusal {
                        status: 400,
                        code: "value".to_string(),
                        error: "This slider has no configured range.".to_string(),
                    });
                };
                let n = match check_plain_number(Some(raw)) {
                    Ok(v) => v,
                    Err(err) => {
                        return Err(MqttRefusal {
                            status: 400,
                            code: "value".to_string(),
                            error: err,
                        });
                    }
                };
                let r = clamp_range(range);
                let clamped = n.clamp(r.min, r.max);
                let num_str = format_plain_decimal(clamped);
                let msg = payload.replace("{value}", &num_str);
                if msg.len() > MAX_ACTION_PAYLOAD {
                    return Err(MqttRefusal {
                        status: 400,
                        code: "value".to_string(),
                        error: "Message too long.".to_string(),
                    });
                }
                Ok(msg)
            }
            "toggle" => {
                if value.is_some() {
                    return Err(MqttRefusal {
                        status: 400,
                        code: "value".to_string(),
                        error: "This action takes no value.".to_string(),
                    });
                }
                let Some(sk) = act.state_key.as_deref() else {
                    return Err(MqttRefusal {
                        status: 409,
                        code: "state-unknown".to_string(),
                        error: "The state of this toggle is not known yet.".to_string(),
                    });
                };
                let Some(cur) = self.push.get(sk) else {
                    return Err(MqttRefusal {
                        status: 409,
                        code: "state-unknown".to_string(),
                        error: "The state of this toggle is not known yet.".to_string(),
                    });
                };
                let is_on = push_val_is_on(&cur.data);
                Ok(if is_on {
                    act.payload_off.clone().unwrap_or_default()
                } else {
                    payload.to_string()
                })
            }
            _ => {
                if value.is_some() {
                    return Err(MqttRefusal {
                        status: 400,
                        code: "value".to_string(),
                        error: "This action takes no value.".to_string(),
                    });
                }
                Ok(payload.to_string())
            }
        }
    }

    pub async fn run_async(
        &self,
        device_id: Option<&str>,
        widget: Option<&str>,
        id: &str,
        value: Option<&str>,
    ) -> Result<(), MqttRefusal> {
        let cfg = self.config.get();
        let Some(act) = Self::allowed(&cfg, device_id, widget, id) else {
            return Err(MqttRefusal {
                status: 403,
                code: "not-allowed".to_string(),
                error: "This action is not on an MQTT widget that may control it.".to_string(),
            });
        };
        let payload = self.payload_for(&act, value)?;
        let rate_key = format!("mqtt:{}", id);
        if !self.gate.try_take(&rate_key) {
            return Err(MqttRefusal {
                status: 429,
                code: "rate".to_string(),
                error: "At most 4 messages a second for one action.".to_string(),
            });
        }
        let topic = act.topic.unwrap_or_default();
        let qos = act.qos.clamp(0, 2) as u8;
        match self.conn.publish(&topic, payload.as_bytes(), qos, act.retain).await {
            Ok(()) => Ok(()),
            Err(PublishErr::NotConnected) => Err(MqttRefusal {
                status: 409,
                code: "not-connected".to_string(),
                error: "MQTT is not connected.".to_string(),
            }),
            Err(PublishErr::Refused) => Err(MqttRefusal {
                status: 502,
                code: "refused".to_string(),
                error: "The broker did not take the message.".to_string(),
            }),
        }
    }
}

fn push_val_is_on(v: &Value) -> bool {
    if let Some(b) = v.as_bool() {
        return b;
    }
    if let Some(n) = v.as_f64() {
        return n != 0.0;
    }
    if let Some(s) = v.as_str() {
        let lower = s.trim().to_ascii_lowercase();
        return matches!(lower.as_str(), "on" | "true" | "1" | "yes" | "open" | "active");
    }
    if let Some(obj) = v.as_object() {
        if let Some(inner) = obj.get("value") {
            return push_val_is_on(inner);
        }
    }
    false
}

#[derive(Debug, Clone, Copy)]
pub enum PublishErr {
    NotConnected,
    Refused,
}

enum OutPacket {
    Publish {
        topic: String,
        payload: Vec<u8>,
        qos: u8,
        retain: bool,
        reply: Option<tokio::sync::oneshot::Sender<Result<(), PublishErr>>>,
    },
}

pub struct MqttConnection {
    config: ConfigStore,
    feed: Arc<MqttFeed>,
    status: RwLock<MqttStatus>,
    cmd_tx: Mutex<Option<mpsc::UnboundedSender<OutPacket>>>,
    connected_flag: AtomicBool,
    wake: Arc<Notify>,
    shutdown: Arc<Notify>,
}

impl MqttConnection {
    pub fn new(config: ConfigStore, feed: Arc<MqttFeed>) -> Arc<Self> {
        Arc::new(Self {
            config,
            feed,
            status: RwLock::new(MqttStatus {
                state: "off".to_string(),
                last_message_at: None,
                error_kind: None,
            }),
            cmd_tx: Mutex::new(None),
            connected_flag: AtomicBool::new(false),
            wake: Arc::new(Notify::new()),
            shutdown: Arc::new(Notify::new()),
        })
    }

    pub fn stop(&self) {
        self.shutdown.notify_waiters();
    }

    pub fn notify_config_changed(&self) {
        self.wake.notify_waiters();
    }

    pub fn status(&self) -> MqttStatus {
        self.status.read().unwrap().clone()
    }

    pub async fn publish(
        &self,
        topic: &str,
        payload: &[u8],
        qos: u8,
        retain: bool,
    ) -> Result<(), PublishErr> {
        if !self.connected_flag.load(Ordering::Acquire) {
            return Err(PublishErr::NotConnected);
        }
        let tx = self.cmd_tx.lock().unwrap().clone();
        let Some(sender) = tx else {
            return Err(PublishErr::NotConnected);
        };
        let (rtx, rrx) = tokio::sync::oneshot::channel();
        sender
            .send(OutPacket::Publish {
                topic: topic.to_string(),
                payload: payload.to_vec(),
                qos: qos.min(2),
                retain,
                reply: Some(rtx),
            })
            .map_err(|_| PublishErr::NotConnected)?;
        tokio::time::timeout(Duration::from_secs(10), rrx)
            .await
            .map_err(|_| PublishErr::Refused)?
            .map_err(|_| PublishErr::NotConnected)?
    }

    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut backoff_sec = 2u64;
            loop {
                let cfg = self.config.get().mqtt;
                if !cfg.enabled || cfg.host.as_deref().is_none_or(|s| s.trim().is_empty()) {
                    self.connected_flag.store(false, Ordering::Release);
                    *self.cmd_tx.lock().unwrap() = None;
                    self.feed.set_subscriptions(Vec::new());
                    self.feed.flush(true);
                    *self.status.write().unwrap() = MqttStatus {
                        state: "off".to_string(),
                        last_message_at: None,
                        error_kind: None,
                    };
                    tokio::select! {
                        _ = self.shutdown.notified() => break,
                        _ = self.wake.notified() => {}
                        _ = tokio::time::sleep(Duration::from_secs(3)) => {}
                    }
                    backoff_sec = 2;
                    continue;
                }

                let norm = match NormalizedMqttConfig::normalize(&cfg) {
                    Ok(n) => n,
                    Err(_) => {
                        self.connected_flag.store(false, Ordering::Release);
                        *self.status.write().unwrap() = MqttStatus {
                            state: "error".to_string(),
                            last_message_at: self.status.read().unwrap().last_message_at,
                            error_kind: Some("config".to_string()),
                        };
                        tokio::select! {
                            _ = self.shutdown.notified() => break,
                            _ = self.wake.notified() => {}
                            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                        }
                        continue;
                    }
                };

                self.feed.set_subscriptions(norm.subscriptions.clone());
                *self.status.write().unwrap() = MqttStatus {
                    state: "connecting".to_string(),
                    last_message_at: self.status.read().unwrap().last_message_at,
                    error_kind: None,
                };

                let res = self.run_session(&norm).await;
                self.connected_flag.store(false, Ordering::Release);
                *self.cmd_tx.lock().unwrap() = None;
                self.feed.flush(true);

                match res {
                    Ok(()) => {
                        backoff_sec = 2;
                    }
                    Err((kind, _)) => {
                        *self.status.write().unwrap() = MqttStatus {
                            state: "error".to_string(),
                            last_message_at: self.status.read().unwrap().last_message_at,
                            error_kind: Some(kind),
                        };
                    }
                }

                tokio::select! {
                    _ = self.shutdown.notified() => break,
                    _ = self.wake.notified() => { backoff_sec = 2; }
                    _ = tokio::time::sleep(Duration::from_secs(backoff_sec)) => {}
                }
                backoff_sec = (backoff_sec * 2).min(60);
            }
        })
    }

    async fn run_session(&self, norm: &NormalizedMqttConfig) -> Result<(), (String, String)> {
        let mut transport = connect_mqtt_transport(norm).await?;
        let packet_id = AtomicU16::new(1);

        let connect_pkt = encode_connect(norm);
        transport
            .write_all(&connect_pkt)
            .await
            .map_err(|e| ("other".to_string(), e.to_string()))?;

        let connack = tokio::time::timeout(Duration::from_secs(10), read_packet(&mut transport))
            .await
            .map_err(|_| ("timeout".to_string(), "timed out waiting for CONNACK".to_string()))??;
        if connack.pkt_type != 2 || connack.body.len() < 2 {
            return Err(("protocol".to_string(), "expected CONNACK".to_string()));
        }
        let rc = connack.body[1];
        if rc != 0 {
            let kind = if rc == 4 || rc == 5 { "auth" } else { "refused" };
            return Err((kind.to_string(), format!("broker rejected connection (code {})", rc)));
        }

        if !norm.subscriptions.is_empty() {
            let pid = next_pid(&packet_id);
            let sub_pkt = encode_subscribe(pid, &norm.subscriptions);
            transport
                .write_all(&sub_pkt)
                .await
                .map_err(|e| ("other".to_string(), e.to_string()))?;
        }

        let (tx, mut rx) = mpsc::unbounded_channel::<OutPacket>();
        *self.cmd_tx.lock().unwrap() = Some(tx);
        self.connected_flag.store(true, Ordering::Release);
        {
            let mut st = self.status.write().unwrap();
            st.state = "connected".to_string();
            st.error_kind = None;
        }

        let mut keepalive = tokio::time::interval(Duration::from_secs(norm.keep_alive_sec as u64));
        keepalive.tick().await;
        let mut flush_tick = tokio::time::interval(Duration::from_millis(500));
        flush_tick.tick().await;
        let endpoint_key = norm.endpoint_key();

        let mut pending_puback: HashMap<u16, tokio::sync::oneshot::Sender<Result<(), PublishErr>>> =
            HashMap::new();
        let mut loop_err: Result<(), (String, String)> = Ok(());

        loop {
            tokio::select! {
                _ = self.shutdown.notified() => {
                    let _ = transport.write_all(&[0xE0, 0x00]).await;
                    break;
                }
                _ = self.wake.notified() => {
                    let cur = NormalizedMqttConfig::normalize(&self.config.get().mqtt);
                    if cur.as_ref().map(|c| c.endpoint_key()).ok().as_deref() != Some(endpoint_key.as_str())
                        || !self.config.get().mqtt.enabled
                    {
                        let _ = transport.write_all(&[0xE0, 0x00]).await;
                        break;
                    }
                }
                _ = keepalive.tick() => {
                    if let Err(e) = transport.write_all(&[0xC0, 0x00]).await {
                        loop_err = Err(("other".to_string(), e.to_string()));
                        break;
                    }
                }
                _ = flush_tick.tick() => {
                    self.feed.flush(false);
                }
                Some(cmd) = rx.recv() => {
                    match cmd {
                        OutPacket::Publish { topic, payload, qos, retain, reply } => {
                            let pid = if qos > 0 { next_pid(&packet_id) } else { 0 };
                            let pkt = encode_publish(&topic, &payload, qos, retain, pid);
                            if let Err(e) = transport.write_all(&pkt).await {
                                if let Some(r) = reply {
                                    let _ = r.send(Err(PublishErr::Refused));
                                }
                                loop_err = Err(("other".to_string(), e.to_string()));
                                break;
                            }
                            if qos == 0 {
                                if let Some(r) = reply {
                                    let _ = r.send(Ok(()));
                                }
                            } else if let Some(r) = reply {
                                pending_puback.insert(pid, r);
                            }
                        }
                    }
                }
                pkt_res = read_packet(&mut transport) => {
                    let pkt = match pkt_res {
                        Ok(p) => p,
                        Err(e) => {
                            loop_err = Err(e);
                            break;
                        }
                    };
                    match pkt.pkt_type {
                        3 => {
                            if let Some((topic, payload, pid_opt)) = decode_publish(&pkt) {
                                let qos = (pkt.flags >> 1) & 0x03;
                                if qos == 1 {
                                    if let Some(pid) = pid_opt {
                                        let _ = transport.write_all(&encode_ack(0x40, pid)).await;
                                    }
                                } else if qos == 2 {
                                    if let Some(pid) = pid_opt {
                                        let _ = transport.write_all(&encode_ack(0x50, pid)).await;
                                    }
                                }
                                self.feed.on_message(&topic, &payload);
                                self.status.write().unwrap().last_message_at = Some(now_unix_ms());
                            }
                        }
                        4 | 7 => {
                            if pkt.body.len() >= 2 {
                                let pid = u16::from_be_bytes([pkt.body[0], pkt.body[1]]);
                                if let Some(r) = pending_puback.remove(&pid) {
                                    let _ = r.send(Ok(()));
                                }
                            }
                        }
                        5 => {
                            if pkt.body.len() >= 2 {
                                let pid = u16::from_be_bytes([pkt.body[0], pkt.body[1]]);
                                let _ = transport.write_all(&encode_ack(0x62, pid)).await;
                            }
                        }
                        6 => {
                            if pkt.body.len() >= 2 {
                                let pid = u16::from_be_bytes([pkt.body[0], pkt.body[1]]);
                                let _ = transport.write_all(&encode_ack(0x70, pid)).await;
                            }
                        }
                        9 | 13 => {}
                        _ => {}
                    }
                }
            }
        }
        for (_, r) in pending_puback {
            let _ = r.send(Err(PublishErr::NotConnected));
        }
        loop_err
    }

    pub async fn test_connection(raw: &MqttConfig) -> MqttTestResult {
        let norm = match NormalizedMqttConfig::normalize(raw) {
            Ok(n) => n,
            Err(msg) => {
                return MqttTestResult {
                    ok: false,
                    error_kind: "config".to_string(),
                    message: msg,
                };
            }
        };
        let fut = async {
            let mut tr = connect_mqtt_transport(&norm).await?;
            tr.write_all(&encode_connect(&norm))
                .await
                .map_err(|e| ("other".to_string(), e.to_string()))?;
            let connack = read_packet(&mut tr).await?;
            let _ = tr.write_all(&[0xE0, 0x00]).await;
            if connack.pkt_type != 2 || connack.body.len() < 2 {
                return Err(("protocol".to_string(), "Unexpected broker response".to_string()));
            }
            let rc = connack.body[1];
            if rc != 0 {
                let kind = if rc == 4 || rc == 5 { "auth" } else { "refused" };
                return Err((
                    kind.to_string(),
                    if kind == "auth" {
                        "Authentication rejected".to_string()
                    } else {
                        "Broker refused the connection".to_string()
                    },
                ));
            }
            Ok(())
        };
        match tokio::time::timeout(Duration::from_secs(10), fut).await {
            Ok(Ok(())) => MqttTestResult {
                ok: true,
                error_kind: String::new(),
                message: "Connected".to_string(),
            },
            Ok(Err((kind, msg))) => MqttTestResult {
                ok: false,
                error_kind: kind,
                message: msg,
            },
            Err(_) => MqttTestResult {
                ok: false,
                error_kind: "timeout".to_string(),
                message: "Broker did not answer in time".to_string(),
            },
        }
    }
}

fn next_pid(counter: &AtomicU16) -> u16 {
    loop {
        let cur = counter.fetch_add(1, Ordering::Relaxed);
        if cur != 0 {
            return cur;
        }
    }
}

enum MqttTransport {
    Stream(Pin<Box<dyn AsyncReadWrite + Send>>),
    Ws {
        ws: tokio_tungstenite::WebSocketStream<Pin<Box<dyn AsyncReadWrite + Send>>>,
        read_buf: Vec<u8>,
        read_pos: usize,
    },
}

trait AsyncReadWrite: AsyncRead + AsyncWrite {}
impl<T: AsyncRead + AsyncWrite + ?Sized> AsyncReadWrite for T {}

impl MqttTransport {
    async fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), (String, String)> {
        match self {
            MqttTransport::Stream(s) => s
                .read_exact(buf)
                .await
                .map(|_| ())
                .map_err(|e| ("other".to_string(), e.to_string())),
            MqttTransport::Ws {
                ws,
                read_buf,
                read_pos,
            } => {
                let mut written = 0;
                while written < buf.len() {
                    if *read_pos < read_buf.len() {
                        let avail = &read_buf[*read_pos..];
                        let take = avail.len().min(buf.len() - written);
                        buf[written..written + take].copy_from_slice(&avail[..take]);
                        *read_pos += take;
                        written += take;
                        continue;
                    }
                    read_buf.clear();
                    *read_pos = 0;
                    match ws.next().await {
                        Some(Ok(WsMessage::Binary(b))) => {
                            read_buf.extend_from_slice(&b);
                        }
                        Some(Ok(WsMessage::Ping(p))) => {
                            let _ = ws.send(WsMessage::Pong(p)).await;
                        }
                        Some(Ok(WsMessage::Close(_))) | None => {
                            return Err(("other".to_string(), "connection closed".to_string()));
                        }
                        Some(Ok(_)) => {}
                        Some(Err(e)) => {
                            return Err(("other".to_string(), e.to_string()));
                        }
                    }
                }
                Ok(())
            }
        }
    }

    async fn write_all(&mut self, data: &[u8]) -> std::io::Result<()> {
        match self {
            MqttTransport::Stream(s) => {
                s.write_all(data).await?;
                s.flush().await
            }
            MqttTransport::Ws { ws, .. } => ws
                .send(WsMessage::Binary(data.to_vec().into()))
                .await
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e)),
        }
    }
}

#[derive(Debug)]
struct PinnedCertVerifier {
    pin: [u8; 32],
    algs: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for PinnedCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let digest = Sha256::digest(end_entity.as_ref());
        if digest.as_slice() == self.pin {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(TlsError::InvalidCertificate(CertificateError::BadSignature))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls12_signature(message, cert, dss, &self.algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

fn load_ca_certs(path: &str) -> Result<Vec<CertificateDer<'static>>, String> {
    let bytes = std::fs::read(Path::new(path)).map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&bytes);
    if text.contains("-----BEGIN CERTIFICATE-----") {
        let mut out = Vec::new();
        let mut rest = text.as_ref();
        while let Some(start) = rest.find("-----BEGIN CERTIFICATE-----") {
            let after = &rest[start + "-----BEGIN CERTIFICATE-----".len()..];
            let Some(end) = after.find("-----END CERTIFICATE-----") else {
                break;
            };
            let b64: String = after[..end].chars().filter(|c| !c.is_whitespace()).collect();
            let der = B64
                .decode(b64.as_bytes())
                .map_err(|_| "invalid PEM certificate".to_string())?;
            out.push(CertificateDer::from(der));
            rest = &after[end + "-----END CERTIFICATE-----".len()..];
        }
        if out.is_empty() {
            return Err("no certificates found in CA file".to_string());
        }
        Ok(out)
    } else {
        Ok(vec![CertificateDer::from(bytes)])
    }
}

fn build_tls_connector(norm: &NormalizedMqttConfig) -> Result<tokio_rustls::TlsConnector, (String, String)> {
    let provider = default_provider();
    let _ = provider.clone().install_default();
    if !norm.pin_sha256.is_empty() {
        let mut pin = [0u8; 32];
        for i in 0..32 {
            pin[i] = u8::from_str_radix(&norm.pin_sha256[i * 2..i * 2 + 2], 16)
                .map_err(|_| ("config".to_string(), "invalid SHA-256 pin".to_string()))?;
        }
        let verifier = Arc::new(PinnedCertVerifier {
            pin,
            algs: provider.signature_verification_algorithms,
        });
        let cfg = rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth();
        return Ok(tokio_rustls::TlsConnector::from(Arc::new(cfg)));
    }

    let mut roots = RootCertStore::empty();
    if !norm.ca_file.is_empty() {
        let certs = load_ca_certs(&norm.ca_file)
            .map_err(|e| ("config".to_string(), format!("cannot read CA file: {}", e)))?;
        for c in certs {
            roots
                .add(c)
                .map_err(|_| ("config".to_string(), "invalid CA certificate".to_string()))?;
        }
    } else {
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    }
    let cfg = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(tokio_rustls::TlsConnector::from(Arc::new(cfg)))
}

async fn connect_mqtt_transport(norm: &NormalizedMqttConfig) -> Result<MqttTransport, (String, String)> {
    let tcp = tokio::time::timeout(
        Duration::from_secs(10),
        TcpStream::connect((norm.host.as_str(), norm.port)),
    )
    .await
    .map_err(|_| ("timeout".to_string(), "connection timed out".to_string()))?
    .map_err(|e| classify_io_err(&e))?;

    let stream: Pin<Box<dyn AsyncReadWrite + Send>> = if norm.tls {
        let connector = build_tls_connector(norm)?;
        let sname = ServerName::try_from(norm.host.clone())
            .map_err(|_| ("config".to_string(), "invalid server hostname".to_string()))?;
        let tls = tokio::time::timeout(Duration::from_secs(10), connector.connect(sname, tcp))
            .await
            .map_err(|_| ("timeout".to_string(), "TLS handshake timed out".to_string()))?
            .map_err(|e| ("tls".to_string(), format!("TLS error: {}", e)))?;
        Box::pin(tls)
    } else {
        Box::pin(tcp)
    };

    if norm.websocket {
        let scheme = if norm.tls { "wss" } else { "ws" };
        let ws_url = format!("{}://{}:{}{}", scheme, norm.host, norm.port, norm.ws_path);
        let mut req = ws_url
            .into_client_request()
            .map_err(|e| ("config".to_string(), e.to_string()))?;
        req.headers_mut()
            .insert("Sec-WebSocket-Protocol", "mqtt".parse().unwrap());
        let (ws, _) = tokio::time::timeout(
            Duration::from_secs(10),
            tokio_tungstenite::client_async(req, stream),
        )
        .await
        .map_err(|_| ("timeout".to_string(), "WebSocket handshake timed out".to_string()))?
        .map_err(|e| ("protocol".to_string(), e.to_string()))?;
        Ok(MqttTransport::Ws {
            ws,
            read_buf: Vec::new(),
            read_pos: 0,
        })
    } else {
        Ok(MqttTransport::Stream(stream))
    }
}

fn classify_io_err(e: &std::io::Error) -> (String, String) {
    use std::io::ErrorKind;
    let kind = match e.kind() {
        ErrorKind::ConnectionRefused => "refused",
        ErrorKind::TimedOut => "timeout",
        ErrorKind::NotFound | ErrorKind::AddrNotAvailable => "dns",
        _ => {
            let msg = e.to_string().to_ascii_lowercase();
            if msg.contains("dns") || msg.contains("lookup") || msg.contains("nodename") {
                "dns"
            } else if msg.contains("refused") {
                "refused"
            } else {
                "other"
            }
        }
    };
    (kind.to_string(), e.to_string())
}

// --- MQTT 3.1.1 Packet Codec ---

struct RawPacket {
    pkt_type: u8,
    flags: u8,
    body: Vec<u8>,
}

async fn read_packet(tr: &mut MqttTransport) -> Result<RawPacket, (String, String)> {
    let mut header = [0u8; 1];
    tr.read_exact(&mut header).await?;
    let pkt_type = header[0] >> 4;
    let flags = header[0] & 0x0f;

    let mut mult = 1usize;
    let mut len = 0usize;
    for _ in 0..4 {
        let mut b = [0u8; 1];
        tr.read_exact(&mut b).await?;
        len += ((b[0] & 0x7f) as usize) * mult;
        if (b[0] & 0x80) == 0 {
            break;
        }
        mult *= 128;
    }
    if len > 256 * 1024 {
        return Err(("protocol".to_string(), "MQTT packet too large".to_string()));
    }
    let mut body = vec![0u8; len];
    if len > 0 {
        tr.read_exact(&mut body).await?;
    }
    Ok(RawPacket {
        pkt_type,
        flags,
        body,
    })
}

fn push_varlen(out: &mut Vec<u8>, mut len: usize) {
    loop {
        let mut enc = (len % 128) as u8;
        len /= 128;
        if len > 0 {
            enc |= 0x80;
        }
        out.push(enc);
        if len == 0 {
            break;
        }
    }
}

fn push_utf8(out: &mut Vec<u8>, s: &str) {
    let b = s.as_bytes();
    out.extend_from_slice(&(b.len() as u16).to_be_bytes());
    out.extend_from_slice(b);
}

fn wrap_packet(first_byte: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + body.len());
    out.push(first_byte);
    push_varlen(&mut out, body.len());
    out.extend_from_slice(body);
    out
}

fn encode_connect(norm: &NormalizedMqttConfig) -> Vec<u8> {
    let mut body = Vec::new();
    push_utf8(&mut body, "MQTT");
    body.push(4);
    let mut flags = 0u8;
    if norm.clean_session {
        flags |= 0x02;
    }
    if let Some(ref wt) = norm.will_topic {
        flags |= 0x04;
        flags |= (norm.will_qos & 0x03) << 3;
        if norm.will_retain {
            flags |= 0x20;
        }
        let _ = wt;
    }
    if !norm.username.is_empty() {
        flags |= 0x80;
    }
    if !norm.password.is_empty() {
        flags |= 0x40;
    }
    body.push(flags);
    body.extend_from_slice(&norm.keep_alive_sec.to_be_bytes());
    push_utf8(&mut body, &norm.client_id);
    if let Some(ref wt) = norm.will_topic {
        push_utf8(&mut body, wt);
        push_utf8(&mut body, norm.will_payload.as_deref().unwrap_or(""));
    }
    if !norm.username.is_empty() {
        push_utf8(&mut body, &norm.username);
    }
    if !norm.password.is_empty() {
        push_utf8(&mut body, &norm.password);
    }
    wrap_packet(0x10, &body)
}

fn encode_subscribe(pid: u16, subs: &[NormalizedSub]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&pid.to_be_bytes());
    for s in subs {
        push_utf8(&mut body, &s.topic);
        body.push(0);
    }
    wrap_packet(0x82, &body)
}

fn encode_publish(topic: &str, payload: &[u8], qos: u8, retain: bool, pid: u16) -> Vec<u8> {
    let mut body = Vec::new();
    push_utf8(&mut body, topic);
    if qos > 0 {
        body.extend_from_slice(&pid.to_be_bytes());
    }
    body.extend_from_slice(payload);
    let mut hdr = 0x30u8 | ((qos & 0x03) << 1);
    if retain {
        hdr |= 0x01;
    }
    wrap_packet(hdr, &body)
}

fn encode_ack(first_byte: u8, pid: u16) -> [u8; 4] {
    let bytes = pid.to_be_bytes();
    [first_byte, 0x02, bytes[0], bytes[1]]
}

fn decode_publish(pkt: &RawPacket) -> Option<(String, Vec<u8>, Option<u16>)> {
    if pkt.body.len() < 2 {
        return None;
    }
    let tlen = u16::from_be_bytes([pkt.body[0], pkt.body[1]]) as usize;
    let mut idx = 2;
    if idx + tlen > pkt.body.len() {
        return None;
    }
    let topic = std::str::from_utf8(&pkt.body[idx..idx + tlen])
        .ok()?
        .to_string();
    idx += tlen;
    let qos = (pkt.flags >> 1) & 0x03;
    let pid = if qos > 0 {
        if idx + 2 > pkt.body.len() {
            return None;
        }
        let p = u16::from_be_bytes([pkt.body[idx], pkt.body[idx + 1]]);
        idx += 2;
        Some(p)
    } else {
        None
    };
    let payload = pkt.body[idx..].to_vec();
    Some((topic, payload, pid))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mqtt_topic_matching_and_json_dot_path_extract() {
        assert!(topic_matches("home/+/temp", "home/living/temp"));
        assert!(!topic_matches("home/+/temp", "home/living/room/temp"));
        assert!(topic_matches("home/#", "home/living/temp"));
        assert!(!topic_matches("#", "$SYS/broker/uptime"));

        let tmp = std::env::temp_dir().join("pb_mqtt_feed_test2.json");
        let _ = std::fs::remove_file(&tmp);
        let push = PushStore::new(tmp.clone());
        let feed = MqttFeed::new(push.clone());
        feed.set_subscriptions(vec![NormalizedSub {
            topic: "sensors/+/env".to_string(),
            key: "desk_temp".to_string(),
            field: Some("readings.0.c".to_string()),
            unit: Some("°C".to_string()),
        }]);
        feed.on_message("sensors/desk/env", br#"{"readings":[{"c":23.5}]}"#);
        let stored = push.get("desk_temp").unwrap();
        assert_eq!(stored.data, json!({ "value": 23.5, "unit": "°C" }));
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn mqtt_packet_encode_decode_roundtrip() {
        let raw = encode_publish("home/lamp/set", b"ON", 1, true, 42);
        assert_eq!(raw[0] >> 4, 3);
        let body = raw[2..].to_vec();
        let pkt = RawPacket {
            pkt_type: 3,
            flags: raw[0] & 0x0f,
            body,
        };
        let (t, p, pid) = decode_publish(&pkt).unwrap();
        assert_eq!(t, "home/lamp/set");
        assert_eq!(p, b"ON");
        assert_eq!(pid, Some(42));
    }
}

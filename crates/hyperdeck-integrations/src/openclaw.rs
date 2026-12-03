use base64::engine::general_purpose::{STANDARD as B64, URL_SAFE_NO_PAD as B64URL};
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use hyperdeck_core::config::{ConfigStore, OpenClawConfig};
use hyperdeck_core::paths::{now_unix_ms, write_private_atomic, AppPaths, VERSION};
use hyperdeck_core::push::PushStore;
use hyperdeck_core::traits::IdleSecondsProvider;
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc, oneshot, Notify};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use url::Url;

use crate::approvals::{Approval, ApprovalStore, CancelToken};
use crate::sessions::AgentSession;
use crate::tool_process::{find_tool, home_dir, run_tool};

const PROTOCOL_VERSION: u32 = 4;
const OPENCLAW_SCOPES: [&str; 6] = [
    "operator.read",
    "operator.write",
    "operator.approvals",
    "operator.talk",
    "operator.talk.secrets",
    "operator.admin",
];
const OPENCLAW_CAPS: [&str; 4] = [
    "approvals",
    "exec-approvals",
    "tool-events",
    "chat-only-assistant-text",
];
const MAX_WS_FRAME_BYTES: usize = 16 * 1024 * 1024;
const MAX_TRANSCRIPT_MESSAGES: usize = 150;
const TALK_CATALOG_TTL_SECS: u64 = 120;

trait AsyncRwStream: tokio::io::AsyncRead + tokio::io::AsyncWrite {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + ?Sized> AsyncRwStream for T {}

type GatewayWsStream = tokio_tungstenite::WebSocketStream<Pin<Box<dyn AsyncRwStream + Send>>>;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OpenClawTranscriptItem {
    pub id: String,
    pub role: String,
    pub text: String,
    pub timestamp: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default)]
    pub streaming: bool,
}

#[derive(Debug, Clone)]
pub struct ResolvedGatewayConfig {
    pub url: String,
    pub token: Option<String>,
    pub password: Option<String>,
    pub source: String,
    pub mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredDeviceToken {
    token: String,
    scopes: Vec<String>,
    updated_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedIdentityFile {
    pkcs8_b64: String,
    #[serde(default)]
    device_tokens: HashMap<String, StoredDeviceToken>,
}

struct DeviceIdentity {
    path: PathBuf,
    pkcs8_bytes: Vec<u8>,
    keypair: Ed25519KeyPair,
    device_id: String,
    public_key_b64url: String,
    device_tokens: Mutex<HashMap<String, StoredDeviceToken>>,
}

impl DeviceIdentity {
    fn load_or_create(path: PathBuf) -> Arc<Self> {
        if let Ok(raw) = std::fs::read_to_string(&path) {
            if let Ok(parsed) = serde_json::from_str::<PersistedIdentityFile>(&raw) {
                if let Ok(pkcs8) = B64.decode(parsed.pkcs8_b64.trim()) {
                    if let Ok(kp) = Ed25519KeyPair::from_pkcs8(&pkcs8) {
                        let raw_pub = kp.public_key().as_ref();
                        let device_id = hex_sha256(raw_pub);
                        let public_key_b64url = B64URL.encode(raw_pub);
                        return Arc::new(Self {
                            path,
                            pkcs8_bytes: pkcs8,
                            keypair: kp,
                            device_id,
                            public_key_b64url,
                            device_tokens: Mutex::new(parsed.device_tokens),
                        });
                    }
                }
            }
        }
        let rng = SystemRandom::new();
        let doc = Ed25519KeyPair::generate_pkcs8(&rng).expect("generate ed25519 keypair");
        let pkcs8_bytes = doc.as_ref().to_vec();
        let kp = Ed25519KeyPair::from_pkcs8(&pkcs8_bytes).expect("parse generated ed25519 keypair");
        let raw_pub = kp.public_key().as_ref();
        let device_id = hex_sha256(raw_pub);
        let public_key_b64url = B64URL.encode(raw_pub);
        let id = Arc::new(Self {
            path,
            pkcs8_bytes,
            keypair: kp,
            device_id,
            public_key_b64url,
            device_tokens: Mutex::new(HashMap::new()),
        });
        id.persist();
        id
    }

    fn persist(&self) {
        let file = PersistedIdentityFile {
            pkcs8_b64: B64.encode(&self.pkcs8_bytes),
            device_tokens: self.device_tokens.lock().unwrap().clone(),
        };
        if let Ok(json_bytes) = serde_json::to_vec_pretty(&file) {
            let _ = write_private_atomic(&self.path, &json_bytes);
        }
    }

    fn device_token_for(&self, gateway_url: &str) -> Option<String> {
        let key = normalize_gateway_key(gateway_url);
        self.device_tokens
            .lock()
            .unwrap()
            .get(&key)
            .map(|d| d.token.clone())
    }

    fn save_device_token(&self, gateway_url: &str, token: String, scopes: Vec<String>) {
        if token.trim().is_empty() {
            return;
        }
        let key = normalize_gateway_key(gateway_url);
        {
            let mut g = self.device_tokens.lock().unwrap();
            g.insert(
                key,
                StoredDeviceToken {
                    token,
                    scopes,
                    updated_at_ms: now_unix_ms(),
                },
            );
        }
        self.persist();
    }

    fn sign_v3(
        &self,
        client_id: &str,
        client_mode: &str,
        role: &str,
        scopes: &[&str],
        signed_at_ms: i64,
        auth_token_for_sig: &str,
        nonce: &str,
        platform: &str,
        device_family: &str,
    ) -> String {
        let payload = build_v3_signature_payload(
            &self.device_id,
            client_id,
            client_mode,
            role,
            scopes,
            signed_at_ms,
            auth_token_for_sig,
            nonce,
            platform,
            device_family,
        );
        let sig = self.keypair.sign(payload.as_bytes());
        B64URL.encode(sig.as_ref())
    }
}

pub fn build_v3_signature_payload(
    device_id: &str,
    client_id: &str,
    client_mode: &str,
    role: &str,
    scopes: &[&str],
    signed_at_ms: i64,
    token_or_empty: &str,
    nonce: &str,
    platform: &str,
    device_family: &str,
) -> String {
    let scopes_csv = scopes.join(",");
    let plat = platform.trim().to_ascii_lowercase();
    let fam = device_family.trim().to_ascii_lowercase();
    format!(
        "v3|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
        device_id, client_id, client_mode, role, scopes_csv, signed_at_ms, token_or_empty, nonce, plat, fam
    )
}

fn hex_sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{:02x}", b));
    }
    out
}

fn normalize_gateway_key(url: &str) -> String {
    url.trim().trim_end_matches('/').to_ascii_lowercase()
}

pub fn openclaw_state_dir(home_override: Option<&Path>) -> PathBuf {
    if let Ok(env_dir) = std::env::var("OPENCLAW_STATE_DIR") {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    home_override
        .map(Path::to_path_buf)
        .unwrap_or_else(home_dir)
        .join(".openclaw")
}

pub fn discover_gateway_config(
    cfg: &OpenClawConfig,
    home_override: Option<&Path>,
) -> Option<ResolvedGatewayConfig> {
    let cfg_url = cfg.gateway_url.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let cfg_token = cfg.token.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let cfg_password = cfg
        .password
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let env_url = std::env::var("OPENCLAW_GATEWAY_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let env_token = std::env::var("OPENCLAW_GATEWAY_TOKEN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let env_password = std::env::var("OPENCLAW_GATEWAY_PASSWORD")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let state_dir = openclaw_state_dir(home_override);
    let config_path = std::env::var("OPENCLAW_CONFIG_PATH")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| state_dir.join("openclaw.json"));

    let mut file_url: Option<String> = None;
    let mut file_token: Option<String> = None;
    let mut file_password: Option<String> = None;
    let mut mode = "local".to_string();

    if let Ok(raw) = std::fs::read_to_string(&config_path) {
        if let Ok(doc) = hyperdeck_core::jsonc::parse_jsonc_value(&raw) {
            if let Some(gw) = doc.get("gateway").and_then(|v| v.as_object()) {
                mode = gw
                    .get("mode")
                    .and_then(|v| v.as_str())
                    .unwrap_or("local")
                    .trim()
                    .to_string();
                if mode == "remote" {
                    if let Some(rem) = gw.get("remote").and_then(|v| v.as_object()) {
                        file_url = rem
                            .get("url")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        file_token = rem
                            .get("token")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        file_password = rem
                            .get("password")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                    }
                }
                if file_url.is_none() {
                    let port = gw.get("port").and_then(|v| v.as_u64()).unwrap_or(18789);
                    let host = gw
                        .get("bind")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && *s != "loopback" && *s != "0.0.0.0" && *s != "::")
                        .unwrap_or("127.0.0.1");
                    let tls_on = gw
                        .get("tls")
                        .and_then(|v| v.get("enabled"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let scheme = if tls_on { "wss" } else { "ws" };
                    file_url = Some(format!("{}://{}:{}", scheme, host, port));
                }
                if let Some(auth) = gw.get("auth").and_then(|v| v.as_object()) {
                    if file_token.is_none() {
                        file_token = auth
                            .get("token")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                    }
                    if file_password.is_none() {
                        file_password = auth
                            .get("password")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                    }
                }
            }
        }
    }

    let (url, source) = if let Some(u) = cfg_url {
        (u.to_string(), "settings".to_string())
    } else if let Some(u) = env_url {
        (u, "env (OPENCLAW_GATEWAY_URL)".to_string())
    } else if let Some(u) = file_url {
        (u, format!("auto ({})", config_path.display()))
    } else {
        ("ws://127.0.0.1:18789".to_string(), "default".to_string())
    };

    let token = cfg_token.map(str::to_string).or(env_token).or(file_token);
    let password = cfg_password
        .map(str::to_string)
        .or(env_password)
        .or(file_password);

    Some(ResolvedGatewayConfig {
        url,
        token,
        password,
        source,
        mode,
    })
}

struct PendingApprovalMeta {
    kind: String, // "exec" | "plugin" | "system-agent"
    session_key: String,
    cancel: CancelToken,
}

#[derive(Default)]
struct OpenClawInner {
    connected: bool,
    connecting: bool,
    gateway_url: Option<String>,
    source: Option<String>,
    mode: Option<String>,
    last_error: Option<String>,
    connected_at_ms: Option<i64>,
    capabilities: Vec<String>,
    outbound_tx: Option<mpsc::UnboundedSender<String>>,
    pending_rpc: HashMap<String, oneshot::Sender<Result<Value, String>>>,
    sessions: HashMap<String, AgentSession>,
    session_rows: HashMap<String, Value>,
    transcripts: HashMap<String, Vec<OpenClawTranscriptItem>>,
    approvals_meta: HashMap<String, PendingApprovalMeta>,
    cron_jobs: Vec<Value>,
    talk_catalog: Option<Value>,
    talk_catalog_at: Option<Instant>,
    offline_sessions: Vec<AgentSession>,
    offline_cron_jobs: Vec<Value>,
    offline_loaded_at: Option<Instant>,
}

pub struct OpenClawClient {
    config: ConfigStore,
    approvals: Arc<ApprovalStore>,
    push: PushStore,
    idle: Arc<dyn IdleSecondsProvider>,
    identity: Arc<DeviceIdentity>,
    inner: Arc<Mutex<OpenClawInner>>,
    talk_tx: broadcast::Sender<Value>,
    chat_tx: broadcast::Sender<Value>,
    wake_tx: Arc<Notify>,
    shutdown: Arc<Notify>,
    stopped: AtomicBool,
    next_req_id: AtomicU64,
    connected_flag: AtomicBool,
    last_event_ms: AtomicI64,
}

impl OpenClawClient {
    pub fn new(
        paths: &AppPaths,
        config: ConfigStore,
        approvals: Arc<ApprovalStore>,
        push: PushStore,
        idle: Arc<dyn IdleSecondsProvider>,
    ) -> Arc<Self> {
        let id_path = paths.local_dir.join("openclaw_device_identity.json");
        let identity = DeviceIdentity::load_or_create(id_path);
        let (talk_tx, _) = broadcast::channel(256);
        let (chat_tx, _) = broadcast::channel(256);
        Arc::new(Self {
            config,
            approvals,
            push,
            idle,
            identity,
            inner: Arc::new(Mutex::new(OpenClawInner::default())),
            talk_tx,
            chat_tx,
            wake_tx: Arc::new(Notify::new()),
            shutdown: Arc::new(Notify::new()),
            stopped: AtomicBool::new(false),
            next_req_id: AtomicU64::new(1),
            connected_flag: AtomicBool::new(false),
            last_event_ms: AtomicI64::new(0),
        })
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        self.shutdown.notify_waiters();
    }

    pub fn reconnect(&self) {
        {
            let mut g = self.inner.lock().unwrap();
            g.outbound_tx = None;
            g.connected = false;
            g.talk_catalog = None;
            g.talk_catalog_at = None;
        }
        self.connected_flag.store(false, Ordering::Release);
        self.wake_tx.notify_one();
    }

    pub fn is_connected(&self) -> bool {
        self.connected_flag.load(Ordering::Acquire)
    }

    pub fn supports_capability(&self, cap: &str) -> bool {
        self.inner
            .lock()
            .unwrap()
            .capabilities
            .iter()
            .any(|c| c == cap)
    }

    pub fn subscribe_talk_events(&self) -> broadcast::Receiver<Value> {
        self.talk_tx.subscribe()
    }

    pub fn subscribe_chat_events(&self) -> broadcast::Receiver<Value> {
        self.chat_tx.subscribe()
    }

    pub fn extract_chat_message_text(msg: &Value) -> String {
        let Some(obj) = msg.as_object() else {
            return String::new();
        };
        if let Some(t) = obj.get("text").and_then(|v| v.as_str()) {
            return t.trim().to_string();
        }
        if let Some(c) = obj.get("content") {
            if let Some(s) = c.as_str() {
                return s.trim().to_string();
            }
            if let Some(arr) = c.as_array() {
                let mut parts = Vec::new();
                for block in arr {
                    if let Some(s) = block.as_str() {
                        if !s.trim().is_empty() {
                            parts.push(s.trim().to_string());
                        }
                    } else if let Some(bobj) = block.as_object() {
                        let btype = bobj.get("type").and_then(|v| v.as_str()).unwrap_or("text");
                        if btype == "text" || btype == "output_text" || btype == "input_text" {
                            if let Some(txt) = bobj.get("text").and_then(|v| v.as_str()) {
                                if !txt.trim().is_empty() {
                                    parts.push(txt.trim().to_string());
                                }
                            }
                        }
                    }
                }
                return parts.join("\n\n").trim().to_string();
            }
        }
        String::new()
    }

    pub fn spawn(self: Arc<Self>) -> JoinHandle<()> {
        tokio::spawn(async move {
            let mut backoff_secs = 1u64;
            loop {
                if self.stopped.load(Ordering::Acquire) {
                    break;
                }
                let cfg = self.config.get().open_claw;
                if !cfg.enabled {
                    {
                        let mut g = self.inner.lock().unwrap();
                        g.connected = false;
                        g.connecting = false;
                        g.outbound_tx = None;
                        g.last_error = None;
                        g.sessions.clear();
                        g.session_rows.clear();
                        g.cron_jobs.clear();
                        g.talk_catalog = None;
                    }
                    self.connected_flag.store(false, Ordering::Release);
                    self.withdraw_all_approvals();
                    if self.stopped.load(Ordering::Acquire) {
                        break;
                    }
                    tokio::select! {
                        _ = self.shutdown.notified() => break,
                        _ = self.wake_tx.notified() => {},
                        _ = tokio::time::sleep(Duration::from_secs(3)) => {},
                    }
                    backoff_secs = 1;
                    continue;
                }

                let resolved = discover_gateway_config(&cfg, None);
                let Some(gw) = resolved else {
                    if self.stopped.load(Ordering::Acquire) {
                        break;
                    }
                    tokio::select! {
                        _ = self.shutdown.notified() => break,
                        _ = tokio::time::sleep(Duration::from_secs(5)) => {},
                    }
                    continue;
                };

                {
                    let mut g = self.inner.lock().unwrap();
                    g.connecting = true;
                    g.gateway_url = Some(gw.url.clone());
                    g.source = Some(gw.source.clone());
                    g.mode = Some(gw.mode.clone());
                }

                match self.run_connection(&gw).await {
                    Ok(()) => {
                        backoff_secs = 1;
                    }
                    Err(err) => {
                        tracing::debug!("openclaw gateway disconnected: {}", err);
                        let mut g = self.inner.lock().unwrap();
                        g.last_error = Some(err);
                    }
                }
                {
                    let mut g = self.inner.lock().unwrap();
                    g.connected = false;
                    g.connecting = false;
                    g.outbound_tx = None;
                    for (_, tx) in g.pending_rpc.drain() {
                        let _ = tx.send(Err("OpenClaw Gateway disconnected".to_string()));
                    }
                }
                self.connected_flag.store(false, Ordering::Release);
                self.withdraw_all_approvals();
                self.push.emit("openclaw-status", None);

                if self.stopped.load(Ordering::Acquire) {
                    break;
                }
                tokio::select! {
                    _ = self.shutdown.notified() => break,
                    _ = self.wake_tx.notified() => {
                        backoff_secs = 1;
                    }
                    _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {
                        backoff_secs = (backoff_secs * 2).min(20);
                    }
                }
            }
            self.withdraw_all_approvals();
        })
    }

    async fn connect_and_handshake(
        &self,
        gw: &ResolvedGatewayConfig,
    ) -> Result<(GatewayWsStream, Value), String> {
        let ws = ws_connect(&gw.url).await?;
        let (mut sink, mut stream) = ws.split();

        // Wait up to 4s for connect.challenge event
        let mut nonce = String::new();
        let mut signed_at_ms = now_unix_ms();
        let challenge_res = tokio::time::timeout(Duration::from_secs(4), async {
            while let Some(msg) = stream.next().await {
                let m = msg.map_err(|e| e.to_string())?;
                if let Some(txt) = ws_msg_to_text(m) {
                    if let Ok(doc) = serde_json::from_str::<Value>(&txt) {
                        if doc.get("type").and_then(|v| v.as_str()) == Some("event")
                            && doc.get("event").and_then(|v| v.as_str()) == Some("connect.challenge")
                        {
                            let p = doc.get("payload").unwrap_or(&Value::Null);
                            nonce = p
                                .get("nonce")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            if let Some(ts) = p.get("ts").and_then(|v| v.as_i64()) {
                                signed_at_ms = ts;
                            }
                            return Ok(());
                        }
                    }
                }
            }
            Err("gateway closed before connect.challenge".to_string())
        })
        .await
        .map_err(|_| "timed out waiting for connect.challenge".to_string())?;
        challenge_res?;

        if nonce.is_empty() {
            return Err("connect.challenge missing nonce".to_string());
        }

        let stored_dev_token = self.identity.device_token_for(&gw.url);
        let auth_token = gw
            .token
            .as_deref()
            .or(stored_dev_token.as_deref())
            .unwrap_or("");
        let mut auth_obj = Map::new();
        if let Some(t) = gw.token.as_deref().filter(|s| !s.is_empty()) {
            auth_obj.insert("token".to_string(), Value::String(t.to_string()));
        } else if let Some(dt) = stored_dev_token.as_deref().filter(|s| !s.is_empty()) {
            auth_obj.insert("deviceToken".to_string(), Value::String(dt.to_string()));
        }
        if let Some(pw) = gw.password.as_deref().filter(|s| !s.is_empty()) {
            auth_obj.insert("password".to_string(), Value::String(pw.to_string()));
        }

        let platform = if cfg!(target_os = "macos") {
            "macos"
        } else if cfg!(target_os = "windows") {
            "windows"
        } else {
            "linux"
        };
        let device_family = "desktop";
        let client_id = "gateway-client";
        let client_mode = "backend";
        let role = "operator";
        let signature = self.identity.sign_v3(
            client_id,
            client_mode,
            role,
            &OPENCLAW_SCOPES,
            signed_at_ms,
            auth_token,
            &nonce,
            platform,
            device_family,
        );

        let req_id = format!("conn-{}", self.next_req_id.fetch_add(1, Ordering::Relaxed));
        let mut params = Map::new();
        params.insert("minProtocol".to_string(), json!(PROTOCOL_VERSION));
        params.insert("maxProtocol".to_string(), json!(PROTOCOL_VERSION));
        params.insert(
            "client".to_string(),
            json!({
                "id": client_id,
                "displayName": "HyperDeck",
                "version": VERSION,
                "platform": platform,
                "deviceFamily": device_family,
                "mode": client_mode,
                "instanceId": self.identity.device_id,
            }),
        );
        params.insert("caps".to_string(), json!(OPENCLAW_CAPS));
        params.insert("includeSessionMessageBodies".to_string(), json!(true));
        params.insert("role".to_string(), json!(role));
        params.insert("scopes".to_string(), json!(OPENCLAW_SCOPES));
        params.insert(
            "device".to_string(),
            json!({
                "id": self.identity.device_id,
                "publicKey": self.identity.public_key_b64url,
                "signature": signature,
                "signedAt": signed_at_ms,
                "nonce": nonce,
            }),
        );
        if !auth_obj.is_empty() {
            params.insert("auth".to_string(), Value::Object(auth_obj));
        }

        let connect_frame = json!({
            "type": "req",
            "id": req_id,
            "method": "connect",
            "params": Value::Object(params),
        });
        sink.send(WsMessage::Text(connect_frame.to_string().into()))
            .await
            .map_err(|e| format!("send connect failed: {}", e))?;

        let hello_res = tokio::time::timeout(Duration::from_secs(6), async {
            while let Some(msg) = stream.next().await {
                let m = msg.map_err(|e| e.to_string())?;
                if let Some(txt) = ws_msg_to_text(m) {
                    if let Ok(doc) = serde_json::from_str::<Value>(&txt) {
                        if doc.get("type").and_then(|v| v.as_str()) == Some("res")
                            && doc.get("id").and_then(|v| v.as_str()) == Some(req_id.as_str())
                        {
                            let ok = doc.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
                            if ok {
                                return Ok(doc.get("payload").cloned().unwrap_or(Value::Null));
                            }
                            let msg = doc
                                .get("error")
                                .and_then(|e| e.get("message"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("connect rejected")
                                .to_string();
                            return Err(msg);
                        }
                    }
                }
            }
            Err("gateway closed during connect".to_string())
        })
        .await
        .map_err(|_| "connect handshake timed out".to_string())??;

        let ws_reunited = sink
            .reunite(stream)
            .map_err(|_| "failed to reunite ws stream".to_string())?;
        Ok((ws_reunited, hello_res))
    }

    async fn run_connection(self: &Arc<Self>, gw: &ResolvedGatewayConfig) -> Result<(), String> {
        let (ws, hello_ok) = self.connect_and_handshake(gw).await?;

        if let Some(dev_auth) = hello_ok.get("auth").and_then(|v| v.as_object()) {
            if let Some(tok) = dev_auth.get("deviceToken").and_then(|v| v.as_str()) {
                let scopes = dev_auth
                    .get("scopes")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                self.identity.save_device_token(&gw.url, tok.to_string(), scopes);
            }
        }

        let caps = hello_ok
            .get("features")
            .and_then(|f| f.get("capabilities"))
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        let (write_tx, mut write_rx) = mpsc::unbounded_channel::<String>();
        {
            let mut g = self.inner.lock().unwrap();
            g.connected = true;
            g.connecting = false;
            g.last_error = None;
            g.connected_at_ms = Some(now_unix_ms());
            g.capabilities = caps;
            g.outbound_tx = Some(write_tx);
        }
        self.connected_flag.store(true, Ordering::Release);
        self.push.emit("openclaw-status", None);

        // Spawn initial sync bootstrap (sessions.subscribe, approvals, cron, talk catalog)
        let init_client = Arc::clone(self);
        tokio::spawn(async move {
            init_client.bootstrap_after_connect().await;
        });

        let (mut sink, mut stream) = ws.split();
        let writer = async {
            while let Some(msg) = write_rx.recv().await {
                if sink.send(WsMessage::Text(msg.into())).await.is_err() {
                    break;
                }
            }
        };

        let me = Arc::clone(self);
        let reader = async move {
            while let Some(msg) = stream.next().await {
                let Ok(m) = msg else { break };
                match m {
                    WsMessage::Close(_) => break,
                    WsMessage::Ping(_) | WsMessage::Pong(_) => continue,
                    other => {
                        if let Some(txt) = ws_msg_to_text(other) {
                            if let Ok(doc) = serde_json::from_str::<Value>(&txt) {
                                me.handle_gateway_frame(doc);
                            }
                        }
                    }
                }
            }
        };

        if !self.stopped.load(Ordering::Acquire) {
            tokio::select! {
                _ = self.shutdown.notified() => {},
                _ = self.wake_tx.notified() => {},
                _ = writer => {},
                _ = reader => {},
            }
        }
        Ok(())
    }

    async fn bootstrap_after_connect(self: &Arc<Self>) {
        let cfg = self.config.get().open_claw;
        if cfg.sessions {
            let sub_res = self
                .rpc(
                    "sessions.subscribe",
                    json!({
                        "limit": 50,
                        "includeMessageBodies": true
                    }),
                    Duration::from_secs(8),
                )
                .await;
            match sub_res {
                Ok(val) => {
                    self.ingest_sessions_payload(&val);
                }
                Err(_) => {
                    if let Ok(val) = self
                        .rpc(
                            "sessions.list",
                            json!({ "limit": 50 }),
                            Duration::from_secs(8),
                        )
                        .await
                    {
                        self.ingest_sessions_payload(&val);
                    }
                }
            }
        }

        if cfg.phone_approvals {
            for (method, kind) in [
                ("exec.approval.list", "exec"),
                ("plugin.approval.list", "plugin"),
                ("openclaw.approval.list", "system-agent"),
            ] {
                if let Ok(list) = self.rpc(method, json!({}), Duration::from_secs(5)).await {
                    if let Some(arr) = list.as_array() {
                        for item in arr {
                            self.spawn_approval_card(kind, item);
                        }
                    }
                }
            }
        }

        if let Ok(crons) = self.rpc("cron.list", json!({}), Duration::from_secs(6)).await {
            self.ingest_cron_list(&crons);
        }

        if cfg.voice.enabled {
            let _ = self.talk_catalog(true).await;
        }
    }

    fn handle_gateway_frame(self: &Arc<Self>, doc: Value) {
        self.last_event_ms.store(now_unix_ms(), Ordering::Release);
        match doc.get("type").and_then(|v| v.as_str()) {
            Some("res") => {
                let Some(id) = doc.get("id").and_then(|v| v.as_str()) else {
                    return;
                };
                let tx = self.inner.lock().unwrap().pending_rpc.remove(id);
                if let Some(tx) = tx {
                    let ok = doc.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
                    if ok {
                        let _ = tx.send(Ok(doc.get("payload").cloned().unwrap_or(Value::Null)));
                    } else {
                        let err = doc
                            .get("error")
                            .map(|e| {
                                let msg = e
                                    .get("message")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("gateway error");
                                let reason = e
                                    .get("details")
                                    .and_then(|d| d.get("reason"))
                                    .and_then(|v| v.as_str());
                                if let Some(r) = reason {
                                    format!("{} ({})", msg, r)
                                } else {
                                    msg.to_string()
                                }
                            })
                            .unwrap_or_else(|| "gateway error".to_string());
                        let _ = tx.send(Err(err));
                    }
                }
            }
            Some("event") => {
                let ev = doc.get("event").and_then(|v| v.as_str()).unwrap_or("");
                let payload = doc.get("payload").cloned().unwrap_or(Value::Null);
                match ev {
                    "talk.event" => {
                        let _ = self.talk_tx.send(payload);
                    }
                    "sessions.changed" => {
                        self.handle_sessions_changed(&payload);
                    }
                    "session.message" => {
                        self.handle_session_message(&payload);
                    }
                    "chat" => {
                        let st = payload.get("state").and_then(|v| v.as_str()).unwrap_or("");
                        if st != "delta" {
                            tracing::info!(
                                "openclaw chat event: state={} runId={:?} sessionKey={:?} hasMsg={} err={:?}",
                                st,
                                payload.get("runId").and_then(|v| v.as_str()),
                                payload.get("sessionKey").and_then(|v| v.as_str()),
                                payload.get("message").is_some(),
                                payload.get("errorMessage").and_then(|v| v.as_str()),
                            );
                        }
                        let _ = self.chat_tx.send(payload.clone());
                        self.handle_chat_event(&payload);
                    }
                    "exec.approval.requested" => {
                        self.spawn_approval_card("exec", &payload);
                    }
                    "plugin.approval.requested" => {
                        self.spawn_approval_card("plugin", &payload);
                    }
                    "openclaw.approval.requested" => {
                        self.spawn_approval_card("system-agent", &payload);
                    }
                    "exec.approval.resolved"
                    | "plugin.approval.resolved"
                    | "openclaw.approval.resolved" => {
                        if let Some(id) = payload.get("id").and_then(|v| v.as_str()) {
                            self.withdraw_approval_id(id);
                        }
                    }
                    "cron" => {
                        let me = Arc::clone(self);
                        tokio::spawn(async move {
                            if let Ok(crons) = me.rpc("cron.list", json!({}), Duration::from_secs(5)).await {
                                me.ingest_cron_list(&crons);
                            }
                        });
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    pub async fn rpc(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        let (tx_rpc, rx_rpc) = oneshot::channel();
        let req_id = format!("oc-{}", self.next_req_id.fetch_add(1, Ordering::Relaxed));
        let frame = json!({
            "type": "req",
            "id": req_id,
            "method": method,
            "params": params,
        })
        .to_string();

        let outbound = {
            let mut g = self.inner.lock().unwrap();
            let Some(tx) = g.outbound_tx.clone() else {
                return Err("OpenClaw Gateway is not connected".to_string());
            };
            g.pending_rpc.insert(req_id.clone(), tx_rpc);
            tx
        };

        if outbound.send(frame).is_err() {
            self.inner.lock().unwrap().pending_rpc.remove(&req_id);
            return Err("OpenClaw Gateway connection closed".to_string());
        }

        match tokio::time::timeout(timeout, rx_rpc).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err("OpenClaw Gateway disconnected during RPC".to_string()),
            Err(_) => {
                self.inner.lock().unwrap().pending_rpc.remove(&req_id);
                Err(format!("OpenClaw RPC '{}' timed out", method))
            }
        }
    }

    pub async fn test_connection(
        &self,
        url_override: Option<&str>,
        token_override: Option<&str>,
        password_override: Option<&str>,
    ) -> Value {
        let mut cfg = self.config.get().open_claw;
        if let Some(u) = url_override.map(str::trim).filter(|s| !s.is_empty()) {
            cfg.gateway_url = Some(u.to_string());
        }
        if let Some(t) = token_override.map(str::trim).filter(|s| !s.is_empty()) {
            cfg.token = Some(t.to_string());
        }
        if let Some(p) = password_override.map(str::trim).filter(|s| !s.is_empty()) {
            cfg.password = Some(p.to_string());
        }
        let Some(gw) = discover_gateway_config(&cfg, None) else {
            return json!({ "ok": false, "error": "No OpenClaw Gateway URL found" });
        };
        match self.connect_and_handshake(&gw).await {
            Ok((mut ws, hello_ok)) => {
                let _ = ws.close(None).await;
                let caps = hello_ok
                    .get("features")
                    .and_then(|f| f.get("capabilities"))
                    .cloned()
                    .unwrap_or_else(|| json!([]));
                json!({
                    "ok": true,
                    "gatewayUrl": gw.url,
                    "source": gw.source,
                    "protocol": PROTOCOL_VERSION,
                    "capabilities": caps,
                })
            }
            Err(err) => json!({
                "ok": false,
                "gatewayUrl": gw.url,
                "source": gw.source,
                "error": err,
            }),
        }
    }

    pub fn status(&self) -> Value {
        let cfg = self.config.get().open_claw;
        let discovered = discover_gateway_config(&cfg, None);
        let g = self.inner.lock().unwrap();
        let active_sessions = if g.connected {
            g.sessions.len()
        } else {
            g.offline_sessions.len()
        };
        let cron_count = if g.connected {
            g.cron_jobs.len()
        } else {
            g.offline_cron_jobs.len()
        };
        json!({
            "enabled": cfg.enabled,
            "connected": g.connected,
            "connecting": g.connecting,
            "gatewayUrl": g.gateway_url.clone().or_else(|| discovered.as_ref().map(|d| d.url.clone())),
            "source": g.source.clone().or_else(|| discovered.as_ref().map(|d| d.source.clone())),
            "mode": g.mode.clone().or_else(|| discovered.as_ref().map(|d| d.mode.clone())),
            "hasToken": discovered.as_ref().is_some_and(|d| d.token.is_some()),
            "hasPassword": discovered.as_ref().is_some_and(|d| d.password.is_some()),
            "lastError": g.last_error,
            "connectedAtMs": g.connected_at_ms,
            "capabilities": g.capabilities,
            "deviceId": self.identity.device_id,
            "sessionCount": active_sessions,
            "cronCount": cron_count,
            "pendingApprovals": g.approvals_meta.len(),
            "voice": {
                "enabled": cfg.voice.enabled,
                "mode": cfg.voice.mode,
                "playbackTarget": cfg.voice.playback_target,
            }
        })
    }

    pub async fn talk_catalog(&self, force_refresh: bool) -> Result<Value, String> {
        if !force_refresh {
            let g = self.inner.lock().unwrap();
            if let (Some(cat), Some(at)) = (&g.talk_catalog, g.talk_catalog_at) {
                if at.elapsed() < Duration::from_secs(TALK_CATALOG_TTL_SECS) {
                    return Ok(cat.clone());
                }
            }
        }
        let mut last_err = None;
        for attempt in 0..4 {
            match self.rpc("talk.catalog", json!({}), Duration::from_secs(8)).await {
                Ok(val) => {
                    let mut g = self.inner.lock().unwrap();
                    g.talk_catalog = Some(val.clone());
                    g.talk_catalog_at = Some(Instant::now());
                    return Ok(val);
                }
                Err(e) if e.contains("talk-catalog-warming") && attempt < 3 => {
                    last_err = Some(e);
                    tokio::time::sleep(Duration::from_millis(600)).await;
                }
                Err(e) => return Err(e),
            }
        }
        Err(last_err.unwrap_or_else(|| "talk.catalog unavailable".to_string()))
    }

    pub fn sessions_snapshot(&self) -> Vec<AgentSession> {
        let cfg = self.config.get().open_claw;
        if !cfg.enabled || !cfg.sessions {
            return Vec::new();
        }
        let g = self.inner.lock().unwrap();
        let mut list: Vec<AgentSession> = if g.connected && !g.sessions.is_empty() {
            g.sessions.values().cloned().collect()
        } else {
            g.offline_sessions.clone()
        };
        let waiting_keys: HashSet<&str> = g
            .approvals_meta
            .values()
            .map(|m| m.session_key.as_str())
            .collect();
        for s in &mut list {
            if let Some(raw_key) = s.id.strip_prefix("openclaw:") {
                if waiting_keys.contains(raw_key) {
                    s.status = "waiting".to_string();
                    s.waiting_for = Some("approval".to_string());
                }
            }
            if !cfg.share_session_titles {
                s.title = None;
            }
        }
        list.sort_by(|a, b| b.since.cmp(&a.since));
        list
    }

    pub async fn refresh_offline_fallback(&self) {
        let cfg = self.config.get().open_claw;
        if !cfg.enabled {
            return;
        }
        let need_refresh = {
            let g = self.inner.lock().unwrap();
            !g.connected
                && g.offline_loaded_at
                    .is_none_or(|at| at.elapsed() >= Duration::from_secs(10))
        };
        if !need_refresh {
            return;
        }
        let (sessions, crons) = read_openclaw_sqlite_fallback(None, cfg.share_session_titles).await;
        let mut g = self.inner.lock().unwrap();
        g.offline_sessions = sessions;
        g.offline_cron_jobs = crons;
        g.offline_loaded_at = Some(Instant::now());
    }

    pub fn list_sessions_json(&self) -> Value {
        let sessions = self.sessions_snapshot();
        let g = self.inner.lock().unwrap();
        let rows: Vec<Value> = sessions
            .into_iter()
            .map(|s| {
                let raw_key = s.id.strip_prefix("openclaw:").unwrap_or(&s.id).to_string();
                let meta = g.session_rows.get(&raw_key).cloned().unwrap_or(Value::Null);
                json!({
                    "sessionKey": raw_key,
                    "session": s,
                    "meta": meta,
                })
            })
            .collect();
        json!({ "sessions": rows, "connected": g.connected })
    }

    pub async fn session_transcript(&self, session_key: &str, limit: usize) -> Result<Value, String> {
        let cfg = self.config.get().open_claw;
        if !cfg.enabled {
            return Err("OpenClaw is turned off".to_string());
        }
        if !cfg.share_conversation {
            return Ok(json!({
                "sessionKey": session_key,
                "allowed": false,
                "messages": [],
                "reason": "Turn on \"Share OpenClaw transcripts with phone\" in Settings > OpenClaw"
            }));
        }

        if self.is_connected() {
            if let Ok(res) = self
                .rpc(
                    "chat.history",
                    json!({
                        "sessionKey": session_key,
                        "limit": limit.clamp(1, 200),
                    }),
                    Duration::from_secs(6),
                )
                .await
            {
                let items = parse_chat_history_messages(&res);
                if !items.is_empty() {
                    let mut g = self.inner.lock().unwrap();
                    g.transcripts.insert(session_key.to_string(), items.clone());
                    return Ok(json!({
                        "sessionKey": session_key,
                        "allowed": true,
                        "messages": items,
                    }));
                }
            }
        }

        let cached = self
            .inner
            .lock()
            .unwrap()
            .transcripts
            .get(session_key)
            .cloned()
            .unwrap_or_default();
        Ok(json!({
            "sessionKey": session_key,
            "allowed": true,
            "messages": cached,
        }))
    }

    pub async fn chat_send(
        &self,
        session_key: &str,
        message: &str,
        thinking: Option<&str>,
    ) -> Result<Value, String> {
        let key = session_key.trim();
        let text = message.trim();
        if key.is_empty() || text.is_empty() {
            return Err("sessionKey and message are required".to_string());
        }
        let mut params = Map::new();
        params.insert("sessionKey".to_string(), Value::String(key.to_string()));
        params.insert("message".to_string(), Value::String(text.to_string()));
        params.insert(
            "idempotencyKey".to_string(),
            Value::String(uuid::Uuid::new_v4().to_string()),
        );
        if let Some(th) = thinking.map(str::trim).filter(|s| !s.is_empty()) {
            params.insert("thinking".to_string(), Value::String(th.to_string()));
        }
        let res = self
            .rpc("chat.send", Value::Object(params), Duration::from_secs(15))
            .await?;

        self.append_transcript_item(
            key,
            OpenClawTranscriptItem {
                id: format!("u-{}", uuid::Uuid::new_v4()),
                role: "user".to_string(),
                text: text.to_string(),
                timestamp: now_unix_ms(),
                run_id: res.get("runId").and_then(|v| v.as_str()).map(str::to_string),
                streaming: false,
            },
        );
        Ok(res)
    }

    pub async fn chat_abort(&self, session_key: &str, run_id: Option<&str>) -> Result<Value, String> {
        let key = session_key.trim();
        if key.is_empty() {
            return Err("sessionKey is required".to_string());
        }
        let mut params = Map::new();
        params.insert("sessionKey".to_string(), Value::String(key.to_string()));
        if let Some(rid) = run_id.map(str::trim).filter(|s| !s.is_empty()) {
            params.insert("runId".to_string(), Value::String(rid.to_string()));
        }
        self.rpc("chat.abort", Value::Object(params), Duration::from_secs(6))
            .await
    }

    pub async fn cron_list(&self) -> Result<Value, String> {
        if self.is_connected() {
            let res = self.rpc("cron.list", json!({}), Duration::from_secs(6)).await?;
            self.ingest_cron_list(&res);
            return Ok(res);
        }
        self.refresh_offline_fallback().await;
        let jobs = self.inner.lock().unwrap().offline_cron_jobs.clone();
        Ok(json!({ "jobs": jobs, "offline": true }))
    }

    pub async fn cron_run(&self, id: &str) -> Result<Value, String> {
        let trimmed = id.trim();
        if trimmed.is_empty() {
            return Err("cron job id is required".to_string());
        }
        self.rpc(
            "cron.run",
            json!({ "id": trimmed, "mode": "force" }),
            Duration::from_secs(15),
        )
        .await
    }

    pub fn handle_hook_event(self: &Arc<Self>, payload: &Value) -> Value {
        let event_name = payload
            .get("event")
            .or_else(|| payload.get("type"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        match event_name {
            "exec.approval.requested" => self.spawn_approval_card("exec", payload),
            "plugin.approval.requested" => self.spawn_approval_card("plugin", payload),
            "openclaw.approval.requested" => self.spawn_approval_card("system-agent", payload),
            "exec.approval.resolved"
            | "plugin.approval.resolved"
            | "openclaw.approval.resolved" => {
                if let Some(id) = payload.get("id").and_then(|v| v.as_str()) {
                    self.withdraw_approval_id(id);
                }
            }
            "sessions.changed" => self.handle_sessions_changed(payload),
            "session.message" => self.handle_session_message(payload),
            _ => {}
        }
        json!({ "ok": true })
    }

    fn ingest_sessions_payload(&self, val: &Value) {
        let rows = val
            .get("list")
            .and_then(|l| l.get("sessions").or_else(|| l.get("rows")))
            .or_else(|| val.get("sessions"))
            .or_else(|| val.get("rows"))
            .and_then(|v| v.as_array())
            .or_else(|| val.as_array());
        let Some(rows) = rows else {
            return;
        };
        let cfg = self.config.get().open_claw;
        let mut g = self.inner.lock().unwrap();
        g.sessions.clear();
        g.session_rows.clear();
        for row in rows {
            if let Some(sess) = parse_openclaw_session_row(row, cfg.share_session_titles) {
                let raw_key = sess
                    .id
                    .strip_prefix("openclaw:")
                    .unwrap_or(&sess.id)
                    .to_string();
                g.session_rows.insert(raw_key.clone(), row.clone());
                g.sessions.insert(raw_key, sess);
            }
        }
        drop(g);
        self.push.emit("openclaw-status", None);
    }

    fn handle_sessions_changed(&self, payload: &Value) {
        let cfg = self.config.get().open_claw;
        let key = payload
            .get("sessionKey")
            .or_else(|| payload.get("key"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let reason = payload.get("reason").and_then(|v| v.as_str()).unwrap_or("");
        if reason == "delete" {
            if let Some(k) = key {
                let mut g = self.inner.lock().unwrap();
                g.sessions.remove(k);
                g.session_rows.remove(k);
            }
            self.push.emit("openclaw-status", None);
            return;
        }
        let row_val = payload.get("session").unwrap_or(payload);
        if let Some(mut sess) = parse_openclaw_session_row(row_val, cfg.share_session_titles) {
            if sess.id == "openclaw:" {
                if let Some(k) = key {
                    sess.id = format!("openclaw:{}", k);
                }
            }
            let raw_key = sess
                .id
                .strip_prefix("openclaw:")
                .unwrap_or(&sess.id)
                .to_string();
            let mut g = self.inner.lock().unwrap();
            g.session_rows.insert(raw_key.clone(), row_val.clone());
            g.sessions.insert(raw_key, sess);
        }
        self.push.emit("openclaw-status", None);
    }

    fn handle_session_message(&self, payload: &Value) {
        let cfg = self.config.get().open_claw;
        let key = payload
            .get("sessionKey")
            .or_else(|| payload.get("session").and_then(|s| s.get("key")))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if key.is_empty() {
            return;
        }
        if let Some(sess_obj) = payload.get("session") {
            if let Some(sess) = parse_openclaw_session_row(sess_obj, cfg.share_session_titles) {
                let mut g = self.inner.lock().unwrap();
                g.session_rows.insert(key.to_string(), sess_obj.clone());
                g.sessions.insert(key.to_string(), sess);
            }
        }
        if !cfg.share_conversation {
            return;
        }
        if let Some(msg) = payload.get("message") {
            if let Some(item) = parse_single_message(msg, payload.get("messageId").and_then(|v| v.as_str())) {
                self.append_transcript_item(key, item);
            }
        }
    }

    fn handle_chat_event(&self, payload: &Value) {
        let cfg = self.config.get().open_claw;
        if !cfg.share_conversation {
            return;
        }
        let key = payload
            .get("sessionKey")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if key.is_empty() {
            return;
        }
        let state = payload.get("state").and_then(|v| v.as_str()).unwrap_or("");
        let run_id = payload
            .get("runId")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        if let Some(msg) = payload.get("message") {
            if let Some(mut item) = parse_single_message(msg, run_id.as_deref()) {
                item.streaming = state == "delta";
                self.append_transcript_item(key, item);
            }
        }
    }

    fn append_transcript_item(&self, key: &str, item: OpenClawTranscriptItem) {
        let mut g = self.inner.lock().unwrap();
        let entry = g.transcripts.entry(key.to_string()).or_default();
        if let Some(rid) = item.run_id.as_deref() {
            if let Some(existing) = entry
                .iter_mut()
                .rev()
                .find(|m| m.role == item.role && m.run_id.as_deref() == Some(rid))
            {
                existing.text = item.text;
                existing.timestamp = item.timestamp;
                existing.streaming = item.streaming;
                return;
            }
        }
        if let Some(pos) = entry.iter().position(|m| m.id == item.id) {
            entry[pos] = item;
        } else {
            entry.push(item);
            if entry.len() > MAX_TRANSCRIPT_MESSAGES {
                let extra = entry.len() - MAX_TRANSCRIPT_MESSAGES;
                entry.drain(..extra);
            }
        }
    }

    pub fn latest_assistant_message_since(&self, session_key: &str, after_ms: i64) -> Option<String> {
        let g = self.inner.lock().unwrap();
        g.transcripts.get(session_key).and_then(|items| {
            items
                .iter()
                .rev()
                .find(|m| m.role == "assistant" && !m.streaming && m.timestamp >= after_ms && !m.text.trim().is_empty())
                .map(|m| m.text.clone())
        })
    }

    fn ingest_cron_list(&self, val: &Value) {
        let jobs = val
            .get("jobs")
            .and_then(|v| v.as_array())
            .or_else(|| val.as_array())
            .cloned()
            .unwrap_or_default();
        self.inner.lock().unwrap().cron_jobs = jobs;
    }

    fn spawn_approval_card(self: &Arc<Self>, kind: &str, payload: &Value) {
        let cfg = self.config.get().open_claw;
        if !cfg.enabled || !cfg.phone_approvals {
            self.approvals.skipped("OpenClaw", "Ask on the phone is off");
            return;
        }
        if cfg.only_when_away && self.idle.idle_seconds() < 60.0 {
            self.approvals
                .skipped("OpenClaw", "the computer is in use (Only when I am away)");
            return;
        }
        let Some(id) = payload
            .get("id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return;
        };

        let req = payload.get("request").unwrap_or(payload);
        let session_key = req
            .get("sessionKey")
            .and_then(|v| v.as_str())
            .unwrap_or("main")
            .to_string();
        let agent_id = req
            .get("agentId")
            .and_then(|v| v.as_str())
            .unwrap_or("openclaw")
            .to_string();
        let command = req
            .get("command")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let cwd = req
            .get("cwd")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let title_str = req
            .get("title")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let desc_str = req
            .get("description")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let now = now_unix_ms();
        let created_at = payload
            .get("createdAtMs")
            .and_then(|v| v.as_i64())
            .unwrap_or(now);
        let timeout_ms = (cfg.timeout_sec.clamp(10, 3600) as i64) * 1000;
        let expires_at = payload
            .get("expiresAtMs")
            .and_then(|v| v.as_i64())
            .filter(|&e| e > now)
            .unwrap_or(now + timeout_ms);

        let card_id = format!("oc:{}", id);
        let tool = match kind {
            "exec" => "Run a command".to_string(),
            "plugin" => title_str
                .map(|t| format!("Plugin: {}", t))
                .unwrap_or_else(|| "Plugin action".to_string()),
            _ => title_str
                .map(str::to_string)
                .unwrap_or_else(|| "OpenClaw approval".to_string()),
        };
        let detail = match (command, title_str, desc_str) {
            (Some(cmd), _, _) => cmd.to_string(),
            (None, Some(t), Some(d)) => format!("{}: {}", t, d),
            (None, Some(t), None) => t.to_string(),
            (None, None, Some(d)) => d.to_string(),
            _ => serde_json::to_string_pretty(req).unwrap_or_else(|_| "Approval requested".to_string()),
        };
        let project = if !cwd.is_empty() {
            Path::new(cwd.trim_end_matches(['/', '\\']))
                .file_name()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(&agent_id)
                .to_string()
        } else {
            agent_id.clone()
        };

        let mut approval = Approval::permission(
            card_id.clone(),
            "OpenClaw".to_string(),
            session_key.clone(),
            project,
            cwd,
            tool,
            detail,
            desc_str.map(str::to_string),
            created_at,
            expires_at,
            kind == "exec",
        );
        if kind == "exec" {
            approval.always = true;
            let countdown_ms = (cfg.always_countdown_sec.clamp(0, 60) as i64) * 1000;
            approval.always_not_before = now + countdown_ms;
            approval.always_pattern = command.map(|c| c.chars().take(120).collect());
        }

        let cancel = CancelToken::new();
        {
            let mut g = self.inner.lock().unwrap();
            if g.approvals_meta.contains_key(id) {
                return;
            }
            g.approvals_meta.insert(
                id.to_string(),
                PendingApprovalMeta {
                    kind: kind.to_string(),
                    session_key,
                    cancel: cancel.clone(),
                },
            );
        }

        let me = Arc::clone(self);
        let raw_id = id.to_string();
        let kind_owned = kind.to_string();
        tokio::spawn(async move {
            let outcome = me.approvals.ask_async(approval, cancel).await;
            me.inner.lock().unwrap().approvals_meta.remove(&raw_id);
            let Some(decision) = outcome else {
                return;
            };
            let oc_decision = match decision.as_str() {
                "allow" => "allow-once",
                "always" => "allow-always",
                _ => "deny",
            };
            let method = match kind_owned.as_str() {
                "exec" => "exec.approval.resolve",
                "plugin" => "plugin.approval.resolve",
                _ => "approval.resolve",
            };
            let res = me
                .rpc(
                    method,
                    json!({ "id": raw_id, "decision": oc_decision }),
                    Duration::from_secs(6),
                )
                .await;
            if let Err(e) = res {
                // Fallback to universal approval.resolve if specific method fails
                if method != "approval.resolve" {
                    let _ = me
                        .rpc(
                            "approval.resolve",
                            json!({ "id": raw_id, "decision": oc_decision }),
                            Duration::from_secs(6),
                        )
                        .await;
                } else {
                    tracing::warn!("openclaw approval {} resolve failed: {}", raw_id, e);
                }
            }
        });
    }

    fn withdraw_approval_id(&self, raw_id: &str) {
        if let Some(meta) = self.inner.lock().unwrap().approvals_meta.remove(raw_id) {
            meta.cancel.cancel();
            let card_id = format!("oc:{}", raw_id);
            self.approvals
                .withdraw("OpenClaw", &meta.session_key, None, None, None);
            tracing::debug!("openclaw approval {} withdrawn ({})", card_id, meta.kind);
        }
    }

    fn withdraw_all_approvals(&self) {
        let items: Vec<(String, PendingApprovalMeta)> =
            self.inner.lock().unwrap().approvals_meta.drain().collect();
        for (_, meta) in items {
            meta.cancel.cancel();
            self.approvals
                .withdraw("OpenClaw", &meta.session_key, None, None, None);
        }
    }
}

pub fn parse_openclaw_session_row(row: &Value, share_titles: bool) -> Option<AgentSession> {
    let obj = row.as_object()?;
    let key = obj
        .get("key")
        .or_else(|| obj.get("sessionKey"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;

    let raw_status = obj
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let has_active = obj
        .get("hasActiveRun")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let status = if has_active || matches!(raw_status.as_str(), "queued" | "running") {
        "busy"
    } else {
        "idle"
    };
    let outcome = match raw_status.as_str() {
        "done" => Some("completed".to_string()),
        "failed" => Some("failed".to_string()),
        "interrupted" | "killed" | "timeout" => Some("aborted".to_string()),
        _ => None,
    };

    let cwd = obj
        .get("execCwd")
        .or_else(|| obj.get("workspaceDir"))
        .or_else(|| obj.get("spawnedCwd"))
        .or_else(|| obj.get("spawnedWorkspaceDir"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let agent_id = obj
        .get("agentId")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let channel = obj
        .get("channel")
        .or_else(|| obj.get("lastChannel"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let origin_label = obj
        .get("origin")
        .and_then(|o| o.get("label"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let project = if !cwd.trim().is_empty() {
        Path::new(cwd.trim_end_matches(['/', '\\']))
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("openclaw")
            .to_string()
    } else if let Some(ch) = channel {
        ch.to_string()
    } else if let Some(ag) = agent_id {
        ag.to_string()
    } else {
        "openclaw".to_string()
    };

    let name = obj
        .get("displayName")
        .or_else(|| obj.get("label"))
        .or_else(|| obj.get("autoLabel"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| origin_label.map(|l| format!("{}: {}", channel.unwrap_or("openclaw"), l)))
        .unwrap_or_else(|| {
            if obj.get("isMain").and_then(|v| v.as_bool()) == Some(true) {
                format!("{}:main", agent_id.unwrap_or("openclaw"))
            } else {
                key.split(':')
                    .last()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("main")
                    .to_string()
            }
        });

    let since = obj
        .get("lastActivityAt")
        .or_else(|| obj.get("updatedAt"))
        .or_else(|| obj.get("snapshotAt"))
        .and_then(|v| v.as_i64())
        .unwrap_or_else(now_unix_ms);
    let started_at = obj
        .get("startedAt")
        .or_else(|| obj.get("createdAt"))
        .and_then(|v| v.as_i64())
        .unwrap_or(since);

    let title = if share_titles {
        obj.get("derivedTitle")
            .or_else(|| obj.get("label"))
            .or_else(|| obj.get("lastMessagePreview"))
            .or_else(|| obj.get("displayName"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(160).collect())
    } else {
        None
    };

    let mut s = AgentSession::minimal(
        format!("openclaw:{}", key),
        "openclaw",
        name,
        project,
        status,
        None,
        since,
        started_at,
    );
    s.title = title;
    s.outcome = outcome;
    s.model = obj
        .get("activeModel")
        .or_else(|| obj.get("model"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    s.input_tokens = obj.get("inputTokens").and_then(|v| v.as_i64());
    s.output_tokens = obj.get("outputTokens").and_then(|v| v.as_i64());
    s.total_tokens = obj.get("totalTokens").and_then(|v| v.as_i64()).or_else(|| {
        match (s.input_tokens, s.output_tokens) {
            (Some(i), Some(o)) => Some(i + o),
            _ => None,
        }
    });
    s.context_window = obj.get("contextTokens").and_then(|v| v.as_i64());
    Some(s)
}

fn parse_chat_history_messages(doc: &Value) -> Vec<OpenClawTranscriptItem> {
    let arr = doc
        .get("messages")
        .or_else(|| doc.get("entries"))
        .or_else(|| doc.get("turns"))
        .and_then(|v| v.as_array())
        .or_else(|| doc.as_array());
    let Some(arr) = arr else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (idx, m) in arr.iter().enumerate() {
        let fallback_id = format!("hist-{}", idx);
        if let Some(item) = parse_single_message(m, Some(&fallback_id)) {
            out.push(item);
        }
    }
    out
}

fn parse_single_message(msg: &Value, fallback_id: Option<&str>) -> Option<OpenClawTranscriptItem> {
    let obj = msg.as_object()?;
    let role = obj
        .get("role")
        .and_then(|v| v.as_str())
        .unwrap_or("assistant")
        .to_string();
    let text = extract_message_text(obj);
    if text.is_empty() {
        return None;
    }
    let id = obj
        .get("id")
        .or_else(|| obj.get("messageId"))
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .or_else(|| fallback_id.map(str::to_string))
        .unwrap_or_else(|| format!("m-{}", uuid::Uuid::new_v4()));
    let ts = obj
        .get("timestamp")
        .or_else(|| obj.get("createdAt"))
        .or_else(|| obj.get("at"))
        .and_then(|v| v.as_i64())
        .unwrap_or_else(now_unix_ms);
    let run_id = obj
        .get("runId")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    Some(OpenClawTranscriptItem {
        id,
        role,
        text,
        timestamp: ts,
        run_id,
        streaming: false,
    })
}

fn extract_message_text(obj: &Map<String, Value>) -> String {
    if let Some(t) = obj.get("text").and_then(|v| v.as_str()) {
        return t.trim().to_string();
    }
    if let Some(c) = obj.get("content") {
        if let Some(s) = c.as_str() {
            return s.trim().to_string();
        }
        if let Some(arr) = c.as_array() {
            let mut parts = Vec::new();
            for block in arr {
                if let Some(s) = block.as_str() {
                    if !s.trim().is_empty() {
                        parts.push(s.trim().to_string());
                    }
                } else if let Some(bobj) = block.as_object() {
                    let btype = bobj.get("type").and_then(|v| v.as_str()).unwrap_or("text");
                    if btype == "text" || btype == "output_text" || btype == "input_text" {
                        if let Some(txt) = bobj.get("text").and_then(|v| v.as_str()) {
                            if !txt.trim().is_empty() {
                                parts.push(txt.trim().to_string());
                            }
                        }
                    } else if btype == "toolCall" {
                        let tname = bobj.get("name").and_then(|v| v.as_str()).unwrap_or("tool");
                        let summary = bobj
                            .get("arguments")
                            .and_then(|a| a.get("title").or_else(|| a.get("command")))
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        if let Some(s) = summary {
                            parts.push(format!("[{}] {}", tname, s.chars().take(120).collect::<String>()));
                        } else {
                            parts.push(format!("[{}]", tname));
                        }
                    }
                }
            }
            return parts.join("\n");
        }
    }
    String::new()
}

async fn read_openclaw_sqlite_fallback(
    home_override: Option<&Path>,
    share_titles: bool,
) -> (Vec<AgentSession>, Vec<Value>) {
    let db = openclaw_state_dir(home_override).join("state/openclaw.sqlite");
    if !db.is_file() {
        return (Vec::new(), Vec::new());
    }
    let sqlite_bin = find_tool("sqlite3")
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "/usr/bin/sqlite3".to_string());
    let db_str = db.to_string_lossy().into_owned();

    let sess_q = "SELECT h.session_key AS session_key, h.agent_id AS agent_id, h.updated_at AS updated_at, \
        e.summary AS summary, e.kind AS kind, e.occurred_at AS occurred_at \
        FROM session_state_heads h \
        LEFT JOIN session_state_events e ON e.sequence = h.last_sequence \
        ORDER BY h.updated_at DESC LIMIT 30;";
    let sess_out = run_tool(
        &sqlite_bin,
        &["-readonly", "-json", &db_str, sess_q],
        Duration::from_secs(3),
        None,
        &[],
    )
    .await
    .ok()
    .filter(|r| r.exit_code == 0)
    .map(|r| r.output)
    .unwrap_or_default();

    let mut sessions = Vec::new();
    if let Ok(Value::Array(rows)) = serde_json::from_str::<Value>(&sess_out) {
        for r in rows {
            let Some(key) = r.get("session_key").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
                continue;
            };
            let agent = r
                .get("agent_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("openclaw");
            let updated_at = r.get("updated_at").and_then(|v| v.as_i64()).unwrap_or(0);
            let name = key.split(':').last().unwrap_or(agent).to_string();
            let mut s = AgentSession::minimal(
                format!("openclaw:{}", key),
                "openclaw",
                name,
                agent.to_string(),
                "idle",
                None,
                updated_at,
                updated_at,
            );
            if share_titles {
                s.title = r
                    .get("summary")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .map(|t| t.chars().take(140).collect());
            }
            sessions.push(s);
        }
    }

    let cron_q = "SELECT job_id, name, description, enabled, agent_id, payload_kind, state_json, updated_at \
        FROM cron_jobs ORDER BY sort_order ASC, updated_at DESC LIMIT 50;";
    let cron_out = run_tool(
        &sqlite_bin,
        &["-readonly", "-json", &db_str, cron_q],
        Duration::from_secs(3),
        None,
        &[],
    )
    .await
    .ok()
    .filter(|r| r.exit_code == 0)
    .map(|r| r.output)
    .unwrap_or_default();

    let mut crons = Vec::new();
    if let Ok(Value::Array(rows)) = serde_json::from_str::<Value>(&cron_out) {
        for r in rows {
            let Some(job_id) = r.get("job_id").and_then(|v| v.as_str()) else {
                continue;
            };
            crons.push(json!({
                "id": job_id,
                "name": r.get("name").and_then(|v| v.as_str()).unwrap_or(job_id),
                "description": r.get("description").and_then(|v| v.as_str()),
                "enabled": r.get("enabled").and_then(|v| v.as_i64()).unwrap_or(1) != 0,
                "agentId": r.get("agent_id").and_then(|v| v.as_str()),
                "payloadKind": r.get("payload_kind").and_then(|v| v.as_str()),
                "updatedAtMs": r.get("updated_at").and_then(|v| v.as_i64()),
            }));
        }
    }

    (sessions, crons)
}

async fn ws_connect(url_str: &str) -> Result<GatewayWsStream, String> {
    let url = Url::parse(url_str.trim()).map_err(|e| format!("invalid gateway URL: {}", e))?;
    if url.scheme() != "ws" && url.scheme() != "wss" {
        return Err("OpenClaw Gateway URL must start with ws:// or wss://".to_string());
    }
    let host = url
        .host_str()
        .ok_or_else(|| "missing host in gateway URL".to_string())?
        .to_string();
    let port = url
        .port_or_known_default()
        .ok_or_else(|| "missing port in gateway URL".to_string())?;

    let tcp = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::TcpStream::connect((host.as_str(), port)),
    )
    .await
    .map_err(|_| format!("OpenClaw Gateway at {}:{} timed out", host, port))?
    .map_err(|e| format!("OpenClaw Gateway TCP connect failed: {}", e))?;

    let stream: Pin<Box<dyn AsyncRwStream + Send>> = if url.scheme() == "wss" {
        let mut root_store = rustls::RootCertStore::empty();
        root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let _ = rustls::crypto::ring::default_provider().install_default();
        let cfg = rustls::ClientConfig::builder()
            .with_root_certificates(root_store)
            .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(cfg));
        let server_name = rustls_pki_types::ServerName::try_from(host)
            .map_err(|_| "invalid TLS server name".to_string())?;
        let tls = tokio::time::timeout(Duration::from_secs(5), connector.connect(server_name, tcp))
            .await
            .map_err(|_| "OpenClaw Gateway TLS handshake timed out".to_string())?
            .map_err(|e| format!("TLS handshake failed: {}", e))?;
        Box::pin(tls)
    } else {
        Box::pin(tcp)
    };

    let req = url_str
        .trim()
        .into_client_request()
        .map_err(|e| e.to_string())?;
    let mut ws_cfg = WebSocketConfig::default();
    ws_cfg.max_message_size = Some(MAX_WS_FRAME_BYTES);
    ws_cfg.max_frame_size = Some(MAX_WS_FRAME_BYTES);

    let (ws, _) = tokio::time::timeout(
        Duration::from_secs(5),
        tokio_tungstenite::client_async_with_config(req, stream, Some(ws_cfg)),
    )
    .await
    .map_err(|_| "OpenClaw WebSocket upgrade timed out".to_string())?
    .map_err(|e| format!("WebSocket upgrade failed: {}", e))?;

    Ok(ws)
}

fn ws_msg_to_text(m: WsMessage) -> Option<String> {
    match m {
        WsMessage::Text(t) => Some(t.to_string()),
        WsMessage::Binary(b) => Some(String::from_utf8_lossy(&b).into_owned()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_async;

    #[test]
    fn ed25519_v3_signature_and_device_id_match_openclaw_spec() {
        let dir = std::env::temp_dir().join(format!("hd_oc_id_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("id.json");
        let id = DeviceIdentity::load_or_create(path.clone());
        assert_eq!(id.device_id.len(), 64);
        assert!(!id.public_key_b64url.contains('='));

        let payload = build_v3_signature_payload(
            &id.device_id,
            "gateway-client",
            "backend",
            "operator",
            &OPENCLAW_SCOPES,
            1_700_000_000_000,
            "",
            "nonce-123",
            "MacOS",
            "Desktop",
        );
        assert!(payload.starts_with(&format!("v3|{}|gateway-client|backend|operator|", id.device_id)));
        assert!(payload.ends_with("|1700000000000||nonce-123|macos|desktop"));

        let sig = id.sign_v3(
            "gateway-client",
            "backend",
            "operator",
            &OPENCLAW_SCOPES,
            1_700_000_000_000,
            "",
            "nonce-123",
            "MacOS",
            "Desktop",
        );
        assert!(!sig.contains('='));

        // Reloading from disk preserves identical device_id and keypair
        let id2 = DeviceIdentity::load_or_create(path);
        assert_eq!(id.device_id, id2.device_id);
        assert_eq!(id.public_key_b64url, id2.public_key_b64url);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discovers_remote_and_local_gateway_from_openclaw_json() {
        let dir = std::env::temp_dir().join(format!("hd_oc_disc_{}", uuid::Uuid::new_v4()));
        let oc = dir.join(".openclaw");
        std::fs::create_dir_all(&oc).unwrap();
        std::fs::write(
            oc.join("openclaw.json"),
            r#"{
              "gateway": {
                "mode": "remote",
                "remote": {
                  "url": "ws://10.0.0.5:18789",
                  "password": "secret-pw"
                }
              }
            }"#,
        )
        .unwrap();
        let cfg = OpenClawConfig::default();
        let gw = discover_gateway_config(&cfg, Some(&dir)).unwrap();
        assert_eq!(gw.url, "ws://10.0.0.5:18789");
        assert_eq!(gw.password.as_deref(), Some("secret-pw"));
        assert_eq!(gw.mode, "remote");

        let mut override_cfg = OpenClawConfig::default();
        override_cfg.gateway_url = Some("wss://my-gw.ts.net".into());
        override_cfg.token = Some("override-tok".into());
        let gw2 = discover_gateway_config(&override_cfg, Some(&dir)).unwrap();
        assert_eq!(gw2.url, "wss://my-gw.ts.net");
        assert_eq!(gw2.token.as_deref(), Some("override-tok"));
        assert_eq!(gw2.source, "settings");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn mock_gateway_v4_handshake_sessions_and_approvals() {
        let dir = std::env::temp_dir().join(format!("hd_oc_ws_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let paths = AppPaths {
            config_dir: dir.clone(),
            local_dir: dir.clone(),
            config_path: dir.join("config.json"),
            log_path: dir.join("agent.log"),
            install_dir: dir.join("app"),
        };
        let cfg_store = ConfigStore::new(paths.config_path.clone());
        let push = PushStore::new(paths.data_path());
        let approvals = ApprovalStore::new(push.clone());
        approvals.set_phone_connected_for_test(Some(true));

        struct ZeroIdle;
        impl IdleSecondsProvider for ZeroIdle {
            fn idle_seconds(&self) -> f64 {
                120.0
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (resolved_tx, resolved_rx) = tokio::sync::oneshot::channel::<Value>();
        let mut resolved_tx_opt = Some(resolved_tx);

        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(tcp).await.unwrap();
            // 1. Send challenge
            ws.send(WsMessage::Text(
                json!({
                    "type": "event",
                    "event": "connect.challenge",
                    "payload": { "nonce": "n-abc", "ts": 1_700_000_000_000i64 }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

            // 2. Expect connect req
            while let Some(Ok(WsMessage::Text(txt))) = ws.next().await {
                let doc: Value = serde_json::from_str(&txt).unwrap();
                let id = doc["id"].as_str().unwrap().to_string();
                let method = doc["method"].as_str().unwrap();
                match method {
                    "connect" => {
                        assert_eq!(doc["params"]["minProtocol"], 4);
                        assert_eq!(doc["params"]["role"], "operator");
                        ws.send(WsMessage::Text(
                            json!({
                                "type": "res",
                                "id": id,
                                "ok": true,
                                "payload": {
                                    "features": { "capabilities": ["talk-session-close-disposition"] },
                                    "auth": { "deviceToken": "dt-issued-1", "scopes": ["operator.admin"] }
                                }
                            })
                            .to_string()
                            .into(),
                        ))
                        .await
                        .unwrap();
                    }
                    "sessions.subscribe" => {
                        ws.send(WsMessage::Text(
                            json!({
                                "type": "res",
                                "id": id,
                                "ok": true,
                                "payload": {
                                    "sessions": [{
                                        "key": "agent:main:main",
                                        "kind": "direct",
                                        "displayName": "Main",
                                        "status": "running",
                                        "activeModel": "gpt-5",
                                        "updatedAt": 1_700_000_005_000i64,
                                        "createdAt": 1_700_000_000_000i64,
                                        "inputTokens": 120,
                                        "outputTokens": 45
                                    }]
                                }
                            })
                            .to_string()
                            .into(),
                        ))
                        .await
                        .unwrap();
                    }
                    "exec.approval.list" | "plugin.approval.list" | "openclaw.approval.list" => {
                        ws.send(WsMessage::Text(
                            json!({ "type": "res", "id": id, "ok": true, "payload": [] })
                                .to_string()
                                .into(),
                        ))
                        .await
                        .unwrap();
                        if method == "openclaw.approval.list" {
                            // Push a live exec approval request
                            ws.send(WsMessage::Text(
                                json!({
                                    "type": "event",
                                    "event": "exec.approval.requested",
                                    "payload": {
                                        "id": "appr-1",
                                        "createdAtMs": 1_700_000_006_000i64,
                                        "expiresAtMs": 9_999_999_999_000i64,
                                        "request": {
                                            "command": "rm -rf /tmp/test",
                                            "cwd": "/Users/test/repo",
                                            "sessionKey": "agent:main:main",
                                            "agentId": "main"
                                        }
                                    }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await
                            .unwrap();
                        }
                    }
                    "cron.list" => {
                        ws.send(WsMessage::Text(
                            json!({ "type": "res", "id": id, "ok": true, "payload": { "jobs": [] } })
                                .to_string()
                                .into(),
                        ))
                        .await
                        .unwrap();
                    }
                    "exec.approval.resolve" => {
                        if let Some(tx) = resolved_tx_opt.take() {
                            let _ = tx.send(doc["params"].clone());
                        }
                        ws.send(WsMessage::Text(
                            json!({ "type": "res", "id": id, "ok": true, "payload": { "ok": true } })
                                .to_string()
                                .into(),
                        ))
                        .await
                        .unwrap();
                        break;
                    }
                    _ => {
                        ws.send(WsMessage::Text(
                            json!({ "type": "res", "id": id, "ok": true, "payload": {} })
                                .to_string()
                                .into(),
                        ))
                        .await
                        .unwrap();
                    }
                }
            }
        });

        let mut cfg = cfg_store.get();
        cfg.open_claw.enabled = true;
        cfg.open_claw.gateway_url = Some(format!("ws://127.0.0.1:{}", port));
        cfg.open_claw.password = Some("pw".into());
        cfg.open_claw.voice.enabled = false;
        cfg_store
            .save(&serde_json::to_string(&cfg).unwrap(), None)
            .unwrap();

        let client = OpenClawClient::new(&paths, cfg_store, approvals.clone(), push, Arc::new(ZeroIdle));
        let handle = client.clone().spawn();

        for _ in 0..80 {
            if client.is_connected() && !client.sessions_snapshot().is_empty() && !approvals.snapshot().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(client.is_connected());
        let snaps = client.sessions_snapshot();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].id, "openclaw:agent:main:main");
        assert_eq!(snaps[0].status, "waiting"); // waiting on pending approval!

        let apprs = approvals.snapshot();
        assert_eq!(apprs.len(), 1);
        assert_eq!(apprs[0].id, "oc:appr-1");
        assert!(approvals.decide("oc:appr-1", "allow", None));

        let resolved = tokio::time::timeout(Duration::from_secs(3), resolved_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resolved["id"], "appr-1");
        assert_eq!(resolved["decision"], "allow-once");

        client.stop();
        let _ = handle.await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}

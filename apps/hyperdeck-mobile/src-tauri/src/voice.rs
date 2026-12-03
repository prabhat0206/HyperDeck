use futures_util::{SinkExt, StreamExt};
use http::HeaderValue;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async_tls_with_config, Connector};

use crate::tls::pinned_tls_config;
use crate::transport::{AgentLink, EndpointTarget};

const MAX_OUTBOUND_PCM_FRAMES: usize = 32;
const MAX_OUTBOUND_CMD_QUEUE: usize = 64;
const DEFAULT_SAMPLE_RATE_HZ: u32 = 24_000;
const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const WS_PING_INTERVAL: Duration = Duration::from_secs(25);
const WS_DEAD_TIMEOUT: Duration = Duration::from_secs(60);
/// How long after sending `start` an idle status is still treated as the server's pre-start snapshot.
const START_CONFIRM_WINDOW: Duration = Duration::from_secs(15);
const CMD_STALE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
struct QueuedCmd {
    kind: String,
    text: String,
    queued_at: Instant,
}

pub struct VoiceManager {
    voice_desired: AtomicBool,
    /// When the last `start` left over the socket; cleared once the server confirms or ends a session.
    /// While set (and fresh), an `idle` status is the server's pre-start snapshot, not a lost session.
    start_sent_at: Mutex<Option<Instant>>,
    voice_ws_connected: AtomicBool,
    voice_wake: Arc<Notify>,
    voice_out_notify: Arc<Notify>,
    voice_cmds: Mutex<VecDeque<QueuedCmd>>,
    voice_pcm: Mutex<VecDeque<Vec<u8>>>,
    last_voice_status: RwLock<Option<String>>,

    phone_mic_desired: AtomicBool,
    phone_mic_ws_connected: AtomicBool,
    phone_mic_sample_rate_hz: AtomicU32,
    phone_mic_wake: Arc<Notify>,
    phone_mic_out_notify: Arc<Notify>,
    phone_mic_pcm: Mutex<VecDeque<Vec<u8>>>,
    phone_mic_config_dirty: AtomicBool,
}

impl Default for VoiceManager {
    fn default() -> Self {
        Self::new()
    }
}

impl VoiceManager {
    pub fn new() -> Self {
        Self {
            voice_desired: AtomicBool::new(false),
            start_sent_at: Mutex::new(None),
            voice_ws_connected: AtomicBool::new(false),
            voice_wake: Arc::new(Notify::new()),
            voice_out_notify: Arc::new(Notify::new()),
            voice_cmds: Mutex::new(VecDeque::new()),
            voice_pcm: Mutex::new(VecDeque::new()),
            last_voice_status: RwLock::new(None),

            phone_mic_desired: AtomicBool::new(false),
            phone_mic_ws_connected: AtomicBool::new(false),
            phone_mic_sample_rate_hz: AtomicU32::new(DEFAULT_SAMPLE_RATE_HZ),
            phone_mic_wake: Arc::new(Notify::new()),
            phone_mic_out_notify: Arc::new(Notify::new()),
            phone_mic_pcm: Mutex::new(VecDeque::new()),
            phone_mic_config_dirty: AtomicBool::new(false),
        }
    }

    pub fn notify_all(&self) {
        self.voice_wake.notify_waiters();
        self.phone_mic_wake.notify_waiters();
    }

    pub fn is_voice_desired(&self) -> bool {
        self.voice_desired.load(Ordering::Acquire)
    }

    pub fn is_voice_connected(&self) -> bool {
        self.voice_ws_connected.load(Ordering::Acquire)
    }

    pub fn is_phone_mic_desired(&self) -> bool {
        self.phone_mic_desired.load(Ordering::Acquire)
    }

    pub fn is_phone_mic_connected(&self) -> bool {
        self.phone_mic_ws_connected.load(Ordering::Acquire)
    }

    pub fn last_status_json(&self) -> String {
        self.last_voice_status
            .read()
            .unwrap()
            .clone()
            .unwrap_or_else(|| "{}".to_string())
    }

    pub fn start_voice(&self, link: &AgentLink, options_json: &str) -> bool {
        let start_text = match normalize_start_options(options_json) {
            Ok(s) => s,
            Err(err) => {
                link.emit_voice_event(&voice_error_json(&err));
                return false;
            }
        };

        if !self.voice_ws_connected.load(Ordering::Acquire) && link.resolve_targets(true).is_empty()
        {
            link.emit_voice_event(&voice_error_json("No paired or USB computer connected"));
            return false;
        }

        self.voice_desired.store(true, Ordering::Release);
        self.voice_pcm.lock().unwrap().clear();
        {
            let mut cmds = self.voice_cmds.lock().unwrap();
            cmds.retain(|c| c.kind != "start" && c.kind != "stop");
            if cmds.len() >= MAX_OUTBOUND_CMD_QUEUE {
                cmds.pop_front();
            }
            cmds.push_back(QueuedCmd {
                kind: "start".to_string(),
                text: start_text,
                queued_at: Instant::now(),
            });
        }
        self.voice_wake.notify_waiters();
        self.voice_out_notify.notify_waiters();
        true
    }

    pub fn stop_voice(&self, disposition: &str) -> bool {
        let was_desired = self.voice_desired.swap(false, Ordering::AcqRel);
        self.voice_pcm.lock().unwrap().clear();

        let ws_up = self.voice_ws_connected.load(Ordering::Acquire);
        {
            let mut cmds = self.voice_cmds.lock().unwrap();
            let had_unsent_start = cmds.iter().any(|c| c.kind == "start");
            cmds.retain(|c| c.kind != "start" && c.kind != "stop");
            if (ws_up || was_desired) && !had_unsent_start {
                if cmds.len() >= MAX_OUTBOUND_CMD_QUEUE {
                    cmds.pop_front();
                }
                cmds.push_back(QueuedCmd {
                    kind: "stop".to_string(),
                    text: build_stop_command(disposition),
                    queued_at: Instant::now(),
                });
            }
        }
        self.voice_wake.notify_waiters();
        self.voice_out_notify.notify_waiters();
        true
    }

    pub fn send_command(&self, link: &AgentLink, cmd_json: &str) -> bool {
        let (kind, val) = match validate_voice_command(cmd_json) {
            Ok(v) => v,
            Err(err) => {
                link.emit_voice_event(&voice_error_json(&err));
                return false;
            }
        };

        if kind == "start" {
            return self.start_voice(link, cmd_json);
        }
        if kind == "stop" {
            let disp = val
                .get("disposition")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            return self.stop_voice(disp);
        }

        if !self.voice_ws_connected.load(Ordering::Acquire) && link.resolve_targets(true).is_empty()
        {
            link.emit_voice_event(&voice_error_json("No paired or USB computer connected"));
            return false;
        }

        {
            let mut cmds = self.voice_cmds.lock().unwrap();
            if cmds.len() >= MAX_OUTBOUND_CMD_QUEUE {
                cmds.pop_front();
            }
            cmds.push_back(QueuedCmd {
                kind,
                text: val.to_string(),
                queued_at: Instant::now(),
            });
        }
        self.voice_wake.notify_waiters();
        self.voice_out_notify.notify_waiters();
        true
    }

    pub fn send_voice_pcm(&self, pcm: &[u8]) {
        if pcm.is_empty() || !self.voice_desired.load(Ordering::Acquire) {
            return;
        }
        push_pcm_bounded(&self.voice_pcm, pcm, MAX_OUTBOUND_PCM_FRAMES);
        self.voice_out_notify.notify_one();
    }

    pub fn start_phone_mic(&self, link: &AgentLink, sample_rate_hz: u32) -> bool {
        if !self.phone_mic_ws_connected.load(Ordering::Acquire)
            && link.resolve_targets(true).is_empty()
        {
            return false;
        }
        let hz = normalize_sample_rate(sample_rate_hz);
        self.phone_mic_sample_rate_hz.store(hz, Ordering::Release);
        self.phone_mic_pcm.lock().unwrap().clear();
        self.phone_mic_config_dirty.store(true, Ordering::Release);
        self.phone_mic_desired.store(true, Ordering::Release);
        self.phone_mic_wake.notify_waiters();
        self.phone_mic_out_notify.notify_waiters();
        true
    }

    pub fn stop_phone_mic(&self) -> bool {
        self.phone_mic_desired.store(false, Ordering::Release);
        self.phone_mic_config_dirty.store(false, Ordering::Release);
        self.phone_mic_pcm.lock().unwrap().clear();
        self.phone_mic_wake.notify_waiters();
        self.phone_mic_out_notify.notify_waiters();
        true
    }

    pub fn send_phone_mic_pcm(&self, pcm: &[u8]) {
        if pcm.is_empty() || !self.phone_mic_desired.load(Ordering::Acquire) {
            return;
        }
        push_pcm_bounded(&self.phone_mic_pcm, pcm, MAX_OUTBOUND_PCM_FRAMES);
        self.phone_mic_out_notify.notify_one();
    }

    fn handle_inbound_voice_text(&self, link: &AgentLink, txt: &str) {
        if let Ok(doc) = serde_json::from_str::<Value>(txt) {
            let ev_type = doc.get("type").and_then(|v| v.as_str()).unwrap_or("");
            let has_pending_start = self
                .voice_cmds
                .lock()
                .unwrap()
                .iter()
                .any(|c| c.kind == "start");
            let status_state = doc
                .get("status")
                .and_then(|s| s.get("state"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let start_inflight = {
                let mut sent = self.start_sent_at.lock().unwrap();
                if matches!(ev_type, "session.started" | "session.ready" | "session.closed" | "voice.error") {
                    *sent = None;
                }
                sent.is_some_and(|t| t.elapsed() < START_CONFIRM_WINDOW)
            };
            let idle_status = ev_type == "voice.status" && status_state == "idle";
            let ignore_idle_greeting = idle_status && (has_pending_start || start_inflight);
            // An idle snapshot outside a Start means the server no longer has our session (for example
            // it restarted under us). Surface it as a close so every layer stops showing "Listening".
            let session_lost =
                idle_status && !ignore_idle_greeting && self.voice_desired.load(Ordering::Acquire);

            if !ignore_idle_greeting {
                if let Some(status) = doc.get("status") {
                    if let Ok(s) = serde_json::to_string(status) {
                        *self.last_voice_status.write().unwrap() = Some(s);
                    }
                }
            }

            #[cfg(target_os = "android")]
            if matches!(
                ev_type,
                "session.started" | "session.ready" | "session.closed" | "voice.error" | "transcript.done" | "output.text.done"
            ) {
                log::info!("voice inbound event: {} (state={})", ev_type, status_state);
            }

            if session_lost {
                self.voice_desired.store(false, Ordering::Release);
                #[cfg(target_os = "android")]
                log::warn!("voice session lost on server (idle status while active)");
                let closed = json!({
                    "type": "session.closed",
                    "reason": "server-idle",
                    "status": doc.get("status").cloned().unwrap_or(Value::Null),
                });
                link.emit_voice_event(&closed.to_string());
            }

            if !has_pending_start {
                match ev_type {
                    "session.started" | "session.ready" => {
                        self.voice_desired.store(true, Ordering::Release);
                    }
                    "session.closed" => {
                        self.voice_desired.store(false, Ordering::Release);
                    }
                    "voice.error" => {
                        if status_state == "idle" || status_state == "error" || status_state.is_empty() {
                            self.voice_desired.store(false, Ordering::Release);
                        }
                    }
                    _ => {}
                }
            }
        }
        link.emit_voice_event(txt);
    }

    fn has_pending_cmds(&self) -> bool {
        !self.voice_cmds.lock().unwrap().is_empty()
    }

    fn pop_next_cmd(&self) -> Option<QueuedCmd> {
        self.voice_cmds.lock().unwrap().pop_front()
    }

    fn pop_next_voice_pcm(&self) -> Option<Vec<u8>> {
        self.voice_pcm.lock().unwrap().pop_front()
    }

    fn pop_next_phone_mic_pcm(&self) -> Option<Vec<u8>> {
        self.phone_mic_pcm.lock().unwrap().pop_front()
    }

    fn fail_pending_commands_on_connect_error(&self, link: &AgentLink, err: &str) {
        let mut emit_err = false;
        {
            let mut cmds = self.voice_cmds.lock().unwrap();
            let mut retained = VecDeque::new();
            while let Some(c) = cmds.pop_front() {
                if c.kind == "start" {
                    self.voice_desired.store(false, Ordering::Release);
                    self.voice_pcm.lock().unwrap().clear();
                    emit_err = true;
                } else if c.kind == "stop" || c.queued_at.elapsed() >= CMD_STALE_TIMEOUT {
                    if c.kind != "stop" {
                        emit_err = true;
                    }
                } else {
                    retained.push_back(c);
                }
            }
            *cmds = retained;
        }
        if emit_err {
            link.emit_voice_event(&voice_error_json(err));
        }
    }
}

pub async fn run_voice_loop(link: Arc<AgentLink>) {
    let vm = link.voice();
    let wake = vm.voice_wake.clone();
    let mut backoff_ms = 500u64;

    loop {
        if link.is_paused() && !vm.is_voice_desired() && !vm.has_pending_cmds() {
            wake.notified().await;
            backoff_ms = 500;
            continue;
        }

        let targets = link.resolve_targets(true);
        if targets.is_empty() {
            vm.fail_pending_commands_on_connect_error(&link, "No paired or USB computer connected");
            tokio::select! {
                _ = wake.notified() => { backoff_ms = 500; }
                _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            }
            continue;
        }

        let gen_at_start = link.transport_generation();
        let mut connected_once = false;
        let mut last_err = String::from("Voice connection failed");
        let mut saw_http_reject = false;

        for target in targets {
            if link.transport_generation() != gen_at_start {
                break;
            }
            if link.is_paused() && !vm.is_voice_desired() && !vm.has_pending_cmds() {
                break;
            }

            match connect_ws(&link, &target, "/api/openclaw/voice/ws").await {
                Ok(ws) => {
                    #[cfg(target_os = "android")]
                    log::info!("voice ws connected via {}", target.kind);
                    link.mark_target_result(&target, true);
                    connected_once = true;
                    backoff_ms = 500;
                    run_voice_socket(&link, &vm, ws, gen_at_start).await;
                    #[cfg(target_os = "android")]
                    log::info!("voice ws closed ({})", target.kind);
                    break;
                }
                Err(WsConnectError::Http(status, msg)) => {
                    saw_http_reject = true;
                    last_err = format!("Voice endpoint rejected ({})", status);
                    #[cfg(target_os = "android")]
                    log::warn!("voice ws http error {} via {}: {}", status, target.kind, msg);
                    tracing::debug!("voice ws http error {}: {}", status, msg);
                }
                Err(WsConnectError::Network(msg)) => {
                    #[cfg(target_os = "android")]
                    log::warn!("voice ws network error via {}: {}", target.kind, msg);
                    link.mark_target_result(&target, false);
                    last_err = msg;
                }
            }
        }

        if !connected_once {
            vm.fail_pending_commands_on_connect_error(&link, &last_err);
            let max_backoff = if saw_http_reject && !vm.is_voice_desired() {
                15_000
            } else {
                5_000
            };
            backoff_ms = (backoff_ms * 2).min(max_backoff);
        }

        if link.is_paused() && !vm.is_voice_desired() && !vm.has_pending_cmds() {
            continue;
        }

        tokio::select! {
            _ = wake.notified() => { backoff_ms = 500; }
            _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
        }
    }
}

async fn run_voice_socket(
    link: &Arc<AgentLink>,
    vm: &Arc<VoiceManager>,
    ws: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    expected_gen: u64,
) {
    let (mut sink, mut stream) = ws.split();
    vm.voice_ws_connected.store(true, Ordering::Release);

    let wake = vm.voice_wake.clone();
    let out_notify = vm.voice_out_notify.clone();
    let mut ping_interval = tokio::time::interval(WS_PING_INTERVAL);
    ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Consume immediate first tick
    ping_interval.tick().await;
    let mut last_rx = Instant::now();

    loop {
        if link.transport_generation() != expected_gen {
            break;
        }

        // Drain queued JSON commands first so control messages bypass PCM backlog.
        let mut send_failed = false;
        while let Some(cmd) = vm.pop_next_cmd() {
            #[cfg(target_os = "android")]
            log::info!("voice ws sending cmd: {}", cmd.kind);
            if cmd.kind == "start" {
                *vm.start_sent_at.lock().unwrap() = Some(Instant::now());
            }
            if sink.send(Message::Text(cmd.text.into())).await.is_err() {
                send_failed = true;
                break;
            }
        }
        if send_failed {
            break;
        }

        // Drain queued outbound mic PCM16 frames as binary messages.
        while let Some(pcm) = vm.pop_next_voice_pcm() {
            if sink.send(Message::Binary(pcm.into())).await.is_err() {
                send_failed = true;
                break;
            }
        }
        if send_failed {
            break;
        }

        if link.is_paused() && !vm.is_voice_desired() && !vm.has_pending_cmds() {
            break;
        }

        tokio::select! {
            _ = wake.notified() => {}
            _ = out_notify.notified() => {}
            _ = ping_interval.tick() => {
                if last_rx.elapsed() > WS_DEAD_TIMEOUT {
                    break;
                }
                if sink.send(Message::Ping(Vec::new().into())).await.is_err() {
                    break;
                }
            }
            incoming = stream.next() => {
                match incoming {
                    Some(Ok(Message::Text(txt))) => {
                        last_rx = Instant::now();
                        vm.handle_inbound_voice_text(link, txt.as_ref());
                    }
                    Some(Ok(Message::Binary(pcm))) => {
                        last_rx = Instant::now();
                        link.emit_voice_audio(pcm.as_ref());
                    }
                    Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) => {
                        last_rx = Instant::now();
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                        break;
                    }
                    Some(Ok(_)) => {}
                }
            }
        }
    }

    vm.voice_ws_connected.store(false, Ordering::Release);
    let _ = sink.close().await;
}

pub async fn run_phone_mic_loop(link: Arc<AgentLink>) {
    let vm = link.voice();
    let wake = vm.phone_mic_wake.clone();
    let mut backoff_ms = 500u64;

    loop {
        if !vm.is_phone_mic_desired() {
            wake.notified().await;
            backoff_ms = 500;
            continue;
        }

        let targets = link.resolve_targets(true);
        if targets.is_empty() {
            tokio::select! {
                _ = wake.notified() => { backoff_ms = 500; }
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
            continue;
        }

        let gen_at_start = link.transport_generation();
        let mut connected_once = false;

        for target in targets {
            if !vm.is_phone_mic_desired() || link.transport_generation() != gen_at_start {
                break;
            }
            match connect_ws(&link, &target, "/api/phone-mic/ws").await {
                Ok(ws) => {
                    link.mark_target_result(&target, true);
                    connected_once = true;
                    backoff_ms = 500;
                    run_phone_mic_socket(&link, &vm, ws, gen_at_start).await;
                    break;
                }
                Err(WsConnectError::Http(_, _)) => {}
                Err(WsConnectError::Network(_)) => {
                    link.mark_target_result(&target, false);
                }
            }
        }

        if !vm.is_phone_mic_desired() {
            continue;
        }
        if !connected_once {
            backoff_ms = (backoff_ms * 2).min(4_000);
        }
        tokio::select! {
            _ = wake.notified() => { backoff_ms = 500; }
            _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
        }
    }
}

async fn run_phone_mic_socket(
    link: &Arc<AgentLink>,
    vm: &Arc<VoiceManager>,
    ws: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    expected_gen: u64,
) {
    let (mut sink, mut stream) = ws.split();
    vm.phone_mic_ws_connected.store(true, Ordering::Release);
    vm.phone_mic_config_dirty.store(true, Ordering::Release);

    let wake = vm.phone_mic_wake.clone();
    let out_notify = vm.phone_mic_out_notify.clone();
    let mut ping_interval = tokio::time::interval(WS_PING_INTERVAL);
    ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ping_interval.tick().await;
    let mut last_rx = Instant::now();

    loop {
        if !vm.is_phone_mic_desired() || link.transport_generation() != expected_gen {
            break;
        }

        if vm.phone_mic_config_dirty.swap(false, Ordering::AcqRel) {
            let hz = vm.phone_mic_sample_rate_hz.load(Ordering::Acquire);
            let cfg = json!({ "type": "config", "sampleRateHz": hz }).to_string();
            if sink.send(Message::Text(cfg.into())).await.is_err() {
                break;
            }
        }

        let mut send_failed = false;
        while let Some(pcm) = vm.pop_next_phone_mic_pcm() {
            if sink.send(Message::Binary(pcm.into())).await.is_err() {
                send_failed = true;
                break;
            }
        }
        if send_failed {
            break;
        }

        tokio::select! {
            _ = wake.notified() => {}
            _ = out_notify.notified() => {}
            _ = ping_interval.tick() => {
                if last_rx.elapsed() > WS_DEAD_TIMEOUT {
                    break;
                }
                if sink.send(Message::Ping(Vec::new().into())).await.is_err() {
                    break;
                }
            }
            incoming = stream.next() => {
                match incoming {
                    Some(Ok(Message::Text(_)))
                    | Some(Ok(Message::Binary(_)))
                    | Some(Ok(Message::Ping(_)))
                    | Some(Ok(Message::Pong(_))) => {
                        last_rx = Instant::now();
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                        break;
                    }
                    Some(Ok(_)) => {}
                }
            }
        }
    }

    vm.phone_mic_ws_connected.store(false, Ordering::Release);
    let _ = sink.close().await;
}

enum WsConnectError {
    Network(String),
    Http(u16, String),
}

fn build_ws_request(
    link: &AgentLink,
    target: &EndpointTarget,
    path: &str,
) -> Result<tokio_tungstenite::tungstenite::handshake::client::Request, String> {
    let url = format!("{}{}", target.ws_url, path);
    let mut req = url
        .into_client_request()
        .map_err(|e| format!("bad ws url: {}", e))?;
    let (app_v, dev_id, model, wv) = link.client_headers();
    let h = req.headers_mut();
    let auth_val = HeaderValue::from_str(&format!("Bearer {}", target.token))
        .map_err(|_| "bad auth token".to_string())?;
    h.insert("Authorization", auth_val);
    if let Ok(v) = HeaderValue::from_str(&app_v) {
        h.insert("X-HyperDeck-App", v.clone());
        h.insert("X-PhoneBox-App", v);
    }
    if let Ok(v) = HeaderValue::from_str(&dev_id) {
        h.insert("X-HyperDeck-Device", v.clone());
        h.insert("X-PhoneBox-Device", v);
    }
    if let Ok(v) = HeaderValue::from_str(&model) {
        h.insert("X-HyperDeck-Model", v.clone());
        h.insert("X-PhoneBox-Model", v);
    }
    if let Ok(v) = HeaderValue::from_str(&wv) {
        h.insert("X-HyperDeck-WebView", v.clone());
        h.insert("X-PhoneBox-WebView", v);
    }
    h.insert("X-HyperDeck-Platform", HeaderValue::from_static("android"));
    h.insert("X-PhoneBox-Platform", HeaderValue::from_static("android"));
    Ok(req)
}

async fn connect_ws(
    link: &AgentLink,
    target: &EndpointTarget,
    path: &str,
) -> Result<
    tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    WsConnectError,
> {
    let req = build_ws_request(link, target, path).map_err(WsConnectError::Network)?;
    let tls_cfg = Arc::new(pinned_tls_config(&target.fingerprint));
    let res = tokio::time::timeout(
        WS_CONNECT_TIMEOUT,
        connect_async_tls_with_config(req, None, false, Some(Connector::Rustls(tls_cfg))),
    )
    .await
    .map_err(|_| WsConnectError::Network("ws connect timeout".to_string()))?;

    match res {
        Ok((ws, _)) => Ok(ws),
        Err(WsError::Http(resp)) => Err(WsConnectError::Http(
            resp.status().as_u16(),
            format!("HTTP {}", resp.status()),
        )),
        Err(e) => Err(WsConnectError::Network(format!("ws connect failed: {}", e))),
    }
}

pub fn normalize_start_options(options_json: &str) -> Result<String, String> {
    let trimmed = options_json.trim();
    if trimmed.is_empty() {
        return Ok(json!({ "type": "start" }).to_string());
    }
    let val: Value = serde_json::from_str(trimmed)
        .map_err(|e| format!("Invalid voice start options: {}", e))?;
    let mut obj = val
        .as_object()
        .cloned()
        .ok_or_else(|| "Voice start options must be a JSON object".to_string())?;
    obj.insert("type".to_string(), json!("start"));
    Ok(Value::Object(obj).to_string())
}

pub fn build_stop_command(disposition: &str) -> String {
    let disp = disposition.trim();
    if disp.is_empty() {
        json!({ "type": "stop" }).to_string()
    } else {
        json!({ "type": "stop", "disposition": disp }).to_string()
    }
}

pub fn validate_voice_command(cmd_json: &str) -> Result<(String, Value), String> {
    let trimmed = cmd_json.trim();
    if trimmed.is_empty() {
        return Err("Empty voice command".to_string());
    }
    let val: Value =
        serde_json::from_str(trimmed).map_err(|e| format!("Invalid voice command JSON: {}", e))?;
    let obj = val
        .as_object()
        .ok_or_else(|| "Voice command must be a JSON object".to_string())?;
    let kind = obj
        .get("type")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Voice command missing 'type'".to_string())?
        .to_string();
    Ok((kind, val))
}

pub fn normalize_sample_rate(hz: u32) -> u32 {
    if hz == 0 {
        DEFAULT_SAMPLE_RATE_HZ
    } else {
        hz.clamp(8_000, 48_000)
    }
}

pub fn voice_error_json(msg: &str) -> String {
    json!({
        "type": "voice.error",
        "data": { "error": msg },
    })
    .to_string()
}

fn push_pcm_bounded(queue: &Mutex<VecDeque<Vec<u8>>>, pcm: &[u8], max_frames: usize) {
    let mut q = queue.lock().unwrap();
    while q.len() >= max_frames {
        q.pop_front();
    }
    q.push_back(pcm.to_vec());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::PairedPc;
    use crate::transport::MobileEventSink;

    struct CaptureSink {
        events: Mutex<Vec<String>>,
        audio: Mutex<Vec<Vec<u8>>>,
    }

    impl CaptureSink {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                events: Mutex::new(Vec::new()),
                audio: Mutex::new(Vec::new()),
            })
        }
    }

    impl MobileEventSink for CaptureSink {
        fn on_stream_event(&self, _event: &str, _data: &str) {}
        fn on_bridge_event(&self, _event: &str, _data: &str) {}
        fn on_voice_event(&self, json: &str) {
            self.events.lock().unwrap().push(json.to_string());
        }
        fn on_voice_audio(&self, pcm: &[u8]) {
            self.audio.lock().unwrap().push(pcm.to_vec());
        }
    }

    #[test]
    fn normalizes_start_and_stop_commands() {
        assert_eq!(
            serde_json::from_str::<Value>(&normalize_start_options("").unwrap()).unwrap(),
            json!({ "type": "start" })
        );
        let custom = normalize_start_options(r#"{"mode":"realtime","playbackTarget":"phone"}"#).unwrap();
        let parsed: Value = serde_json::from_str(&custom).unwrap();
        assert_eq!(parsed["type"], "start");
        assert_eq!(parsed["mode"], "realtime");
        assert_eq!(parsed["playbackTarget"], "phone");

        assert!(normalize_start_options("[]").is_err());
        assert!(normalize_start_options("{bad").is_err());

        assert_eq!(
            serde_json::from_str::<Value>(&build_stop_command("")).unwrap(),
            json!({ "type": "stop" })
        );
        assert_eq!(
            serde_json::from_str::<Value>(&build_stop_command("abort")).unwrap(),
            json!({ "type": "stop", "disposition": "abort" })
        );
    }

    #[test]
    fn validates_voice_commands_and_sample_rate() {
        let (kind, val) = validate_voice_command(r#"{"type":"steer","text":"be brief"}"#).unwrap();
        assert_eq!(kind, "steer");
        assert_eq!(val["text"], "be brief");

        assert!(validate_voice_command(r#"{"text":"missing type"}"#).is_err());
        assert!(validate_voice_command("").is_err());

        assert_eq!(normalize_sample_rate(0), 24_000);
        assert_eq!(normalize_sample_rate(4000), 8_000);
        assert_eq!(normalize_sample_rate(24000), 24_000);
        assert_eq!(normalize_sample_rate(96000), 48_000);
    }

    #[test]
    fn bounded_pcm_queue_drops_oldest() {
        let q = Mutex::new(VecDeque::new());
        for i in 0u8..5 {
            push_pcm_bounded(&q, &[i; 4], 3);
        }
        let guard = q.lock().unwrap();
        assert_eq!(guard.len(), 3);
        assert_eq!(guard[0], vec![2; 4]);
        assert_eq!(guard[1], vec![3; 4]);
        assert_eq!(guard[2], vec![4; 4]);
    }

    #[test]
    fn voice_manager_tracks_state_commands_and_pcm_gating() {
        let dir = std::env::temp_dir().join(format!("hd_mobile_voice_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let link = AgentLink::new(
            dir.clone(),
            None,
            None,
            "0.10.4".into(),
            "TestPhone".into(),
            "1".into(),
        );
        let sink = CaptureSink::new();
        link.set_sink(sink.clone());

        // Offline start fails and emits voice.error
        assert!(!link.start_voice("{}"));
        assert_eq!(sink.events.lock().unwrap().len(), 1);
        assert!(sink.events.lock().unwrap()[0].contains("voice.error"));

        // Pair a dummy PC so resolve_targets(true) is non-empty
        link.upsert_paired_pc(
            PairedPc {
                id: "pc-1".into(),
                name: "TestMac".into(),
                hosts: vec!["127.0.0.1".into()],
                preferred_host: None,
                port: 1,
                token: "tok".into(),
                fingerprint: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                    .into(),
                macs: Vec::new(),
            },
            true,
        );

        let vm = link.voice();
        // PCM ignored when not active
        vm.send_voice_pcm(&[1u8; 960]);
        assert!(vm.pop_next_voice_pcm().is_none());

        assert!(vm.start_voice(&link, r#"{"mode":"realtime"}"#));
        assert!(vm.is_voice_desired());
        assert!(vm.has_pending_cmds());

        vm.send_voice_pcm(&[7u8; 960]);
        assert_eq!(vm.pop_next_voice_pcm().unwrap().len(), 960);

        // Inbound status and session lifecycle events update status and voice_desired
        vm.handle_inbound_voice_text(
            &link,
            r#"{"type":"session.started","status":{"state":"listening","muted":false}}"#,
        );
        assert!(vm.last_status_json().contains("listening"));

        assert!(vm.stop_voice("detach"));
        assert!(!vm.is_voice_desired());
        vm.send_voice_pcm(&[9u8; 960]);
        assert!(vm.pop_next_voice_pcm().is_none());

        // An idle snapshot right after `start` went out is the pre-start greeting and is ignored...
        while vm.pop_next_cmd().is_some() {}
        assert!(vm.start_voice(&link, r#"{"mode":"realtime"}"#));
        while vm.pop_next_cmd().is_some() {}
        *vm.start_sent_at.lock().unwrap() = Some(Instant::now());
        sink.events.lock().unwrap().clear();
        vm.handle_inbound_voice_text(&link, r#"{"type":"voice.status","status":{"state":"idle"}}"#);
        assert!(vm.is_voice_desired());
        assert!(!sink.events.lock().unwrap().iter().any(|e| e.contains("session.closed")));

        // ...but once the session is confirmed, an idle status means the server lost it.
        vm.handle_inbound_voice_text(&link, r#"{"type":"session.ready","status":{"state":"listening"}}"#);
        assert!(vm.is_voice_desired());
        vm.handle_inbound_voice_text(&link, r#"{"type":"voice.status","status":{"state":"idle"}}"#);
        assert!(!vm.is_voice_desired());
        assert!(sink.events.lock().unwrap().iter().any(|e| e.contains("session.closed") && e.contains("server-idle")));

        // PhoneMic gating
        vm.send_phone_mic_pcm(&[3u8; 960]);
        assert!(vm.pop_next_phone_mic_pcm().is_none());
        assert!(vm.start_phone_mic(&link, 24_000));
        assert!(vm.is_phone_mic_desired());
        vm.send_phone_mic_pcm(&[4u8; 960]);
        assert_eq!(vm.pop_next_phone_mic_pcm().unwrap().len(), 960);
        assert!(vm.stop_phone_mic());
        assert!(!vm.is_phone_mic_desired());

        // Audio callback forwarding
        link.emit_voice_audio(&[5u8; 960]);
        assert_eq!(sink.audio.lock().unwrap().len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

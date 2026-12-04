use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Notify};

use crate::models::{
    ConnectionSnapshot, MobileConfig, PairedPc, PcSummary, ProxyResponse,
};
use crate::pairing::{
    claim_pair_link, format_url_host, parse_pair_link, pc_id_for, PairClaimResponse,
};
use crate::tls::pinned_tls_config;
use crate::voice::VoiceManager;
use crate::wol;

pub trait MobileEventSink: Send + Sync + 'static {
    fn on_stream_event(&self, event: &str, data: &str);
    fn on_bridge_event(&self, event: &str, data: &str);
    fn on_voice_event(&self, json: &str);
    fn on_voice_audio(&self, pcm: &[u8]);
}

#[derive(Clone)]
pub struct EndpointTarget {
    pub kind: &'static str, // "usb" or "wifi"
    pub pc_id: Option<String>,
    pub base_url: String,
    pub ws_url: String,
    pub token: String,
    pub fingerprint: String,
    pub client: reqwest::Client,
}

struct LinkInner {
    config_path: PathBuf,
    config: MobileConfig,
    usb_active: bool,
    usb_failed_at: Option<Instant>,
    usb_client: Option<(String, reqwest::Client)>,
    lan_clients: HashMap<String, reqwest::Client>,
    last_pair_sync: Option<Instant>,
    app_version: String,
    device_model: String,
    webview_version: String,
}

pub struct AgentLink {
    pub runtime: tokio::runtime::Runtime,
    inner: RwLock<LinkInner>,
    app_paused: AtomicBool,
    transport_gen: AtomicU64,
    stream_wake: Arc<Notify>,
    bridge_wake: Arc<Notify>,
    trackpad_tx: RwLock<Option<mpsc::Sender<Value>>>,
    voice: Arc<VoiceManager>,
    sink: RwLock<Option<Arc<dyn MobileEventSink>>>,
}

impl AgentLink {
    pub fn new(
        data_dir: PathBuf,
        usb_key_override: Option<String>,
        usb_pin_override: Option<String>,
        app_version: String,
        device_model: String,
        webview_version: String,
    ) -> Arc<Self> {
        let config_path = data_dir.join("hyperdeck-mobile.json");
        let mut config = MobileConfig::load_or_create(&config_path);
        let mut changed = false;
        if let Some(k) = usb_key_override.filter(|s| s.len() >= 32) {
            if config.usb_key != k {
                config.usb_key = k;
                changed = true;
            }
        }
        if let Some(p) = usb_pin_override.filter(|s| s.len() == 64) {
            let p_low = p.to_ascii_lowercase();
            if config.usb_pin.as_deref() != Some(p_low.as_str()) {
                config.usb_pin = Some(p_low);
                changed = true;
            }
        }
        if config.active_pc_id.is_none() && !config.pcs.is_empty() {
            config.active_pc_id = Some(config.pcs[0].id.clone());
            changed = true;
        }
        if changed {
            let _ = config.save(&config_path);
        }

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");

        let link = Arc::new(Self {
            runtime,
            inner: RwLock::new(LinkInner {
                config_path,
                config,
                usb_active: false,
                usb_failed_at: None,
                usb_client: None,
                lan_clients: HashMap::new(),
                last_pair_sync: None,
                app_version,
                device_model,
                webview_version,
            }),
            app_paused: AtomicBool::new(false),
            transport_gen: AtomicU64::new(1),
            stream_wake: Arc::new(Notify::new()),
            bridge_wake: Arc::new(Notify::new()),
            trackpad_tx: RwLock::new(None),
            voice: Arc::new(VoiceManager::new()),
            sink: RwLock::new(None),
        });

        let (tp_tx, tp_rx) = mpsc::channel(64);
        *link.trackpad_tx.write().unwrap() = Some(tp_tx);

        let l1 = link.clone();
        link.runtime.spawn(async move {
            crate::stream::run_agent_stream_loop(l1).await;
        });

        let l2 = link.clone();
        link.runtime.spawn(async move {
            crate::stream::run_bridge_stream_loop(l2).await;
        });

        let l3 = link.clone();
        link.runtime.spawn(async move {
            crate::trackpad::run_trackpad_loop(l3, tp_rx).await;
        });

        let l4 = link.clone();
        link.runtime.spawn(async move {
            crate::voice::run_voice_loop(l4).await;
        });

        let l5 = link.clone();
        link.runtime.spawn(async move {
            crate::voice::run_phone_mic_loop(l5).await;
        });

        link
    }

    pub fn set_sink(&self, sink: Arc<dyn MobileEventSink>) {
        *self.sink.write().unwrap() = Some(sink);
    }

    pub fn emit_stream(&self, event: &str, data: &str) {
        if let Some(sink) = self.sink.read().unwrap().as_ref().cloned() {
            sink.on_stream_event(event, data);
        }
    }

    pub fn emit_bridge(&self, event: &str, data: &str) {
        if let Some(sink) = self.sink.read().unwrap().as_ref().cloned() {
            sink.on_bridge_event(event, data);
        }
    }

    pub fn emit_voice_event(&self, json: &str) {
        if let Some(sink) = self.sink.read().unwrap().as_ref().cloned() {
            sink.on_voice_event(json);
        }
    }

    pub fn emit_voice_audio(&self, pcm: &[u8]) {
        if let Some(sink) = self.sink.read().unwrap().as_ref().cloned() {
            sink.on_voice_audio(pcm);
        }
    }

    pub fn voice(&self) -> Arc<VoiceManager> {
        self.voice.clone()
    }

    pub fn start_voice(&self, options_json: &str) -> bool {
        self.voice.start_voice(self, options_json)
    }

    pub fn stop_voice(&self, disposition: &str) -> bool {
        self.voice.stop_voice(disposition)
    }

    pub fn send_voice_command(&self, cmd_json: &str) -> bool {
        self.voice.send_command(self, cmd_json)
    }

    pub fn send_voice_pcm(&self, pcm: &[u8]) {
        self.voice.send_voice_pcm(pcm);
    }

    pub fn start_phone_mic(&self, sample_rate_hz: u32) -> bool {
        self.voice.start_phone_mic(self, sample_rate_hz)
    }

    pub fn stop_phone_mic(&self) -> bool {
        self.voice.stop_phone_mic()
    }

    pub fn send_phone_mic_pcm(&self, pcm: &[u8]) {
        self.voice.send_phone_mic_pcm(pcm);
    }

    pub fn stream_wake(&self) -> Arc<Notify> {
        self.stream_wake.clone()
    }

    pub fn bridge_wake(&self) -> Arc<Notify> {
        self.bridge_wake.clone()
    }

    pub fn transport_generation(&self) -> u64 {
        self.transport_gen.load(Ordering::Acquire)
    }

    pub fn is_paused(&self) -> bool {
        self.app_paused.load(Ordering::Acquire)
    }

    pub fn set_paused(&self, paused: bool) {
        let was = self.app_paused.swap(paused, Ordering::AcqRel);
        if was != paused {
            self.stream_wake.notify_waiters();
            self.voice.notify_all();
        }
    }

    pub fn usb_key(&self) -> String {
        self.inner.read().unwrap().config.usb_key.clone()
    }

    pub fn device_id(&self) -> String {
        self.inner.read().unwrap().config.device_id.clone()
    }

    pub fn client_headers(&self) -> (String, String, String, String) {
        let g = self.inner.read().unwrap();
        (
            g.app_version.clone(),
            g.config.device_id.clone(),
            g.device_model.clone(),
            g.webview_version.clone(),
        )
    }

    pub fn set_usb_pin(&self, pin: &str) {
        let clean = pin.trim().to_ascii_lowercase();
        if clean.len() != 64 || !clean.chars().all(|c| c.is_ascii_hexdigit()) {
            return;
        }
        let mut changed = false;
        {
            let mut g = self.inner.write().unwrap();
            if g.config.usb_pin.as_deref() != Some(clean.as_str()) {
                g.config.usb_pin = Some(clean);
                g.usb_client = None;
                changed = true;
            }
            g.usb_failed_at = None;
            g.last_pair_sync = None;
            let _ = g.config.save(&g.config_path);
        }
        if changed {
            self.transport_gen.fetch_add(1, Ordering::AcqRel);
        }
        self.stream_wake.notify_waiters();
        self.bridge_wake.notify_waiters();
        self.voice.notify_all();
    }

    pub fn set_bridge_prefs(&self, clipboard: Option<bool>, notifications: Option<bool>, all_apps: Option<bool>, allowed_apps: Option<Vec<String>>, phone_media: Option<bool>) {
        {
            let mut g = self.inner.write().unwrap();
            if let Some(v) = clipboard {
                g.config.bridge.clipboard_enabled = v;
            }
            if let Some(v) = notifications {
                g.config.bridge.notifications_enabled = v;
            }
            if let Some(v) = all_apps {
                g.config.bridge.all_apps = v;
            }
            if let Some(v) = allowed_apps {
                g.config.bridge.allowed_apps = v;
            }
            if let Some(v) = phone_media {
                g.config.bridge.phone_media_enabled = v;
            }
            let _ = g.config.save(&g.config_path);
        }
        self.bridge_wake.notify_waiters();
    }

    pub fn bridge_prefs(&self) -> crate::models::BridgePrefs {
        self.inner.read().unwrap().config.bridge.clone()
    }

    pub fn transport_label(&self) -> String {
        let g = self.inner.read().unwrap();
        if g.usb_active {
            "usb".to_string()
        } else if g.config.active_pc_id.is_some() && !g.config.pcs.is_empty() {
            "wifi".to_string()
        } else {
            String::new()
        }
    }

    pub fn connection_snapshot(&self) -> ConnectionSnapshot {
        let g = self.inner.read().unwrap();
        let active_id = g
            .config
            .active_pc_id
            .clone()
            .or_else(|| g.config.pcs.first().map(|p| p.id.clone()));
        let active_pc_name = active_id
            .as_deref()
            .and_then(|id| g.config.pcs.iter().find(|p| p.id == id))
            .map(|p| p.name.clone());
        let pcs = g
            .config
            .pcs
            .iter()
            .map(|p| PcSummary {
                id: p.id.clone(),
                name: p.name.clone(),
                active: Some(p.id.as_str()) == active_id.as_deref(),
                hosts: p.hosts.clone(),
                port: p.port,
            })
            .collect();
        ConnectionSnapshot {
            transport: if g.usb_active {
                "usb".to_string()
            } else if active_pc_name.is_some() {
                "wifi".to_string()
            } else {
                "none".to_string()
            },
            usb_connected: g.usb_active,
            active_pc_id: active_id,
            active_pc_name,
            pcs,
        }
    }

    pub fn pcs_for_panel_json(&self) -> String {
        let snap = self.connection_snapshot();
        let arr: Vec<Value> = snap
            .pcs
            .into_iter()
            .map(|p| serde_json::json!({ "id": p.id, "name": p.name, "active": p.active }))
            .collect();
        serde_json::to_string(&arr).unwrap_or_else(|_| "[]".to_string())
    }

    pub fn select_pc(&self, id: &str) -> bool {
        let ok = {
            let mut g = self.inner.write().unwrap();
            if g.config.pcs.iter().any(|p| p.id == id) {
                g.config.active_pc_id = Some(id.to_string());
                let _ = g.config.save(&g.config_path);
                true
            } else {
                false
            }
        };
        if ok {
            self.transport_gen.fetch_add(1, Ordering::AcqRel);
            self.stream_wake.notify_waiters();
            self.bridge_wake.notify_waiters();
            self.voice.notify_all();
        }
        ok
    }

    pub fn forget_pc(&self, id: &str) -> bool {
        let ok = {
            let mut g = self.inner.write().unwrap();
            let before = g.config.pcs.len();
            g.config.pcs.retain(|p| p.id != id);
            if g.config.pcs.len() != before {
                if g.config.active_pc_id.as_deref() == Some(id) {
                    g.config.active_pc_id = g.config.pcs.first().map(|p| p.id.clone());
                }
                let _ = g.config.save(&g.config_path);
                true
            } else {
                false
            }
        };
        if ok {
            self.transport_gen.fetch_add(1, Ordering::AcqRel);
            self.stream_wake.notify_waiters();
            self.bridge_wake.notify_waiters();
            self.voice.notify_all();
        }
        ok
    }

    pub fn upsert_paired_pc(&self, pc: PairedPc, make_active: bool) {
        let should_reconnect = {
            let mut g = self.inner.write().unwrap();
            if let Some(existing) = g
                .config
                .pcs
                .iter_mut()
                .find(|x| x.fingerprint.eq_ignore_ascii_case(&pc.fingerprint) || x.id == pc.id)
            {
                let old_id = existing.id.clone();
                *existing = pc.clone();
                if make_active || g.config.active_pc_id.as_deref() == Some(old_id.as_str()) {
                    g.config.active_pc_id = Some(pc.id.clone());
                }
            } else {
                if make_active || g.config.active_pc_id.is_none() {
                    g.config.active_pc_id = Some(pc.id.clone());
                }
                g.config.pcs.push(pc);
            }
            let _ = g.config.save(&g.config_path);
            make_active || !g.usb_active
        };
        if should_reconnect {
            self.transport_gen.fetch_add(1, Ordering::AcqRel);
            self.stream_wake.notify_waiters();
            self.bridge_wake.notify_waiters();
            self.voice.notify_all();
        }
    }

    pub fn can_wake(&self) -> bool {
        let g = self.inner.read().unwrap();
        let active_id = g
            .config
            .active_pc_id
            .as_deref()
            .or_else(|| g.config.pcs.first().map(|p| p.id.as_str()));
        active_id
            .and_then(|id| g.config.pcs.iter().find(|p| p.id == id))
            .is_some_and(|pc| pc.macs.iter().any(|m| wol::parse_mac(m).is_some()))
    }

    pub fn wake_pc(&self, id: &str) -> bool {
        let pc = {
            let g = self.inner.read().unwrap();
            g.config
                .pcs
                .iter()
                .find(|p| p.id == id)
                .cloned()
                .or_else(|| {
                    g.config
                        .active_pc_id
                        .as_deref()
                        .and_then(|aid| g.config.pcs.iter().find(|p| p.id == aid))
                        .cloned()
                })
        };
        let Some(pc) = pc else {
            return false;
        };
        wol::send_wake_burst(&pc.macs, &pc.hosts)
    }

    pub fn send_trackpad(&self, msg: Value) {
        if let Some(tx) = self.trackpad_tx.read().unwrap().as_ref() {
            let _ = tx.try_send(msg);
        }
    }

    pub fn pair_from_link_blocking(&self, raw_link: &str) -> Result<PairedPc, String> {
        let parsed = parse_pair_link(raw_link)?;
        let model = self.inner.read().unwrap().device_model.clone();
        let pc = self.runtime.block_on(claim_pair_link(&parsed, &model))?;
        self.upsert_paired_pc(pc.clone(), true);
        Ok(pc)
    }

    pub fn pair_manual_blocking(
        &self,
        host: &str,
        port: u16,
        fingerprint: &str,
        code: &str,
    ) -> Result<PairedPc, String> {
        let link = crate::pairing::PairLinkData {
            pc: host.to_string(),
            fingerprint: fingerprint.trim().to_ascii_lowercase(),
            port,
            hosts: vec![host.trim().to_string()],
            code: code.trim().to_string(),
        };
        let model = self.inner.read().unwrap().device_model.clone();
        let pc = self.runtime.block_on(claim_pair_link(&link, &model))?;
        self.upsert_paired_pc(pc.clone(), true);
        Ok(pc)
    }

    pub fn resolve_targets(&self, include_usb: bool) -> Vec<EndpointTarget> {
        let mut g = self.inner.write().unwrap();
        let mut out = Vec::new();
        let usb_recently_failed = g
            .usb_failed_at
            .is_some_and(|t| t.elapsed() < Duration::from_secs(3));
        if include_usb && (!usb_recently_failed || g.usb_active) {
            if let Some(pin) = g.config.usb_pin.clone().filter(|p| p.len() == 64) {
                let client = match g.usb_client.as_ref() {
                    Some((cached_pin, c)) if cached_pin == &pin => Some(c.clone()),
                    _ => build_pinned_client(&pin).ok().inspect(|c| {
                        g.usb_client = Some((pin.clone(), c.clone()));
                    }),
                };
                if let Some(client) = client {
                    out.push(EndpointTarget {
                        kind: "usb",
                        pc_id: None,
                        base_url: "https://127.0.0.1:8765".to_string(),
                        ws_url: "wss://127.0.0.1:8765".to_string(),
                        token: g.config.usb_key.clone(),
                        fingerprint: pin,
                        client,
                    });
                }
            }
        }

        let active_pc = g
            .config
            .active_pc_id
            .as_deref()
            .and_then(|id| g.config.pcs.iter().find(|p| p.id == id))
            .or_else(|| g.config.pcs.first())
            .cloned();

        if let Some(pc) = active_pc {
            let fp = pc.fingerprint.to_ascii_lowercase();
            let client = if let Some(c) = g.lan_clients.get(&fp) {
                Some(c.clone())
            } else if let Ok(c) = build_pinned_client(&fp) {
                g.lan_clients.insert(fp.clone(), c.clone());
                Some(c)
            } else {
                None
            };
            if let Some(client) = client {
                for host in pc.ordered_hosts() {
                    let h = format_url_host(&host);
                    out.push(EndpointTarget {
                        kind: "wifi",
                        pc_id: Some(pc.id.clone()),
                        base_url: format!("https://{}:{}", h, pc.port),
                        ws_url: format!("wss://{}:{}", h, pc.port),
                        token: pc.token.clone(),
                        fingerprint: fp.clone(),
                        client: client.clone(),
                    });
                }
            }
        }

        out
    }

    pub fn mark_target_result(&self, target: &EndpointTarget, ok: bool) {
        let mut g = self.inner.write().unwrap();
        if target.kind == "usb" {
            if ok {
                g.usb_active = true;
                g.usb_failed_at = None;
            } else {
                g.usb_active = false;
                g.usb_failed_at = Some(Instant::now());
            }
        } else if ok {
            g.usb_active = false;
            if let Some(ref pc_id) = target.pc_id {
                if let Some(host_port) = target.base_url.strip_prefix("https://") {
                    let host = host_port
                        .rsplit_once(':')
                        .map(|(h, _)| h.trim_matches(&['[', ']'][..]))
                        .unwrap_or(host_port);
                    if let Some(pc) = g.config.pcs.iter_mut().find(|p| &p.id == pc_id) {
                        if pc.preferred_host.as_deref() != Some(host) {
                            pc.preferred_host = Some(host.to_string());
                            let _ = g.config.save(&g.config_path);
                        }
                    }
                }
            }
        }
    }

    pub fn sync_pair_over_usb_async(self: &Arc<Self>, target: EndpointTarget) {
        let should = {
            let mut g = self.inner.write().unwrap();
            if g.last_pair_sync
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(60))
            {
                g.last_pair_sync = Some(Instant::now());
                true
            } else {
                false
            }
        };
        if !should {
            return;
        }
        let me = self.clone();
        self.runtime.spawn(async move {
            let (app_v, dev_id, model, wv) = me.client_headers();
            if let Some(pc) = fetch_pair_info_over_usb(&target, &app_v, &dev_id, &model, &wv).await
            {
                me.upsert_paired_pc(pc, false);
            }
        });
    }

    pub fn proxy_http_blocking(
        self: &Arc<Self>,
        method: &str,
        raw_path_query: &str,
        headers: &HashMap<String, String>,
        body: Vec<u8>,
    ) -> ProxyResponse {
        self.runtime
            .block_on(self.proxy_http(method, raw_path_query, headers, body))
    }

    pub async fn proxy_http(
        self: &Arc<Self>,
        method: &str,
        raw_path_query: &str,
        headers: &HashMap<String, String>,
        body: Vec<u8>,
    ) -> ProxyResponse {
        let Some(agent_pq) = raw_path_query.strip_prefix("/agent") else {
            return ProxyResponse {
                status: 404,
                content_type: "application/json".to_string(),
                headers: Vec::new(),
                body: br#"{"error":"not found"}"#.to_vec(),
            };
        };
        let path_only = agent_pq.split('?').next().unwrap_or(agent_pq);
        if path_only.contains("..") || path_only.contains("//") {
            return ProxyResponse {
                status: 403,
                content_type: "application/json".to_string(),
                headers: Vec::new(),
                body: br#"{"error":"forbidden"}"#.to_vec(),
            };
        }

        let has_panel_hdr = headers.iter().any(|(k, v)| {
            (k.eq_ignore_ascii_case("x-phonebox-panel")
                || k.eq_ignore_ascii_case("x-hyperdeck-panel"))
                && v.trim() == "1"
        });
        let is_get_media = method.eq_ignore_ascii_case("GET") && is_allowed_panel_image_path(path_only);
        if !has_panel_hdr && !is_get_media {
            return ProxyResponse {
                status: 403,
                content_type: "application/json".to_string(),
                headers: Vec::new(),
                body: br#"{"error":"panel header required"}"#.to_vec(),
            };
        }

        let timeout_ms: u64 = headers
            .iter()
            .find(|(k, _)| {
                k.eq_ignore_ascii_case("x-phonebox-timeout")
                    || k.eq_ignore_ascii_case("x-hyperdeck-timeout")
            })
            .and_then(|(_, v)| v.trim().parse::<u64>().ok())
            .map(|ms| ms.clamp(1000, 35_000))
            .unwrap_or(5000);

        let targets = self.resolve_targets(true);
        if targets.is_empty() {
            return ProxyResponse {
                status: 503,
                content_type: "application/json".to_string(),
                headers: Vec::new(),
                body: br#"{"error":"offline"}"#.to_vec(),
            };
        }

        let (app_v, dev_id, model, wv) = self.client_headers();
        let req_method = reqwest::Method::from_bytes(method.as_bytes()).unwrap_or(reqwest::Method::GET);

        for target in &targets {
            let url = format!("{}{}", target.base_url, agent_pq);
            let mut rb = target
                .client
                .request(req_method.clone(), &url)
                .timeout(Duration::from_millis(timeout_ms))
                .header("Authorization", format!("Bearer {}", target.token))
                .header("X-HyperDeck-App", &app_v)
                .header("X-PhoneBox-App", &app_v)
                .header("X-HyperDeck-Device", &dev_id)
                .header("X-PhoneBox-Device", &dev_id)
                .header("X-HyperDeck-Model", &model)
                .header("X-PhoneBox-Model", &model)
                .header("X-HyperDeck-WebView", &wv)
                .header("X-PhoneBox-WebView", &wv)
                .header("X-HyperDeck-Platform", "android")
                .header("X-PhoneBox-Platform", "android");

            if let Some(ct) = headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
                .map(|(_, v)| v.as_str())
            {
                rb = rb.header("Content-Type", ct);
            }
            if !body.is_empty() {
                rb = rb.body(body.clone());
            }

            match rb.send().await {
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    let ct = resp
                        .headers()
                        .get(reqwest::header::CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("application/octet-stream")
                        .to_string();
                    let mut resp_headers = Vec::new();
                    for (hk, hv) in resp.headers() {
                        let name = hk.as_str();
                        if name.eq_ignore_ascii_case("transfer-encoding")
                            || name.eq_ignore_ascii_case("content-encoding")
                            || name.eq_ignore_ascii_case("content-length")
                        {
                            continue;
                        }
                        if let Ok(val) = hv.to_str() {
                            resp_headers.push((name.to_string(), val.to_string()));
                        }
                    }
                    match resp.bytes().await {
                        Ok(bytes) => {
                            self.mark_target_result(target, true);
                            if target.kind == "usb" {
                                self.sync_pair_over_usb_async(target.clone());
                            }
                            return ProxyResponse {
                                status,
                                content_type: ct,
                                headers: resp_headers,
                                body: bytes.to_vec(),
                            };
                        }
                        Err(_) => {
                            self.mark_target_result(target, false);
                        }
                    }
                }
                Err(_) => {
                    self.mark_target_result(target, false);
                }
            }
        }

        ProxyResponse {
            status: 503,
            content_type: "application/json".to_string(),
            headers: Vec::new(),
            body: br#"{"error":"offline"}"#.to_vec(),
        }
    }

    pub async fn post_bridge_json(&self, path: &str, payload: &Value) -> Result<(), String> {
        let targets = self.resolve_targets(true);
        if targets.is_empty() {
            return Err("No paired or USB computer".to_string());
        }
        let (app_v, dev_id, model, wv) = self.client_headers();
        let mut last_err = String::from("Unreachable");
        for target in &targets {
            let url = format!("{}{}", target.base_url, path);
            let res = target
                .client
                .post(&url)
                .timeout(Duration::from_secs(6))
                .header("Authorization", format!("Bearer {}", target.token))
                .header("X-HyperDeck-App", &app_v)
                .header("X-PhoneBox-App", &app_v)
                .header("X-HyperDeck-Device", &dev_id)
                .header("X-PhoneBox-Device", &dev_id)
                .header("X-HyperDeck-Model", &model)
                .header("X-PhoneBox-Model", &model)
                .header("X-HyperDeck-WebView", &wv)
                .header("X-PhoneBox-WebView", &wv)
                .header("X-HyperDeck-Platform", "android")
                .header("X-PhoneBox-Platform", "android")
                .json(payload)
                .send()
                .await;
            match res {
                Ok(r) if r.status().is_success() => {
                    self.mark_target_result(target, true);
                    return Ok(());
                }
                Ok(r) => {
                    last_err = format!("HTTP {}", r.status());
                    if r.status().as_u16() == 403 || r.status().as_u16() == 400 {
                        return Err(last_err);
                    }
                }
                Err(e) => {
                    self.mark_target_result(target, false);
                    last_err = e.to_string();
                }
            }
        }
        Err(last_err)
    }
}

fn build_pinned_client(fp: &str) -> Result<reqwest::Client, reqwest::Error> {
    let tls_cfg = pinned_tls_config(fp);
    reqwest::Client::builder()
        .use_preconfigured_tls(tls_cfg)
        .connect_timeout(Duration::from_millis(800))
        .build()
}

async fn fetch_pair_info_over_usb(
    target: &EndpointTarget,
    app_v: &str,
    dev_id: &str,
    model: &str,
    wv: &str,
) -> Option<PairedPc> {
    let url = format!("{}/api/pair", target.base_url);
    let resp = target
        .client
        .get(&url)
        .timeout(Duration::from_secs(4))
        .header("Authorization", format!("Bearer {}", target.token))
        .header("X-HyperDeck-App", app_v)
        .header("X-PhoneBox-App", app_v)
        .header("X-HyperDeck-Device", dev_id)
        .header("X-PhoneBox-Device", dev_id)
        .header("X-HyperDeck-Model", model)
        .header("X-PhoneBox-Model", model)
        .header("X-HyperDeck-WebView", wv)
        .header("X-PhoneBox-WebView", wv)
        .header("X-HyperDeck-Platform", "android")
        .header("X-PhoneBox-Platform", "android")
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let claim: PairClaimResponse = resp.json().await.ok()?;
    if !claim.enabled {
        return None;
    }
    let token = claim.token.filter(|t| !t.is_empty())?;
    let fp = claim.fingerprint?.to_ascii_lowercase();
    let name = claim.pc.unwrap_or_else(|| "Computer".to_string());
    Some(PairedPc {
        id: pc_id_for(&fp, &name),
        name,
        hosts: claim.hosts,
        preferred_host: None,
        port: claim.port.unwrap_or(8766),
        token,
        fingerprint: fp,
        macs: claim.macs,
    })
}

pub fn is_allowed_panel_image_path(path: &str) -> bool {
    path == "/api/art"
        || path == "/api/wallpaper"
        || path == "/api/avatar/background"
        || path == "/api/shortcuts/icon"
        || path == "/api/apps/icon"
        || path == "/api/controls/radio-logo"
        || path == "/api/steam/cover"
        || path == "/api/steam/avatar"
        || path == "/api/discord/img"
        || path.starts_with("/api/photos/")
}

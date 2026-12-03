use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use hyperdeck_core::config::ConfigStore;
use hyperdeck_core::paths::now_unix_ms;
use hyperdeck_core::push::PushStore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, VecDeque};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, Notify};
use tokio::task::JoinHandle;

#[cfg(target_os = "macos")]
use hyperdeck_macos::pcm_out::{
    extract_wav_pcm_data, synthesize_macos_say_pcm24k, MacPcmPlayer,
};

use crate::openclaw::OpenClawClient;

const PCM_24K_BYTES_PER_SEC: usize = 48_000;
const CHUNK_20MS_BYTES: usize = 960;
const MAX_UPLINK_QUEUE_FRAMES: usize = 64;
const MAX_VOICE_TURNS: usize = 60;
const THINKING_TIMEOUT_SECS: u64 = 20;
const CONSULT_TIMEOUT_SECS: u64 = 120;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VoiceTurnEntry {
    pub id: String,
    pub role: String, // "user" | "assistant" | "tool" | "system"
    pub text: String,
    pub timestamp: i64,
    #[serde(default)]
    pub streaming: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
}

#[derive(Debug, Clone)]
pub enum VoiceWsOut {
    Json(String),
    AudioPcm24k(Vec<u8>),
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct VoiceStartOptions {
    pub mode: Option<String>,
    pub session_key: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub voice: Option<String>,
    pub language: Option<String>,
    pub playback_target: Option<String>,
}

struct ActiveSession {
    session_id: String,
    relay_session_id: Option<String>,
    gateway_session: bool,
    mode: String,
    session_key: String,
    provider: Option<String>,
    model: Option<String>,
    voice: Option<String>,
    input_sample_rate_hz: u32,
    output_sample_rate_hz: u32,
    active_turn_id: Option<String>,
    active_chat_run_id: Option<String>,
    playback_target: String,
    uplink_tx: Option<mpsc::Sender<Vec<u8>>>,
    cancel_notify: Arc<Notify>,
    event_task: Option<JoinHandle<()>>,
    uplink_task: Option<JoinHandle<()>>,
}

struct VoiceInner {
    state: String, // "idle" | "connecting" | "listening" | "thinking" | "speaking" | "error"
    working: bool,
    thinking_epoch: u64,
    last_error: Option<String>,
    muted: bool,
    mic_level: f32,
    output_level: f32,
    playback_target: String,
    active: Option<ActiveSession>,
    turns: Vec<VoiceTurnEntry>,
    #[cfg(target_os = "macos")]
    mac_player: Option<Arc<MacPcmPlayer>>,
}

pub struct OpenClawVoiceEngine {
    config: ConfigStore,
    openclaw: Arc<OpenClawClient>,
    push: PushStore,
    inner: Arc<Mutex<VoiceInner>>,
    tool_calls: Mutex<HashMap<String, Arc<Notify>>>,
    ws_tx: broadcast::Sender<VoiceWsOut>,
    speech_cancel: Arc<AtomicBool>,
    last_barge_in_ms: AtomicI64,
}

impl OpenClawVoiceEngine {
    pub fn new(config: ConfigStore, openclaw: Arc<OpenClawClient>, push: PushStore) -> Arc<Self> {
        let initial_target = config.get().open_claw.voice.playback_target.clone();
        let (ws_tx, _) = broadcast::channel(512);
        Arc::new(Self {
            config,
            openclaw,
            push,
            inner: Arc::new(Mutex::new(VoiceInner {
                state: "idle".to_string(),
                working: false,
                thinking_epoch: 0,
                last_error: None,
                muted: false,
                mic_level: 0.0,
                output_level: 0.0,
                playback_target: initial_target,
                active: None,
                turns: Vec::new(),
                #[cfg(target_os = "macos")]
                mac_player: None,
            })),
            tool_calls: Mutex::new(HashMap::new()),
            ws_tx,
            speech_cancel: Arc::new(AtomicBool::new(false)),
            last_barge_in_ms: AtomicI64::new(0),
        })
    }

    pub fn subscribe_ws(&self) -> broadcast::Receiver<VoiceWsOut> {
        self.ws_tx.subscribe()
    }

    pub fn status(&self) -> Value {
        let cfg = self.config.get().open_claw;
        let g = self.inner.lock().unwrap();
        let sess = g.active.as_ref().map(|a| {
            json!({
                "sessionId": a.session_id,
                "relaySessionId": a.relay_session_id,
                "gatewaySession": a.gateway_session,
                "mode": a.mode,
                "sessionKey": a.session_key,
                "provider": a.provider,
                "model": a.model,
                "voice": a.voice,
                "inputSampleRateHz": a.input_sample_rate_hz,
                "outputSampleRateHz": a.output_sample_rate_hz,
                "activeTurnId": a.active_turn_id,
                "playbackTarget": a.playback_target,
            })
        });
        json!({
            "enabled": cfg.enabled && cfg.voice.enabled,
            "connected": self.openclaw.is_connected(),
            "state": g.state,
            "working": g.working,
            "lastError": g.last_error,
            "muted": g.muted,
            "micLevel": g.mic_level,
            "outputLevel": g.output_level,
            "playbackTarget": g.playback_target,
            "configuredMode": cfg.voice.mode,
            "vadBargeIn": cfg.voice.vad_barge_in,
            "interruptOnSpeech": cfg.voice.interrupt_on_speech,
            "silenceTimeoutMs": cfg.voice.silence_timeout_ms,
            "session": sess,
            "turns": g.turns,
        })
    }

    pub fn set_muted(&self, muted: bool) -> Value {
        let mut g = self.inner.lock().unwrap();
        g.muted = muted;
        #[cfg(target_os = "macos")]
        if let Some(ref p) = g.mac_player {
            p.set_muted(muted);
        }
        drop(g);
        self.broadcast_state_event("voice.muted", Some(json!({ "muted": muted })));
        self.status()
    }

    pub fn set_playback_target(&self, target: &str) -> Result<Value, String> {
        let norm = match target.trim().to_ascii_lowercase().as_str() {
            "phone" | "mac" | "both" => target.trim().to_ascii_lowercase(),
            _ => return Err("playbackTarget must be 'phone', 'mac', or 'both'".to_string()),
        };
        {
            let mut g = self.inner.lock().unwrap();
            g.playback_target = norm.clone();
            if let Some(ref mut a) = g.active {
                a.playback_target = norm.clone();
            }
            #[cfg(target_os = "macos")]
            if norm == "phone" {
                if let Some(p) = g.mac_player.take() {
                    p.stop();
                }
            }
        }
        self.broadcast_state_event("voice.target", Some(json!({ "playbackTarget": norm })));
        Ok(self.status())
    }

    pub async fn start_session(self: &Arc<Self>, opts: VoiceStartOptions) -> Result<Value, String> {
        let cfg = self.config.get().open_claw;
        if !cfg.enabled || !cfg.voice.enabled {
            return Err("OpenClaw voice is turned off in Settings".to_string());
        }
        self.stop_session_inner(Some("detach"), false).await.ok();

        let requested_mode = opts
            .mode
            .as_deref()
            .map(str::trim)
            .filter(|s| matches!(*s, "realtime" | "stt-tts" | "transcription" | "auto"))
            .unwrap_or(cfg.voice.mode.as_str())
            .to_string();
        let mode = if requested_mode == "auto" {
            self.resolve_auto_voice_mode().await
        } else {
            requested_mode
        };
        let session_key = opts
            .session_key
            .as_deref()
            .or(cfg.default_session_key.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("agent:main:main")
            .to_string();
        let provider = opts
            .provider
            .as_deref()
            .or(cfg.voice.provider.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let model = opts
            .model
            .as_deref()
            .or(cfg.voice.model.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let voice = opts
            .voice
            .as_deref()
            .or(cfg.voice.speaker_voice.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let language = opts
            .language
            .as_deref()
            .or(cfg.voice.language.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let playback_target = opts
            .playback_target
            .as_deref()
            .map(str::trim)
            .filter(|s| matches!(*s, "phone" | "mac" | "both"))
            .unwrap_or(cfg.voice.playback_target.as_str())
            .to_string();

        {
            let mut g = self.inner.lock().unwrap();
            g.state = "connecting".to_string();
            g.last_error = None;
            g.playback_target = playback_target.clone();
        }
        self.broadcast_state_event("voice.state", None);

        if mode == "stt-tts" {
            // Optionally establish Gateway transcription relay if connected & supported; never fail turn-based mode if relay unavailable.
            let mut relay_id: Option<String> = None;
            let mut gw_sid = format!("stt-tts-{}", uuid::Uuid::new_v4());
            let mut used_gateway = false;
            if self.openclaw.is_connected() {
                if let Ok(res) = self
                    .create_gateway_talk_session(
                        "transcription",
                        "none",
                        &session_key,
                        provider.as_deref(),
                        model.as_deref(),
                        voice.as_deref(),
                        language.as_deref(),
                        cfg.voice.silence_timeout_ms,
                    )
                    .await
                {
                    if let Some(sid) = res.get("sessionId").and_then(|v| v.as_str()) {
                        gw_sid = sid.to_string();
                        relay_id = res
                            .get("relaySessionId")
                            .and_then(|v| v.as_str())
                            .map(str::to_string);
                        used_gateway = true;
                    }
                }
            }

            let cancel_notify = Arc::new(Notify::new());
            let (uplink_tx, uplink_task) = if used_gateway {
                let (tx, rx) = mpsc::channel::<Vec<u8>>(MAX_UPLINK_QUEUE_FRAMES);
                let task = self.spawn_uplink_pump(gw_sid.clone(), rx, cancel_notify.clone());
                (Some(tx), Some(task))
            } else {
                (None, None)
            };
            let event_task = if used_gateway {
                Some(self.spawn_talk_event_pump(
                    gw_sid.clone(),
                    relay_id.clone(),
                    24_000,
                    cancel_notify.clone(),
                    true,
                ))
            } else {
                None
            };

            let mut g = self.inner.lock().unwrap();
            g.state = "listening".to_string();
            g.active = Some(ActiveSession {
                session_id: gw_sid,
                relay_session_id: relay_id,
                gateway_session: used_gateway,
                mode: "stt-tts".to_string(),
                session_key,
                provider,
                model,
                voice,
                input_sample_rate_hz: 24_000,
                output_sample_rate_hz: 24_000,
                active_turn_id: None,
                active_chat_run_id: None,
                playback_target,
                uplink_tx,
                cancel_notify,
                event_task,
                uplink_task,
            });
            drop(g);
            self.broadcast_state_event("session.started", None);
            return Ok(self.status());
        }

        // Realtime or pure transcription via Gateway relay
        let brain = if mode == "transcription" {
            "none"
        } else {
            "agent-consult"
        };
        let created = match self
            .create_gateway_talk_session(
                &mode,
                brain,
                &session_key,
                provider.as_deref(),
                model.as_deref(),
                voice.as_deref(),
                language.as_deref(),
                cfg.voice.silence_timeout_ms,
            )
            .await
        {
            Ok(v) => v,
            Err(err) => {
                let mut g = self.inner.lock().unwrap();
                g.state = "error".to_string();
                g.last_error = Some(err.clone());
                drop(g);
                self.broadcast_state_event("voice.error", Some(json!({ "error": err })));
                return Err(err);
            }
        };

        let session_id = created
            .get("sessionId")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "Gateway talk.session.create missing sessionId".to_string())?
            .to_string();
        let relay_session_id = created
            .get("relaySessionId")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let audio_info = created.get("audio").and_then(|v| v.as_object());
        let input_hz = audio_info
            .and_then(|a| a.get("inputSampleRateHz"))
            .and_then(|v| v.as_u64())
            .unwrap_or(24_000) as u32;
        let output_hz = audio_info
            .and_then(|a| a.get("outputSampleRateHz"))
            .and_then(|v| v.as_u64())
            .unwrap_or(24_000) as u32;
        let resolved_provider = created
            .get("provider")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .or(provider);
        let resolved_model = created
            .get("model")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .or(model);
        let resolved_voice = created
            .get("voice")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .or(voice);

        let cancel_notify = Arc::new(Notify::new());
        let (tx, rx) = mpsc::channel::<Vec<u8>>(MAX_UPLINK_QUEUE_FRAMES);
        let uplink_task = self.spawn_uplink_pump(session_id.clone(), rx, cancel_notify.clone());
        let event_task = self.spawn_talk_event_pump(
            session_id.clone(),
            relay_session_id.clone(),
            output_hz,
            cancel_notify.clone(),
            false,
        );

        {
            let mut g = self.inner.lock().unwrap();
            g.state = "listening".to_string();
            g.last_error = None;
            g.active = Some(ActiveSession {
                session_id,
                relay_session_id,
                gateway_session: true,
                mode,
                session_key,
                provider: resolved_provider,
                model: resolved_model,
                voice: resolved_voice,
                input_sample_rate_hz: input_hz,
                output_sample_rate_hz: output_hz,
                active_turn_id: None,
                active_chat_run_id: None,
                playback_target,
                uplink_tx: Some(tx),
                cancel_notify,
                event_task: Some(event_task),
                uplink_task: Some(uplink_task),
            });
        }
        self.broadcast_state_event("session.started", None);
        Ok(self.status())
    }

    async fn resolve_auto_voice_mode(&self) -> String {
        if !self.openclaw.is_connected() {
            return "stt-tts".to_string();
        }
        let Ok(cat) = self.openclaw.talk_catalog(false).await else {
            return "stt-tts".to_string();
        };
        let modes_has_rt = cat
            .get("modes")
            .and_then(|v| v.as_array())
            .is_some_and(|arr| arr.iter().any(|m| m.as_str() == Some("realtime")));
        if !modes_has_rt {
            return "stt-tts".to_string();
        }
        if let Some(rt) = cat.get("realtime").and_then(|v| v.as_object()) {
            let ready = rt.get("ready").and_then(|v| v.as_bool()) == Some(true);
            let active_prov = rt
                .get("activeProvider")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.trim().is_empty());
            let any_configured = rt
                .get("providers")
                .and_then(|v| v.as_array())
                .is_some_and(|arr| {
                    arr.iter()
                        .any(|p| p.get("configured").and_then(|v| v.as_bool()) == Some(true))
                });
            if ready || active_prov || any_configured {
                "realtime".to_string()
            } else {
                "stt-tts".to_string()
            }
        } else {
            "realtime".to_string()
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn create_gateway_talk_session(
        &self,
        mode: &str,
        brain: &str,
        session_key: &str,
        provider: Option<&str>,
        model: Option<&str>,
        voice: Option<&str>,
        language: Option<&str>,
        silence_ms: i32,
    ) -> Result<Value, String> {
        let mut params = Map::new();
        params.insert("mode".to_string(), json!(mode));
        params.insert("transport".to_string(), json!("gateway-relay"));
        params.insert("brain".to_string(), json!(brain));
        if !session_key.trim().is_empty() {
            params.insert("sessionKey".to_string(), json!(session_key.trim()));
        }
        if let Some(p) = provider.filter(|s| !s.is_empty()) {
            params.insert("provider".to_string(), json!(p));
        }
        if let Some(m) = model.filter(|s| !s.is_empty()) {
            params.insert("model".to_string(), json!(m));
        }
        if let Some(v) = voice.filter(|s| !s.is_empty()) {
            params.insert("voice".to_string(), json!(v));
        }
        if let Some(lang) = language
            .map(str::trim)
            .filter(|s| s.len() == 2 && s.bytes().all(|b| b.is_ascii_lowercase()))
        {
            params.insert("language".to_string(), json!(lang));
        }
        if silence_ms > 0 {
            params.insert(
                "silenceDurationMs".to_string(),
                json!(silence_ms.clamp(200, 10_000)),
            );
        }
        self.openclaw
            .rpc("talk.session.create", Value::Object(params), Duration::from_secs(12))
            .await
    }

    fn spawn_uplink_pump(
        self: &Arc<Self>,
        session_id: String,
        mut rx: mpsc::Receiver<Vec<u8>>,
        cancel: Arc<Notify>,
    ) -> JoinHandle<()> {
        let oc = Arc::clone(&self.openclaw);
        tokio::spawn(async move {
            let mut in_flight_started: Option<std::time::Instant> = None;
            let mut sent_bytes_window = 0usize;
            loop {
                tokio::select! {
                    _ = cancel.notified() => break,
                    maybe_chunk = rx.recv() => {
                        let Some(mut pcm) = maybe_chunk else { break };
                        // Coalesce queued frames up to ~100ms to reduce RPC frame overhead
                        while pcm.len() < CHUNK_20MS_BYTES * 5 {
                            match rx.try_recv() {
                                Ok(more) => pcm.extend_from_slice(&more),
                                Err(_) => break,
                            }
                        }
                        if pcm.is_empty() {
                            continue;
                        }
                        let now_inst = std::time::Instant::now();
                        if let Some(start) = in_flight_started {
                            if start.elapsed() > Duration::from_secs(1) {
                                in_flight_started = Some(now_inst);
                                sent_bytes_window = 0;
                            }
                        } else {
                            in_flight_started = Some(now_inst);
                        }
                        if sent_bytes_window > PCM_24K_BYTES_PER_SEC * 2 {
                            // Backpressure guard against Gateway 3s audio limit
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                        sent_bytes_window += pcm.len();
                        let b64 = B64.encode(&pcm);
                        if let Err(e) = oc
                            .rpc(
                                "talk.session.appendAudio",
                                json!({
                                    "sessionId": session_id,
                                    "audioBase64": b64,
                                    "timestamp": now_unix_ms(),
                                }),
                                Duration::from_secs(5),
                            )
                            .await
                        {
                            tracing::debug!("talk.session.appendAudio failed: {}", e);
                            if e.contains("not found") || e.contains("closed") {
                                break;
                            }
                        }
                    }
                }
            }
        })
    }

    fn spawn_talk_event_pump(
        self: &Arc<Self>,
        session_id: String,
        relay_session_id: Option<String>,
        default_output_hz: u32,
        cancel: Arc<Notify>,
        stt_tts_auto_send: bool,
    ) -> JoinHandle<()> {
        let mut rx = self.openclaw.subscribe_talk_events();
        let me = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.notified() => break,
                    ev = rx.recv() => {
                        let Ok(payload) = ev else { break };
                        let ev_relay = payload.get("relaySessionId").and_then(|v| v.as_str());
                        let ev_sid = payload
                            .get("talkEvent")
                            .and_then(|t| t.get("sessionId"))
                            .and_then(|v| v.as_str());
                        let matches_relay = relay_session_id
                            .as_deref()
                            .is_some_and(|r| ev_relay == Some(r));
                        let matches_sid = ev_sid == Some(session_id.as_str());
                        if !matches_relay && !matches_sid {
                            continue;
                        }
                        me.handle_talk_event(&payload, default_output_hz, stt_tts_auto_send)
                            .await;
                    }
                }
            }
        })
    }

    async fn handle_talk_event(
        self: &Arc<Self>,
        payload: &Value,
        default_output_hz: u32,
        stt_tts_auto_send: bool,
    ) {
        let rtype = payload.get("type").and_then(|v| v.as_str()).unwrap_or("");
        match rtype {
            "audio" => {
                if let Some(b64) = payload.get("audioBase64").and_then(|v| v.as_str()) {
                    if let Ok(pcm) = B64.decode(b64.trim()) {
                        self.deliver_output_audio(&pcm, default_output_hz);
                    }
                }
                return;
            }
            "mark" => {
                if let Some(mark_name) = payload
                    .get("markName")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                {
                    let sid_opt = {
                        let g = self.inner.lock().unwrap();
                        g.active
                            .as_ref()
                            .filter(|a| a.gateway_session)
                            .map(|a| a.session_id.clone())
                    };
                    if let Some(sid) = sid_opt {
                        let oc = Arc::clone(&self.openclaw);
                        tokio::spawn(async move {
                            let _ = oc
                                .rpc(
                                    "talk.session.acknowledgeMark",
                                    json!({ "sessionId": sid, "markName": mark_name }),
                                    Duration::from_secs(4),
                                )
                                .await;
                        });
                    }
                }
                return;
            }
            "toolCall" => {
                let call_id = payload
                    .get("callId")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let tool_name = payload
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                if let (Some(call_id), Some(tool_name)) = (call_id, tool_name) {
                    let args = payload.get("args").cloned().unwrap_or_else(|| json!({}));
                    let forced = payload.get("forced").and_then(|v| v.as_bool()) == Some(true);
                    tracing::info!(
                        "openclaw voice relay toolCall: callId={} name={} forced={} args={}",
                        call_id,
                        tool_name,
                        forced,
                        args
                    );
                    self.spawn_relay_tool_call(call_id, tool_name, args, forced);
                }
                return;
            }
            "toolCallCancelled" => {
                if let Some(cid) = payload
                    .get("callId")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    tracing::info!("openclaw voice relay toolCallCancelled: callId={}", cid);
                    self.cancel_relay_tool_call(cid);
                }
                return;
            }
            "toolResult" => {
                tracing::info!("openclaw voice relay toolResult event: {}", payload);
                let te_type = payload
                    .get("talkEvent")
                    .and_then(|t| t.get("type"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let te_final = payload
                    .get("talkEvent")
                    .and_then(|t| t.get("final"))
                    .and_then(|v| v.as_bool());
                let is_final = te_type != "tool.progress" && !(te_type == "tool.result" && te_final == Some(false));
                if is_final {
                    if let Some(cid) = payload
                        .get("callId")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        self.cancel_relay_tool_call(cid);
                    }
                }
            }
            "clear" => {
                let is_turn_cancelled = payload
                    .get("talkEvent")
                    .and_then(|t| t.get("type"))
                    .and_then(|v| v.as_str())
                    == Some("turn.cancelled");
                if is_turn_cancelled {
                    self.cancel_all_relay_tool_calls();
                }
                {
                    let mut g = self.inner.lock().unwrap();
                    if let Some(ref mut a) = g.active {
                        a.active_turn_id = None;
                    }
                    if is_turn_cancelled && g.active.is_some() {
                        g.state = "listening".to_string();
                        g.working = false;
                        g.output_level = 0.0;
                        g.thinking_epoch = g.thinking_epoch.wrapping_add(1);
                    }
                }
                if is_turn_cancelled {
                    self.broadcast_state_event("voice.state", None);
                }
                let _ = self.ws_tx.send(VoiceWsOut::Json(
                    json!({ "type": "clear", "reason": payload.get("reason") }).to_string(),
                ));
                return;
            }
            "close" => {
                self.cancel_all_relay_tool_calls();
                let reason = payload
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .unwrap_or("closed")
                    .to_string();
                let mut g = self.inner.lock().unwrap();
                g.state = "idle".to_string();
                g.working = false;
                g.thinking_epoch = g.thinking_epoch.wrapping_add(1);
                g.active = None;
                drop(g);
                self.broadcast_state_event("session.closed", Some(json!({ "reason": reason })));
                return;
            }
            _ => {}
        }

        let Some(te) = payload.get("talkEvent") else {
            return;
        };
        let ttype = te.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let turn_id = te
            .get("turnId")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let p = te.get("payload").unwrap_or(&Value::Null);
        let text = p
            .get("text")
            .or_else(|| p.get("delta"))
            .or_else(|| p.get("transcript"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let mut auto_utterance: Option<String> = None;
        let mut should_barge_in = false;
        let mut watch_thinking: Option<(u64, u64)> = None;
        let cfg_voice = self.config.get().open_claw.voice;

        {
            let mut g = self.inner.lock().unwrap();
            let was_speaking = g.state == "speaking";
            match ttype {
                "session.ready" | "session.started" => {
                    g.state = "listening".to_string();
                    g.working = false;
                    g.thinking_epoch = g.thinking_epoch.wrapping_add(1);
                }
                "session.closed" => {
                    g.state = "idle".to_string();
                    g.working = false;
                    g.thinking_epoch = g.thinking_epoch.wrapping_add(1);
                    g.active = None;
                }
                "session.error" => {
                    g.state = "error".to_string();
                    g.working = false;
                    g.thinking_epoch = g.thinking_epoch.wrapping_add(1);
                    g.last_error = p
                        .get("message")
                        .or_else(|| p.get("error"))
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                        .or_else(|| Some("OpenClaw voice error".to_string()));
                }
                "turn.started" => {
                    if let Some(ref mut a) = g.active {
                        a.active_turn_id = turn_id.clone();
                    }
                    if was_speaking && cfg_voice.vad_barge_in && cfg_voice.interrupt_on_speech {
                        should_barge_in = true;
                    }
                    g.state = "listening".to_string();
                    g.working = false;
                    g.thinking_epoch = g.thinking_epoch.wrapping_add(1);
                }
                "turn.ended" | "turn.cancelled" => {
                    g.state = "listening".to_string();
                    g.working = false;
                    g.output_level = 0.0;
                    g.thinking_epoch = g.thinking_epoch.wrapping_add(1);
                }
                "transcript.delta" => {
                    if was_speaking && cfg_voice.vad_barge_in && cfg_voice.interrupt_on_speech {
                        should_barge_in = true;
                    }
                    if !text.is_empty() {
                        Self::upsert_turn(&mut g.turns, "user", &text, turn_id.as_deref(), true, true);
                    }
                }
                "transcript.done" => {
                    let clean_text = text.trim();
                    if !clean_text.is_empty() {
                        Self::upsert_turn(&mut g.turns, "user", clean_text, turn_id.as_deref(), false, false);
                        if stt_tts_auto_send {
                            auto_utterance = Some(clean_text.to_string());
                        } else {
                            g.state = "thinking".to_string();
                            g.working = false;
                            g.thinking_epoch = g.thinking_epoch.wrapping_add(1);
                            watch_thinking = Some((g.thinking_epoch, THINKING_TIMEOUT_SECS));
                        }
                    }
                }
                "output.text.delta" => {
                    g.state = "speaking".to_string();
                    g.working = false;
                    g.thinking_epoch = g.thinking_epoch.wrapping_add(1);
                    if !text.is_empty() {
                        Self::upsert_turn(&mut g.turns, "assistant", &text, turn_id.as_deref(), true, true);
                    }
                }
                "output.text.done" => {
                    if !text.is_empty() {
                        Self::upsert_turn(&mut g.turns, "assistant", &text, turn_id.as_deref(), false, false);
                    }
                    if g.state == "thinking" {
                        g.state = if g.active.is_some() {
                            "listening".to_string()
                        } else {
                            "idle".to_string()
                        };
                        g.working = false;
                        g.thinking_epoch = g.thinking_epoch.wrapping_add(1);
                    }
                }
                "output.audio.started" => {
                    g.state = "speaking".to_string();
                    g.working = false;
                    g.thinking_epoch = g.thinking_epoch.wrapping_add(1);
                }
                "output.audio.done" => {
                    g.state = "listening".to_string();
                    g.working = false;
                    g.output_level = 0.0;
                    g.thinking_epoch = g.thinking_epoch.wrapping_add(1);
                }
                "tool.progress" if Self::is_settled_agent_control(p) => {
                    // The gateway echoes a client steer as `tool.progress` for `openclaw_agent_control`
                    // even when nothing was steered; that is a finished control result, not agent work.
                    g.thinking_epoch = g.thinking_epoch.wrapping_add(1);
                }
                "tool.call" | "tool.progress" => {
                    g.working = true;
                    if g.state == "listening" {
                        g.state = "thinking".to_string();
                    }
                    g.thinking_epoch = g.thinking_epoch.wrapping_add(1);
                    if g.state == "thinking" {
                        watch_thinking = Some((g.thinking_epoch, CONSULT_TIMEOUT_SECS + 10));
                    }
                }
                "tool.result" => {
                    g.working = false;
                    g.thinking_epoch = g.thinking_epoch.wrapping_add(1);
                    if g.state == "thinking" {
                        watch_thinking = Some((g.thinking_epoch, THINKING_TIMEOUT_SECS));
                    }
                }
                "tool.error" => {
                    g.working = false;
                    g.thinking_epoch = g.thinking_epoch.wrapping_add(1);
                    if g.state == "thinking" {
                        g.state = if g.active.is_some() {
                            "listening".to_string()
                        } else {
                            "idle".to_string()
                        };
                    }
                }
                _ => {}
            }
        }

        if let Some((ep, secs)) = watch_thinking {
            self.arm_thinking_watchdog(ep, secs);
        }

        if matches!(ttype, "tool.call" | "tool.progress" | "tool.result" | "tool.error") {
            self.broadcast_state_event("voice.state", None);
        } else if ttype != "input.audio.delta" {
            self.broadcast_state_event(ttype, Some(te.clone()));
        }

        if should_barge_in {
            let now = now_unix_ms();
            let prev = self.last_barge_in_ms.swap(now, Ordering::AcqRel);
            if now - prev > 350 {
                let _ = self.interrupt(Some("vad-barge-in")).await;
            }
        }

        if let Some(utt) = auto_utterance {
            let me = Arc::clone(self);
            tokio::spawn(async move {
                let _ = me.send_utterance_to(None, &utt, true).await;
            });
        }
    }

    fn upsert_turn(
        turns: &mut Vec<VoiceTurnEntry>,
        role: &str,
        text: &str,
        turn_id: Option<&str>,
        streaming: bool,
        append_delta: bool,
    ) {
        if let Some(tid) = turn_id {
            if let Some(existing) = turns
                .iter_mut()
                .rev()
                .find(|t| t.role == role && t.turn_id.as_deref() == Some(tid))
            {
                if append_delta {
                    existing.text.push_str(text);
                } else {
                    existing.text = text.to_string();
                }
                existing.streaming = streaming;
                existing.timestamp = now_unix_ms();
                return;
            }
        }
        if streaming {
            if let Some(last) = turns.last_mut().filter(|t| t.role == role && t.streaming) {
                if append_delta {
                    last.text.push_str(text);
                } else {
                    last.text = text.to_string();
                }
                last.timestamp = now_unix_ms();
                return;
            }
        }
        turns.push(VoiceTurnEntry {
            id: format!("vt-{}", uuid::Uuid::new_v4()),
            role: role.to_string(),
            text: text.to_string(),
            timestamp: now_unix_ms(),
            streaming,
            turn_id: turn_id.map(str::to_string),
        });
        if turns.len() > MAX_VOICE_TURNS {
            let extra = turns.len() - MAX_VOICE_TURNS;
            turns.drain(..extra);
        }
    }

    pub fn push_pcm16_audio(&self, pcm_bytes: &[u8]) -> Result<(), String> {
        if pcm_bytes.len() < 2 {
            return Ok(());
        }
        let samples: Vec<i16> = pcm_bytes
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();
        let mut peak = 0.0f32;
        for &s in &samples {
            peak = peak.max((s as f32 / 32768.0).abs());
        }

        let tx_opt = {
            let mut g = self.inner.lock().unwrap();
            g.mic_level = peak;
            if g.muted {
                return Ok(());
            }
            g.active.as_ref().and_then(|a| a.uplink_tx.clone())
        };

        if let Some(tx) = tx_opt {
            // Try send without blocking; drop oldest behavior via try_send if full
            let _ = tx.try_send(pcm_bytes.to_vec());
        }
        Ok(())
    }

    pub async fn interrupt(&self, reason: Option<&str>) -> Result<Value, String> {
        self.speech_cancel.store(true, Ordering::Release);
        let _ = self.ws_tx.send(VoiceWsOut::Json(
            json!({ "type": "clear", "reason": reason.unwrap_or("interrupted") }).to_string(),
        ));

        let (sid, turn_id, chat_run, sess_key, gw_sess) = {
            let mut g = self.inner.lock().unwrap();
            if g.state == "speaking" || g.state == "thinking" {
                g.state = "listening".to_string();
            }
            g.working = false;
            g.thinking_epoch = g.thinking_epoch.wrapping_add(1);
            g.output_level = 0.0;
            #[cfg(target_os = "macos")]
            if let Some(p) = g.mac_player.take() {
                p.stop();
            }
            match &mut g.active {
                Some(a) => (
                    Some(a.session_id.clone()),
                    a.active_turn_id.take(),
                    a.active_chat_run_id.take(),
                    a.session_key.clone(),
                    a.gateway_session,
                ),
                None => (None, None, None, String::new(), false),
            }
        };

        if let Some(sid) = sid.filter(|_| gw_sess) {
            let mut params = Map::new();
            params.insert("sessionId".to_string(), json!(sid));
            if let Some(tid) = turn_id {
                params.insert("turnId".to_string(), json!(tid));
            }
            if let Some(r) = reason {
                params.insert("reason".to_string(), json!(r));
            }
            let _ = self
                .openclaw
                .rpc("talk.session.cancelOutput", Value::Object(params), Duration::from_secs(4))
                .await;
        }
        if let Some(rid) = chat_run {
            let _ = self.openclaw.chat_abort(&sess_key, Some(&rid)).await;
        }

        self.broadcast_state_event("voice.interrupted", None);
        Ok(self.status())
    }

    pub async fn steer(self: &Arc<Self>, text: &str, mode: Option<&str>) -> Result<Value, String> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err("steer text is required".to_string());
        }
        let (sid, sess_key, gw_sess) = {
            let g = self.inner.lock().unwrap();
            match &g.active {
                Some(a) => (a.session_id.clone(), a.session_key.clone(), a.gateway_session),
                None => {
                    let def = self
                        .config
                        .get()
                        .open_claw
                        .default_session_key
                        .unwrap_or_else(|| "agent:main:main".to_string());
                    (String::new(), def, false)
                }
            }
        };

        if gw_sess && !sid.is_empty() {
            let mut params = Map::new();
            params.insert("sessionId".to_string(), json!(sid));
            params.insert("sessionKey".to_string(), json!(sess_key));
            params.insert("text".to_string(), json!(trimmed));
            if let Some(m) = mode
                .map(str::trim)
                .filter(|s| matches!(*s, "status" | "steer" | "cancel" | "followup"))
            {
                params.insert("mode".to_string(), json!(m));
            }
            let plain_prompt = mode.map(str::trim).filter(|m| !m.is_empty()).is_none();
            let res = match self
                .openclaw
                .rpc("talk.session.steer", Value::Object(params), Duration::from_secs(8))
                .await
            {
                Ok(res) => res,
                // The relay rejects steering until `session.ready`; a prompt typed right after Start must
                // still be answered rather than dropped.
                Err(e) if plain_prompt => {
                    tracing::warn!("openclaw voice steer failed ({}), sending typed prompt as an utterance", e);
                    return self.send_utterance_to(Some(&sess_key), trimmed, true).await;
                }
                Err(e) => return Err(e),
            };
            // `talk.session.steer` only controls an in-flight agent run; it never reaches the realtime
            // model as a user turn. With nothing running the gateway answers `no_active_run`, so a typed
            // prompt would be dropped silently. Ask the agent directly and speak its reply instead.
            let no_active_run = res.get("ok").and_then(|v| v.as_bool()) == Some(false)
                && res.get("reason").and_then(|v| v.as_str()) == Some("no_active_run");
            if no_active_run && plain_prompt {
                tracing::info!("openclaw voice steer: no active run, sending typed prompt as an utterance");
                return self.send_utterance_to(Some(&sess_key), trimmed, true).await;
            }
            return Ok(res);
        }

        // No live relay session (for example the server restarted under a stale client): a plain typed
        // prompt still deserves a spoken answer; explicit control modes keep the old chat-only behaviour.
        if mode.map(str::trim).filter(|m| !m.is_empty()).is_none() {
            return self.send_utterance_to(Some(&sess_key), trimmed, true).await;
        }
        self.openclaw.chat_send(&sess_key, trimmed, None).await
    }

    pub async fn send_utterance(
        self: &Arc<Self>,
        text: &str,
        speak_reply: bool,
    ) -> Result<Value, String> {
        self.send_utterance_to(None, text, speak_reply).await
    }

    pub async fn send_utterance_to(
        self: &Arc<Self>,
        session_key_override: Option<&str>,
        text: &str,
        speak_reply: bool,
    ) -> Result<Value, String> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err("utterance text is empty".to_string());
        }
        let session_key = {
            let mut g = self.inner.lock().unwrap();
            g.state = "thinking".to_string();
            Self::upsert_turn(&mut g.turns, "user", trimmed, None, false, false);
            session_key_override
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| g.active.as_ref().map(|a| a.session_key.clone()))
                .or_else(|| self.config.get().open_claw.default_session_key)
                .unwrap_or_else(|| "agent:main:main".to_string())
        };
        self.broadcast_state_event("transcript.done", Some(json!({ "text": trimmed })));

        let started_ms = now_unix_ms() - 50;
        let send_res = self.openclaw.chat_send(&session_key, trimmed, None).await?;
        let run_id = send_res
            .get("runId")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        {
            let mut g = self.inner.lock().unwrap();
            if let Some(ref mut a) = g.active {
                a.active_chat_run_id = run_id.clone();
            }
        }

        if speak_reply {
            let me = Arc::clone(self);
            let sk = session_key.clone();
            tokio::spawn(async move {
                let mut reply_text: Option<String> = None;
                // Agent consults routinely take over a minute, so wait up to the consult timeout.
                let deadline = tokio::time::Instant::now() + Duration::from_secs(CONSULT_TIMEOUT_SECS);
                while tokio::time::Instant::now() < deadline {
                    if let Some(msg) = me.openclaw.latest_assistant_message_since(&sk, started_ms) {
                        reply_text = Some(msg);
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(350)).await;
                }
                if let Some(reply) = reply_text {
                    {
                        let mut g = me.inner.lock().unwrap();
                        Self::upsert_turn(&mut g.turns, "assistant", &reply, None, false, false);
                    }
                    me.broadcast_state_event("output.text.done", Some(json!({ "text": reply })));
                    let _ = me.speak_text(&reply, None).await;
                } else {
                    let mut g = me.inner.lock().unwrap();
                    if g.state == "thinking" {
                        g.state = if g.active.is_some() {
                            "listening".to_string()
                        } else {
                            "idle".to_string()
                        };
                    }
                    drop(g);
                    me.broadcast_state_event("voice.state", None);
                }
            });
        }
        Ok(send_res)
    }

    pub async fn speak_text(&self, text: &str, target_override: Option<&str>) -> Result<Value, String> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err("nothing to speak".to_string());
        }
        if let Some(t) = target_override {
            let _ = self.set_playback_target(t);
        }
        self.speech_cancel.store(false, Ordering::Release);
        {
            let mut g = self.inner.lock().unwrap();
            g.state = "speaking".to_string();
        }
        self.broadcast_state_event("output.audio.started", Some(json!({ "text": trimmed })));

        // 1. Try Gateway talk.speak, 2. fallback tts.speak, 3. fallback macOS built-in `say`
        let (pcm_24k, provider_used) = match self.synthesize_pcm24k(trimmed).await {
            Ok(res) => res,
            Err(e) => {
                let mut g = self.inner.lock().unwrap();
                g.state = if g.active.is_some() {
                    "listening".to_string()
                } else {
                    "idle".to_string()
                };
                drop(g);
                self.broadcast_state_event("output.audio.done", None);
                return Err(e);
            }
        };

        // Stream PCM24k in 20ms (960-byte) chunks with real-time pacing unless cancelled
        for chunk in pcm_24k.chunks(CHUNK_20MS_BYTES) {
            if self.speech_cancel.load(Ordering::Acquire) {
                break;
            }
            self.deliver_output_audio(chunk, 24_000);
            tokio::time::sleep(Duration::from_millis(18)).await;
        }

        {
            let mut g = self.inner.lock().unwrap();
            g.output_level = 0.0;
            g.state = if g.active.is_some() {
                "listening".to_string()
            } else {
                "idle".to_string()
            };
        }
        self.broadcast_state_event("output.audio.done", None);
        Ok(json!({ "ok": true, "provider": provider_used, "bytes": pcm_24k.len() }))
    }

    async fn synthesize_pcm24k(&self, text: &str) -> Result<(Vec<u8>, String), String> {
        let cfg_voice = self.config.get().open_claw.voice;
        if self.openclaw.is_connected() {
            let mut talk_params = Map::new();
            talk_params.insert("text".to_string(), json!(text));
            talk_params.insert("outputFormat".to_string(), json!("pcm_24000"));
            if let Some(v) = cfg_voice.speaker_voice.as_deref().filter(|s| !s.trim().is_empty()) {
                talk_params.insert("voiceId".to_string(), json!(v.trim()));
            }
            if let Some(m) = cfg_voice.model.as_deref().filter(|s| !s.trim().is_empty()) {
                talk_params.insert("modelId".to_string(), json!(m.trim()));
            }
            if let Ok(res) = self
                .openclaw
                .rpc("talk.speak", Value::Object(talk_params), Duration::from_secs(15))
                .await
            {
                if let Some(pcm) = decode_tts_payload_to_pcm24k(&res) {
                    let prov = res
                        .get("provider")
                        .and_then(|v| v.as_str())
                        .unwrap_or("openclaw.talk")
                        .to_string();
                    return Ok((pcm, prov));
                }
            }
            if let Ok(res) = self
                .openclaw
                .rpc("tts.speak", json!({ "text": text }), Duration::from_secs(15))
                .await
            {
                if let Some(pcm) = decode_tts_payload_to_pcm24k(&res) {
                    let prov = res
                        .get("provider")
                        .and_then(|v| v.as_str())
                        .unwrap_or("openclaw.tts")
                        .to_string();
                    return Ok((pcm, prov));
                }
            }
        }

        #[cfg(target_os = "macos")]
        {
            let text_owned = text.to_string();
            let pcm = tokio::task::spawn_blocking(move || synthesize_macos_say_pcm24k(&text_owned))
                .await
                .map_err(|e| format!("say task failed: {}", e))??;
            return Ok((pcm, "macos-say".to_string()));
        }

        #[cfg(not(target_os = "macos"))]
        Err("OpenClaw TTS is unavailable".to_string())
    }

    fn deliver_output_audio(&self, pcm_bytes: &[u8], sample_rate_hz: u32) {
        if pcm_bytes.len() < 2 {
            return;
        }
        let samples: Vec<i16> = pcm_bytes
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();
        let mut peak = 0.0f32;
        for &s in &samples {
            peak = peak.max((s as f32 / 32768.0).abs());
        }

        let (target, became_speaking) = {
            let mut g = self.inner.lock().unwrap();
            g.output_level = peak;
            if g.muted {
                return;
            }
            let transitioned = g.active.is_some() && g.state != "speaking";
            if transitioned {
                g.state = "speaking".to_string();
                g.working = false;
                g.thinking_epoch = g.thinking_epoch.wrapping_add(1);
            }
            let tgt = g
                .active
                .as_ref()
                .map(|a| a.playback_target.clone())
                .unwrap_or_else(|| g.playback_target.clone());
            (tgt, transitioned)
        };
        if became_speaking {
            self.broadcast_state_event("output.audio.started", None);
        }

        if target == "phone" || target == "both" {
            let pcm_for_phone = if sample_rate_hz == 24_000 {
                pcm_bytes.to_vec()
            } else {
                resample_pcm16_mono(&samples, sample_rate_hz, 24_000)
            };
            let _ = self.ws_tx.send(VoiceWsOut::AudioPcm24k(pcm_for_phone));
        }

        #[cfg(target_os = "macos")]
        if target == "mac" || target == "both" {
            let cfg_out = self.config.get().open_claw.voice.output_device;
            let chosen = cfg_out
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("default");
            let mut g = self.inner.lock().unwrap();
            if g.mac_player.is_none() {
                match MacPcmPlayer::start(Some(chosen), 400) {
                    Ok(p) => g.mac_player = Some(p),
                    Err(e) => tracing::debug!("OpenClaw MacPcmPlayer start skipped: {}", e),
                }
            }
            if let Some(ref p) = g.mac_player {
                p.push_pcm16(&samples, sample_rate_hz.max(8000), 1.0);
            }
        }
    }

    pub async fn stop_session(&self, disposition: Option<&str>) -> Result<Value, String> {
        self.stop_session_inner(disposition, true).await
    }

    async fn stop_session_inner(
        &self,
        disposition: Option<&str>,
        broadcast_closed: bool,
    ) -> Result<Value, String> {
        self.speech_cancel.store(true, Ordering::Release);
        self.cancel_all_relay_tool_calls();
        let active = {
            let mut g = self.inner.lock().unwrap();
            g.state = "idle".to_string();
            g.working = false;
            g.thinking_epoch = g.thinking_epoch.wrapping_add(1);
            g.mic_level = 0.0;
            g.output_level = 0.0;
            #[cfg(target_os = "macos")]
            if let Some(p) = g.mac_player.take() {
                p.stop();
            }
            g.active.take()
        };

        if let Some(mut act) = active {
            act.cancel_notify.notify_waiters();
            if let Some(t) = act.uplink_task.take() {
                t.abort();
            }
            if let Some(t) = act.event_task.take() {
                t.abort();
            }
            if act.gateway_session {
                let mut params = Map::new();
                params.insert("sessionId".to_string(), json!(act.session_id));
                if self.openclaw.supports_capability("talk-session-close-disposition") {
                    if let Some(disp) = disposition
                        .map(str::trim)
                        .filter(|d| matches!(*d, "abort" | "detach"))
                    {
                        params.insert("disposition".to_string(), json!(disp));
                    }
                }
                let _ = self
                    .openclaw
                    .rpc("talk.session.close", Value::Object(params), Duration::from_secs(4))
                    .await;
            }
        }
        if broadcast_closed {
            self.broadcast_state_event("session.closed", None);
        }
        Ok(self.status())
    }

    fn cancel_relay_tool_call(&self, call_id: &str) {
        if let Some(notify) = self.tool_calls.lock().unwrap().remove(call_id) {
            notify.notify_waiters();
        }
    }

    fn cancel_all_relay_tool_calls(&self) {
        let map = std::mem::take(&mut *self.tool_calls.lock().unwrap());
        for (_, notify) in map {
            notify.notify_waiters();
        }
    }

    fn spawn_relay_tool_call(
        self: &Arc<Self>,
        call_id: String,
        tool_name: String,
        args: Value,
        forced: bool,
    ) {
        let (sid, relay_sid, session_key, sess_cancel, ep) = {
            let mut g = self.inner.lock().unwrap();
            let (sid, relay_sid, session_key, sess_cancel) = match g.active.as_ref() {
                Some(a) if a.gateway_session => (
                    a.session_id.clone(),
                    a.relay_session_id
                        .clone()
                        .unwrap_or_else(|| a.session_id.clone()),
                    a.session_key.clone(),
                    a.cancel_notify.clone(),
                ),
                _ => return,
            };
            g.working = true;
            if g.state == "listening" {
                g.state = "thinking".to_string();
            }
            g.thinking_epoch = g.thinking_epoch.wrapping_add(1);
            (sid, relay_sid, session_key, sess_cancel, g.thinking_epoch)
        };
        self.arm_thinking_watchdog(ep, CONSULT_TIMEOUT_SECS + 10);
        self.broadcast_state_event("voice.state", None);

        let call_cancel = Arc::new(Notify::new());
        if let Some(prev) = self
            .tool_calls
            .lock()
            .unwrap()
            .insert(call_id.clone(), call_cancel.clone())
        {
            prev.notify_waiters();
        }

        let me = Arc::clone(self);
        tokio::spawn(async move {
            me.run_relay_tool_call(
                sid,
                relay_sid,
                session_key,
                call_id,
                tool_name,
                args,
                forced,
                call_cancel,
                sess_cancel,
            )
            .await;
        });
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_relay_tool_call(
        self: &Arc<Self>,
        session_id: String,
        relay_session_id: String,
        session_key: String,
        call_id: String,
        tool_name: String,
        args: Value,
        forced: bool,
        call_cancel: Arc<Notify>,
        sess_cancel: Arc<Notify>,
    ) {
        let submit_result = |result: Value, options: Option<Value>| {
            let oc = Arc::clone(&self.openclaw);
            let sid = session_id.clone();
            let cid = call_id.clone();
            async move {
                let mut params = Map::new();
                params.insert("sessionId".to_string(), json!(sid));
                params.insert("callId".to_string(), json!(cid));
                params.insert("result".to_string(), result);
                if let Some(opt) = options {
                    params.insert("options".to_string(), opt);
                }
                let res = oc
                    .rpc(
                        "talk.session.submitToolResult",
                        Value::Object(params),
                        Duration::from_secs(10),
                    )
                    .await;
                if let Err(ref e) = res {
                    tracing::warn!("openclaw voice relay submitToolResult failed (callId={}): {}", cid, e);
                } else {
                    tracing::info!("openclaw voice relay submitToolResult ok (callId={})", cid);
                }
            }
        };

        if tool_name == "openclaw_agent_control" {
            let text_val = extract_control_text(&args);
            let mode_val = args
                .get("mode")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| matches!(*s, "status" | "steer" | "cancel" | "followup"));
            let res = if let Some(txt) = text_val {
                let mut params = Map::new();
                params.insert("sessionId".to_string(), json!(session_id));
                params.insert("sessionKey".to_string(), json!(session_key));
                params.insert("text".to_string(), json!(txt));
                if let Some(m) = mode_val {
                    params.insert("mode".to_string(), json!(m));
                }
                self.openclaw
                    .rpc("talk.session.steer", Value::Object(params), Duration::from_secs(12))
                    .await
            } else {
                Err("text required".to_string())
            };
            let is_active = self.tool_calls.lock().unwrap().contains_key(&call_id);
            if is_active {
                match res {
                    Ok(v) => submit_result(v, None).await,
                    Err(e) => submit_result(json!({ "error": e }), None).await,
                }
            }
            self.finish_relay_tool_call(&call_id);
            return;
        }

        if tool_name != "openclaw_agent_consult" {
            submit_result(
                json!({ "error": format!("Tool \"{}\" not available in HyperDeck Talk", tool_name) }),
                None,
            )
            .await;
            self.finish_relay_tool_call(&call_id);
            return;
        }

        if forced {
            submit_result(
                json!({
                    "status": "working",
                    "tool": "openclaw_agent_consult",
                    "message": "Tell the person briefly that you are checking, then wait for the final OpenClaw result before answering with the actual result."
                }),
                Some(json!({ "willContinue": true })),
            )
            .await;
            if !self.tool_calls.lock().unwrap().contains_key(&call_id) {
                return;
            }
        }

        let parsed_args = match args {
            Value::String(ref s) => serde_json::from_str::<Value>(s).unwrap_or_else(|_| json!({})),
            other => other,
        };

        let mut chat_rx = self.openclaw.subscribe_chat_events();
        let tool_req = json!({
            "sessionKey": session_key,
            "voiceSessionId": relay_session_id,
            "relaySessionId": relay_session_id,
            "callId": call_id,
            "name": "openclaw_agent_consult",
            "args": parsed_args,
        });

        let call_res = tokio::select! {
            _ = call_cancel.notified() => Err("cancelled".to_string()),
            _ = sess_cancel.notified() => Err("cancelled".to_string()),
            r = self.openclaw.rpc("talk.client.toolCall", tool_req, Duration::from_secs(30)) => r,
        };

        let run_id = match call_res {
            Ok(v) => {
                tracing::info!("openclaw voice relay talk.client.toolCall ack (callId={}): {}", call_id, v);
                v.get("runId")
                    .and_then(|r| r.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            }
            Err(e) => {
                tracing::warn!("openclaw voice relay talk.client.toolCall err (callId={}): {}", call_id, e);
                if e != "cancelled" && self.tool_calls.lock().unwrap().contains_key(&call_id) {
                    submit_result(json!({ "error": e }), None).await;
                }
                self.finish_relay_tool_call(&call_id);
                return;
            }
        };

        let Some(run_id) = run_id else {
            if self.tool_calls.lock().unwrap().contains_key(&call_id) {
                submit_result(json!({ "error": "talk.client.toolCall missing runId" }), None).await;
            }
            self.finish_relay_tool_call(&call_id);
            return;
        };

        let deadline = tokio::time::Instant::now() + Duration::from_secs(CONSULT_TIMEOUT_SECS);
        let mut grace_deadline: Option<tokio::time::Instant> = None;
        let outcome: Result<String, String> = loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break Err("OpenClaw tool call timed out".to_string());
            }
            if let Some(gd) = grace_deadline {
                if now >= gd {
                    break Ok("OpenClaw finished with no text.".to_string());
                }
            }
            let mut remaining = (deadline - now).min(Duration::from_secs(20));
            if let Some(gd) = grace_deadline {
                remaining = remaining.min(gd - now);
            }
            tokio::select! {
                _ = call_cancel.notified() => break Err("cancelled".to_string()),
                _ = sess_cancel.notified() => break Err("cancelled".to_string()),
                recv = tokio::time::timeout(remaining, chat_rx.recv()) => {
                    match recv {
                        Ok(Ok(payload)) => {
                            if payload.get("runId").and_then(|v| v.as_str()) != Some(run_id.as_str()) {
                                continue;
                            }
                            let st = payload.get("state").and_then(|v| v.as_str()).unwrap_or("");
                            match st {
                                "final" => {
                                    let txt = payload
                                        .get("message")
                                        .map(OpenClawClient::extract_chat_message_text)
                                        .unwrap_or_default();
                                    if !txt.is_empty() {
                                        break Ok(txt);
                                    }
                                    if grace_deadline.is_none() {
                                        if let Ok(w) = self
                                            .openclaw
                                            .rpc("agent.wait", json!({ "runId": run_id, "timeoutMs": 5000 }), Duration::from_secs(7))
                                            .await
                                        {
                                            if let Some(err) = check_agent_wait_error(&w) {
                                                break Err(err);
                                            }
                                        }
                                        grace_deadline = Some(tokio::time::Instant::now() + Duration::from_millis(600));
                                    }
                                }
                                "aborted" => {
                                    let msg = payload
                                        .get("errorMessage")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("OpenClaw tool call aborted");
                                    break Err(msg.to_string());
                                }
                                "error" => {
                                    let msg = payload
                                        .get("errorMessage")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("OpenClaw tool call failed");
                                    break Err(msg.to_string());
                                }
                                _ => {}
                            }
                        }
                        Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                            break Err("OpenClaw chat stream closed".to_string());
                        }
                        Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) | Err(_) => {
                            if grace_deadline.is_some() {
                                break Ok("OpenClaw finished with no text.".to_string());
                            }
                            // Poll agent.wait if chat stream lagged or paused
                            if let Ok(w) = self
                                .openclaw
                                .rpc("agent.wait", json!({ "runId": run_id, "timeoutMs": 5000 }), Duration::from_secs(7))
                                .await
                            {
                                if let Some(err) = check_agent_wait_error(&w) {
                                    break Err(err);
                                }
                                let wst = w.get("status").and_then(|v| v.as_str()).unwrap_or("");
                                tracing::info!("openclaw voice relay agent.wait (runId={}): {}", run_id, w);
                                if wst != "timeout" && !wst.is_empty() {
                                    if let Some(txt) = w
                                        .get("message")
                                        .map(OpenClawClient::extract_chat_message_text)
                                        .filter(|s| !s.is_empty())
                                    {
                                        break Ok(txt);
                                    }
                                    grace_deadline = Some(tokio::time::Instant::now() + Duration::from_millis(600));
                                }
                            }
                        }
                    }
                }
            }
        };

        let still_active = self.tool_calls.lock().unwrap().contains_key(&call_id);
        tracing::info!(
            "openclaw voice relay tool outcome (callId={}, runId={}, active={}): {:?}",
            call_id,
            run_id,
            still_active,
            outcome.as_ref().map(|s| s.chars().take(120).collect::<String>())
        );
        if still_active {
            match outcome {
                Ok(text) => submit_result(json!({ "result": text }), None).await,
                Err(e) if e != "cancelled" => submit_result(json!({ "error": e }), None).await,
                Err(_) => {}
            }
        }
        self.finish_relay_tool_call(&call_id);
    }

    fn finish_relay_tool_call(&self, call_id: &str) {
        let empty = {
            let mut map = self.tool_calls.lock().unwrap();
            map.remove(call_id);
            map.is_empty()
        };
        if empty {
            let mut g = self.inner.lock().unwrap();
            if g.working {
                g.working = false;
                drop(g);
                self.broadcast_state_event("voice.state", None);
            }
        }
    }

    /// True for an `openclaw_agent_control` progress event whose result shows no agent run was started
    /// or steered (for example `no_active_run`), so it must not leave the session looking busy.
    fn is_settled_agent_control(payload: &Value) -> bool {
        if payload.get("name").and_then(|v| v.as_str()) != Some("openclaw_agent_control") {
            return false;
        }
        let result = payload.get("result").unwrap_or(&Value::Null);
        result.get("ok").and_then(|v| v.as_bool()) == Some(false)
            || result.get("active").and_then(|v| v.as_bool()) == Some(false)
    }

    fn arm_thinking_watchdog(self: &Arc<Self>, epoch: u64, timeout_secs: u64) {
        let me = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(timeout_secs)).await;
            let recovered = {
                let mut g = me.inner.lock().unwrap();
                if g.state == "thinking" && g.thinking_epoch == epoch {
                    g.working = false;
                    g.thinking_epoch = g.thinking_epoch.wrapping_add(1);
                    g.state = if g.active.is_some() {
                        "listening".to_string()
                    } else {
                        "idle".to_string()
                    };
                    true
                } else {
                    false
                }
            };
            if recovered {
                me.broadcast_state_event("voice.state", None);
            }
        });
    }

    pub fn broadcast_state_event(&self, event: &str, data: Option<Value>) {
        let snap = self.status();
        let frame = json!({
            "type": event,
            "status": snap,
            "data": data,
            "ts": now_unix_ms(),
        })
        .to_string();
        let _ = self.ws_tx.send(VoiceWsOut::Json(frame));
        self.push.emit("openclaw-voice", None);
    }

    pub fn inject_mock_turns_for_test(&self, user: &str, assistant: &str) {
        let mut g = self.inner.lock().unwrap();
        Self::upsert_turn(&mut g.turns, "user", user, None, false, false);
        Self::upsert_turn(&mut g.turns, "assistant", assistant, None, false, false);
    }
}

fn resample_pcm16_mono(samples: &[i16], src_hz: u32, dst_hz: u32) -> Vec<u8> {
    if samples.is_empty() || src_hz == 0 || dst_hz == 0 || src_hz == dst_hz {
        let mut out = Vec::with_capacity(samples.len() * 2);
        for &s in samples {
            out.extend_from_slice(&s.to_le_bytes());
        }
        return out;
    }
    let out_len = ((samples.len() as u64 * dst_hz as u64) / src_hz as u64).max(1) as usize;
    let mut out = Vec::with_capacity(out_len * 2);
    for i in 0..out_len {
        let pos = (i as f64) * (src_hz as f64) / (dst_hz as f64);
        let idx = pos.floor() as usize;
        let frac = (pos - idx as f64) as f32;
        let a = samples.get(idx).copied().unwrap_or(0) as f32;
        let b = samples.get(idx + 1).copied().unwrap_or(samples[idx]) as f32;
        let v = (a + (b - a) * frac).round().clamp(-32768.0, 32767.0) as i16;
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

fn decode_tts_payload_to_pcm24k(res: &Value) -> Option<Vec<u8>> {
    let b64 = res.get("audioBase64").and_then(|v| v.as_str())?;
    let raw = B64.decode(b64.trim()).ok()?;
    if raw.is_empty() {
        return None;
    }
    let fmt = res
        .get("outputFormat")
        .or_else(|| res.get("fileExtension"))
        .or_else(|| res.get("mimeType"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    if raw.len() >= 12 && &raw[0..4] == b"RIFF" && &raw[8..12] == b"WAVE" {
        #[cfg(target_os = "macos")]
        return extract_wav_pcm_data(&raw);
        #[cfg(not(target_os = "macos"))]
        return Some(raw[44.min(raw.len())..].to_vec());
    }

    if fmt.contains("pcm_24000") || fmt.contains("pcm16") || fmt == "pcm" {
        return Some(raw);
    }
    if fmt.contains("pcm_16000") {
        let samples: Vec<i16> = raw
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();
        return Some(resample_pcm16_mono(&samples, 16_000, 24_000));
    }

    #[cfg(target_os = "macos")]
    {
        let ext = res
            .get("fileExtension")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(if fmt.contains("mp3") { "mp3" } else { "audio" });
        let id = uuid::Uuid::new_v4();
        let src = std::env::temp_dir().join(format!("hd_in_{}.{}", id, ext));
        let dst = std::env::temp_dir().join(format!("hd_out_{}.wav", id));
        if std::fs::write(&src, &raw).is_ok() {
            let ok = Command::new("/usr/bin/afconvert")
                .arg("-f")
                .arg("WAVE")
                .arg("-d")
                .arg("LEI16@24000")
                .arg("-c")
                .arg("1")
                .arg(&src)
                .arg(&dst)
                .status()
                .is_ok_and(|s| s.success());
            let wav = if ok { std::fs::read(&dst).ok() } else { None };
            let _ = std::fs::remove_file(&src);
            let _ = std::fs::remove_file(&dst);
            if let Some(w) = wav {
                if let Some(pcm) = extract_wav_pcm_data(&w) {
                    return Some(pcm);
                }
            }
        }
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&dst);
    }

    None
}

fn extract_control_text(args: &Value) -> Option<String> {
    if let Some(s) = args.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
            if let Some(found) = extract_control_text(&parsed) {
                return Some(found);
            }
        }
        return Some(trimmed.to_string());
    }
    let obj = args.as_object()?;
    for key in ["text", "message", "request", "query"] {
        if let Some(s) = obj
            .get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(s.to_string());
        }
    }
    None
}

fn check_agent_wait_error(w: &Value) -> Option<String> {
    let st = w.get("status").and_then(|v| v.as_str()).unwrap_or("");
    let err_txt = w
        .get("error")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if st == "error" {
        return Some(err_txt.unwrap_or_else(|| "OpenClaw tool call failed".to_string()));
    }
    if st == "timeout" {
        let has_terminal_meta = err_txt.is_some()
            || w.get("endedAt").is_some_and(|v| !v.is_null())
            || w.get("aborted").and_then(|v| v.as_bool()) == Some(true)
            || w.get("yielded").and_then(|v| v.as_bool()) == Some(true)
            || w.get("stopReason")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.trim().is_empty());
        if has_terminal_meta {
            return Some(err_txt.unwrap_or_else(|| "OpenClaw tool call timed out".to_string()));
        }
    }
    None
}

// Keep unused VecDeque lint quiet if unused on non-macos
#[allow(dead_code)]
fn _unused_placeholder(_: VecDeque<u8>) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_control_progress_without_a_run_is_settled() {
        let no_run = json!({
            "name": "openclaw_agent_control",
            "result": { "ok": false, "mode": "steer", "active": false, "reason": "no_active_run" }
        });
        assert!(OpenClawVoiceEngine::is_settled_agent_control(&no_run));

        let steered = json!({
            "name": "openclaw_agent_control",
            "result": { "ok": true, "mode": "steer", "active": true, "queued": true }
        });
        assert!(!OpenClawVoiceEngine::is_settled_agent_control(&steered));

        let consult = json!({ "name": "openclaw_agent_consult", "result": { "ok": false } });
        assert!(!OpenClawVoiceEngine::is_settled_agent_control(&consult));
    }
    use hyperdeck_core::paths::AppPaths;
    use hyperdeck_core::traits::IdleSecondsProvider;
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_async;
    use tokio_tungstenite::tungstenite::Message as WsMessage;
    use futures_util::{SinkExt, StreamExt};

    struct FixedIdle;
    impl IdleSecondsProvider for FixedIdle {
        fn idle_seconds(&self) -> f64 {
            120.0
        }
    }

    #[test]
    fn resamples_16k_to_24k_cleanly() {
        let src: Vec<i16> = (0..160).map(|i| (i * 100) as i16).collect();
        let res = resample_pcm16_mono(&src, 16_000, 24_000);
        assert_eq!(res.len(), 240 * 2);
    }

    #[tokio::test]
    async fn realtime_voice_relay_streams_audio_and_interrupts() {
        let dir = std::env::temp_dir().join(format!("hd_oc_voice_{}", uuid::Uuid::new_v4()));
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
        let approvals = crate::approvals::ApprovalStore::new(push.clone());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let saw_cancel = Arc::new(Notify::new());
        let saw_cancel_srv = saw_cancel.clone();

        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(tcp).await.unwrap();
            ws.send(WsMessage::Text(
                json!({
                    "type": "event",
                    "event": "connect.challenge",
                    "payload": { "nonce": "n-v1", "ts": 1_700_000_000_000i64 }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

            let mut sent_talk_events = false;
            while let Some(Ok(WsMessage::Text(txt))) = ws.next().await {
                let doc: Value = serde_json::from_str(&txt).unwrap();
                let id = doc["id"].as_str().unwrap().to_string();
                let method = doc["method"].as_str().unwrap();
                match method {
                    "connect" => {
                        ws.send(WsMessage::Text(
                            json!({
                                "type": "res",
                                "id": id,
                                "ok": true,
                                "payload": { "features": { "capabilities": ["talk-session-close-disposition"] } }
                            })
                            .to_string()
                            .into(),
                        ))
                        .await
                        .unwrap();
                    }
                    "talk.catalog" => {
                        ws.send(WsMessage::Text(
                            json!({ "type": "res", "id": id, "ok": true, "payload": { "modes": ["realtime", "stt-tts"] } })
                                .to_string()
                                .into(),
                        ))
                        .await
                        .unwrap();
                    }
                    "talk.session.create" => {
                        assert_eq!(doc["params"]["mode"], "realtime");
                        assert_eq!(doc["params"]["transport"], "gateway-relay");
                        ws.send(WsMessage::Text(
                            json!({
                                "type": "res",
                                "id": id,
                                "ok": true,
                                "payload": {
                                    "sessionId": "ts-1",
                                    "relaySessionId": "rs-1",
                                    "provider": "openai",
                                    "mode": "realtime",
                                    "transport": "gateway-relay",
                                    "brain": "agent-consult",
                                    "audio": {
                                        "inputEncoding": "pcm16",
                                        "inputSampleRateHz": 24000,
                                        "outputEncoding": "pcm16",
                                        "outputSampleRateHz": 24000
                                    }
                                }
                            })
                            .to_string()
                            .into(),
                        ))
                        .await
                        .unwrap();
                    }
                    "talk.session.appendAudio" => {
                        ws.send(WsMessage::Text(
                            json!({ "type": "res", "id": id, "ok": true, "payload": { "ok": true } })
                                .to_string()
                                .into(),
                        ))
                        .await
                        .unwrap();
                        if !sent_talk_events {
                            sent_talk_events = true;
                            ws.send(WsMessage::Text(
                                json!({
                                    "type": "event",
                                    "event": "talk.event",
                                    "payload": {
                                        "relaySessionId": "rs-1",
                                        "type": "talkEvent",
                                        "talkEvent": {
                                            "id": "e1",
                                            "type": "transcript.done",
                                            "sessionId": "ts-1",
                                            "turnId": "t1",
                                            "seq": 1,
                                            "timestamp": 1,
                                            "mode": "realtime",
                                            "transport": "gateway-relay",
                                            "brain": "agent-consult",
                                            "payload": { "text": "Hello OpenClaw" }
                                        }
                                    }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await
                            .unwrap();
                            let pcm_chunk = vec![10u8; 960];
                            ws.send(WsMessage::Text(
                                json!({
                                    "type": "event",
                                    "event": "talk.event",
                                    "payload": {
                                        "relaySessionId": "rs-1",
                                        "type": "audio",
                                        "audioBase64": B64.encode(&pcm_chunk)
                                    }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await
                            .unwrap();
                        }
                    }
                    "talk.session.cancelOutput" => {
                        ws.send(WsMessage::Text(
                            json!({ "type": "res", "id": id, "ok": true, "payload": { "ok": true, "status": "applied" } })
                                .to_string()
                                .into(),
                        ))
                        .await
                        .unwrap();
                        saw_cancel_srv.notify_one();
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
        cfg.open_claw.voice.enabled = true;
        cfg.open_claw.voice.playback_target = "phone".into();
        cfg_store
            .save(&serde_json::to_string(&cfg).unwrap(), None)
            .unwrap();

        let oc = OpenClawClient::new(&paths, cfg_store.clone(), approvals, push.clone(), Arc::new(FixedIdle));
        let h = oc.clone().spawn();
        for _ in 0..80 {
            if oc.is_connected() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(oc.is_connected());

        let voice = OpenClawVoiceEngine::new(cfg_store, oc.clone(), push);
        let mut ws_rx = voice.subscribe_ws();

        voice
            .start_session(VoiceStartOptions {
                playback_target: Some("phone".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        let mut saw_spurious_closed = false;
        while let Ok(ev) = ws_rx.try_recv() {
            if let VoiceWsOut::Json(txt) = ev {
                if txt.contains("\"session.closed\"") {
                    saw_spurious_closed = true;
                }
            }
        }
        assert!(!saw_spurious_closed, "start_session must not emit session.closed");
        voice.push_pcm16_audio(&vec![42u8; 960]).unwrap();

        let mut got_audio = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Ok(VoiceWsOut::AudioPcm24k(bytes))) =
                tokio::time::timeout(Duration::from_millis(400), ws_rx.recv()).await
            {
                if bytes.len() == 960 {
                    got_audio = true;
                    break;
                }
            }
        }
        assert!(got_audio);
        assert_eq!(voice.status()["turns"][0]["text"], "Hello OpenClaw");

        voice.interrupt(Some("user-tap")).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), saw_cancel.notified())
            .await
            .unwrap();

        voice.stop_session(Some("abort")).await.unwrap();
        oc.stop();
        let _ = h.await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn thinking_recovers_and_hides_tool_names() {
        let dir = std::env::temp_dir().join(format!("hd_oc_think_{}", uuid::Uuid::new_v4()));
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
        let approvals = crate::approvals::ApprovalStore::new(push.clone());
        let oc = OpenClawClient::new(&paths, cfg_store.clone(), approvals, push.clone(), Arc::new(FixedIdle));
        let voice = OpenClawVoiceEngine::new(cfg_store, oc, push);

        {
            let mut g = voice.inner.lock().unwrap();
            g.state = "listening".to_string();
        }

        // Empty transcript must not lock into thinking
        voice
            .handle_talk_event(
                &json!({ "talkEvent": { "type": "transcript.done", "payload": { "text": "   " } } }),
                24_000,
                false,
            )
            .await;
        assert_eq!(voice.status()["state"], "listening");

        // Tool calls set working=true without exposing raw tool names in turns
        voice
            .handle_talk_event(
                &json!({ "talkEvent": { "type": "tool.call", "turnId": "t1", "payload": { "name": "openclaw_agent_consult" } } }),
                24_000,
                false,
            )
            .await;
        assert_eq!(voice.status()["state"], "thinking");
        assert_eq!(voice.status()["working"], true);
        assert!(voice.status()["turns"].as_array().unwrap().is_empty());

        // Tool error recovers cleanly back out of thinking
        voice
            .handle_talk_event(
                &json!({ "talkEvent": { "type": "tool.error", "turnId": "t1", "payload": { "name": "openclaw_agent_consult" } } }),
                24_000,
                false,
            )
            .await;
        assert_eq!(voice.status()["working"], false);
        assert_ne!(voice.status()["state"], "thinking");

        // Text-only response (output.text.done without audio) exits thinking cleanly
        voice
            .handle_talk_event(
                &json!({ "talkEvent": { "type": "transcript.done", "turnId": "t2", "payload": { "text": "Hello" } } }),
                24_000,
                false,
            )
            .await;
        assert_eq!(voice.status()["state"], "thinking");
        voice
            .handle_talk_event(
                &json!({ "talkEvent": { "type": "output.text.done", "turnId": "t2", "payload": { "text": "Hi!" } } }),
                24_000,
                false,
            )
            .await;
        assert_ne!(voice.status()["state"], "thinking");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn relay_tool_call_runs_consult_and_submits_tool_result() {
        let dir = std::env::temp_dir().join(format!("hd_oc_tool_{}", uuid::Uuid::new_v4()));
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
        let approvals = crate::approvals::ApprovalStore::new(push.clone());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let submitted = Arc::new(Mutex::new(None::<Value>));
        let submitted_srv = submitted.clone();
        let saw_submit = Arc::new(Notify::new());
        let saw_submit_srv = saw_submit.clone();

        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(tcp).await.unwrap();
            ws.send(WsMessage::Text(
                json!({
                    "type": "event",
                    "event": "connect.challenge",
                    "payload": { "nonce": "n-t1", "ts": 1_700_000_000_000i64 }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

            while let Some(Ok(WsMessage::Text(txt))) = ws.next().await {
                let doc: Value = serde_json::from_str(&txt).unwrap();
                let id = doc["id"].as_str().unwrap().to_string();
                let method = doc["method"].as_str().unwrap();
                match method {
                    "connect" => {
                        ws.send(WsMessage::Text(
                            json!({
                                "type": "res",
                                "id": id,
                                "ok": true,
                                "payload": { "features": { "capabilities": ["talk-session-close-disposition"] } }
                            })
                            .to_string()
                            .into(),
                        ))
                        .await
                        .unwrap();
                    }
                    "talk.catalog" => {
                        ws.send(WsMessage::Text(
                            json!({ "type": "res", "id": id, "ok": true, "payload": { "modes": ["realtime"] } })
                                .to_string()
                                .into(),
                        ))
                        .await
                        .unwrap();
                    }
                    "talk.session.create" => {
                        ws.send(WsMessage::Text(
                            json!({
                                "type": "res",
                                "id": id,
                                "ok": true,
                                "payload": {
                                    "sessionId": "rs-consult",
                                    "relaySessionId": "rs-consult",
                                    "provider": "google",
                                    "mode": "realtime",
                                    "transport": "gateway-relay",
                                    "brain": "agent-consult"
                                }
                            })
                            .to_string()
                            .into(),
                        ))
                        .await
                        .unwrap();
                    }
                    "talk.client.toolCall" => {
                        assert_eq!(doc["params"]["relaySessionId"], "rs-consult");
                        assert_eq!(doc["params"]["name"], "openclaw_agent_consult");
                        ws.send(WsMessage::Text(
                            json!({
                                "type": "res",
                                "id": id,
                                "ok": true,
                                "payload": {
                                    "runId": "run-consult-1",
                                    "idempotencyKey": "idk-1",
                                    "agentId": "main",
                                    "agentSessionKey": "agent:main:main"
                                }
                            })
                            .to_string()
                            .into(),
                        ))
                        .await
                        .unwrap();
                        ws.send(WsMessage::Text(
                            json!({
                                "type": "event",
                                "event": "chat",
                                "payload": {
                                    "runId": "run-consult-1",
                                    "sessionKey": "agent:main:main",
                                    "state": "final",
                                    "message": {
                                        "role": "assistant",
                                        "content": [{ "type": "text", "text": "You have 2 pending tasks today." }]
                                    }
                                }
                            })
                            .to_string()
                            .into(),
                        ))
                        .await
                        .unwrap();
                    }
                    "talk.session.submitToolResult" => {
                        *submitted_srv.lock().unwrap() = Some(doc["params"].clone());
                        ws.send(WsMessage::Text(
                            json!({ "type": "res", "id": id, "ok": true, "payload": { "ok": true } })
                                .to_string()
                                .into(),
                        ))
                        .await
                        .unwrap();
                        saw_submit_srv.notify_one();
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
        cfg.open_claw.voice.enabled = true;
        cfg_store
            .save(&serde_json::to_string(&cfg).unwrap(), None)
            .unwrap();

        let oc = OpenClawClient::new(&paths, cfg_store.clone(), approvals, push.clone(), Arc::new(FixedIdle));
        let h = oc.clone().spawn();
        for _ in 0..80 {
            if oc.is_connected() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(oc.is_connected());

        let voice = OpenClawVoiceEngine::new(cfg_store, oc.clone(), push);
        voice
            .start_session(VoiceStartOptions {
                mode: Some("realtime".into()),
                playback_target: Some("phone".into()),
                ..Default::default()
            })
            .await
            .unwrap();

        voice
            .handle_talk_event(
                &json!({
                    "relaySessionId": "rs-consult",
                    "type": "toolCall",
                    "callId": "call-1",
                    "name": "openclaw_agent_consult",
                    "args": { "question": "What tasks are pending today?" }
                }),
                24_000,
                false,
            )
            .await;

        tokio::time::timeout(Duration::from_secs(3), saw_submit.notified())
            .await
            .unwrap();
        let params = submitted.lock().unwrap().clone().unwrap();
        assert_eq!(params["sessionId"], "rs-consult");
        assert_eq!(params["callId"], "call-1");
        assert_eq!(params["result"]["result"], "You have 2 pending tasks today.");

        voice.stop_session(Some("abort")).await.unwrap();
        oc.stop();
        let _ = h.await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}

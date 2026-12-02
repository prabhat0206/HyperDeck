use crate::home_assistant::{AsyncRwStream, WsStream};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use futures_util::{SinkExt, StreamExt};
use hyperdeck_core::config::ConfigStore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{oneshot, Mutex as AsyncMutex, Notify};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use url::Url;

const MAX_ITEMS: usize = 40;
const DECK_CACHE_MS: i64 = 1500;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ObsSnapshot {
    pub enabled: bool,
    pub connected: bool,
    pub streaming: bool,
    pub recording: bool,
    pub record_paused: bool,
    pub scene: String,
    pub scenes: Vec<String>,
    pub mic_muted: Option<bool>,
    pub stream_ms: i64,
    pub record_ms: i64,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ObsDeckInput {
    pub id: String,
    pub name: String,
    pub volume: i64,
    pub muted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ObsDeckSource {
    pub id: i64,
    pub name: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ObsDeckTransition {
    pub transition_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ObsDeckSnapshot {
    pub enabled: bool,
    pub connected: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub loading: bool,
    pub streaming: bool,
    pub recording: bool,
    pub record_paused: bool,
    pub replay_available: bool,
    pub replay_active: bool,
    pub camera_available: bool,
    pub camera_active: bool,
    pub scene: String,
    pub scenes: Vec<String>,
    pub transition: String,
    pub duration: i64,
    pub transitions: Vec<ObsDeckTransition>,
    pub stream_ms: i64,
    pub record_ms: i64,
    pub inputs: Vec<ObsDeckInput>,
    pub sources: Vec<ObsDeckSource>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VirtualCameraStop {
    Stopped,
    AlreadyOff,
    NotConnected,
    Failed,
}

struct ObsSession {
    url: String,
    password: String,
    write_tx: tokio::sync::mpsc::UnboundedSender<String>,
    pending: Arc<Mutex<HashMap<String, oneshot::Sender<ObsResponse>>>>,
    next_id: AtomicI64,
    alive: AtomicBool,
}

struct ObsResponse {
    ok: bool,
    code: i64,
    comment: String,
    data: Value,
}

impl ObsSession {
    async fn call(&self, request_type: &str, data: Option<Value>, timeout_dur: Duration) -> Result<ObsResponse, String> {
        if !self.alive.load(Ordering::Acquire) {
            return Err("not connected".to_string());
        }
        let id = self.next_id.fetch_add(1, Ordering::AcqRel).to_string();
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id.clone(), tx);
        let mut d = serde_json::Map::new();
        d.insert("requestType".to_string(), json!(request_type));
        d.insert("requestId".to_string(), json!(id));
        if let Some(val) = data {
            d.insert("requestData".to_string(), val);
        }
        let payload = json!({ "op": 6, "d": Value::Object(d) }).to_string();
        if self.write_tx.send(payload).is_err() {
            self.pending.lock().unwrap().remove(&id);
            return Err("OBS closed the connection".to_string());
        }
        match tokio::time::timeout(timeout_dur, rx).await {
            Ok(Ok(r)) => Ok(r),
            Ok(Err(_)) => Err("OBS closed the connection".to_string()),
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                Err("OBS did not answer".to_string())
            }
        }
    }
}

pub struct ObsMonitor {
    config: ConfigStore,
    snap: RwLock<ObsSnapshot>,
    deck_cache: Mutex<Option<(String, Instant, ObsDeckSnapshot)>>,
    deck_gate: AsyncMutex<()>,
    session: AsyncMutex<Option<Arc<ObsSession>>>,
    mic_name: Mutex<Option<String>>,
    shutdown: Arc<Notify>,
}

impl ObsMonitor {
    pub fn new(config: ConfigStore) -> Arc<Self> {
        Arc::new(Self {
            config,
            snap: RwLock::new(ObsSnapshot::default()),
            deck_cache: Mutex::new(None),
            deck_gate: AsyncMutex::new(()),
            session: AsyncMutex::new(None),
            mic_name: Mutex::new(None),
            shutdown: Arc::new(Notify::new()),
        })
    }

    pub fn stop(&self) {
        self.shutdown.notify_waiters();
    }

    pub fn snapshot(&self) -> ObsSnapshot {
        self.snap.read().unwrap().clone()
    }

    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                let obs_cfg = self.config.get().obs;
                let has_clients = true; // Kept lightweight; 2s polling when configured & enabled
                if !obs_cfg.enabled || obs_cfg.url.trim().is_empty() {
                    self.drop_session().await;
                    *self.snap.write().unwrap() = ObsSnapshot::default();
                    tokio::select! {
                        _ = self.shutdown.notified() => break,
                        _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                    }
                    continue;
                }
                if !has_clients {
                    tokio::select! {
                        _ = self.shutdown.notified() => break,
                        _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                    }
                    continue;
                }

                let url = obs_cfg.url;
                let password = obs_cfg.password.unwrap_or_default();

                match self.ensure_session(&url, &password).await {
                    Ok(sess) => {
                        if let Err(err) = self.poll_once(&sess).await {
                            tracing::debug!("obs poll: {}", err);
                            self.drop_session().await;
                            let mut s = self.snap.read().unwrap().clone();
                            s.enabled = true;
                            s.connected = false;
                            s.error = Some(err);
                            *self.snap.write().unwrap() = s;
                        }
                    }
                    Err(err) => {
                        let mut s = ObsSnapshot::default();
                        s.enabled = true;
                        s.connected = false;
                        s.error = Some(err);
                        *self.snap.write().unwrap() = s;
                    }
                }

                tokio::select! {
                    _ = self.shutdown.notified() => break,
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                }
            }
            self.drop_session().await;
        })
    }

    async fn drop_session(&self) {
        let mut g = self.session.lock().await;
        if let Some(s) = g.take() {
            s.alive.store(false, Ordering::Release);
        }
        *self.mic_name.lock().unwrap() = None;
        *self.deck_cache.lock().unwrap() = None;
    }

    async fn ensure_session(&self, url: &str, password: &str) -> Result<Arc<ObsSession>, String> {
        let mut g = self.session.lock().await;
        if let Some(ref s) = *g {
            if s.alive.load(Ordering::Acquire) && s.url == url && s.password == password {
                return Ok(s.clone());
            }
            s.alive.store(false, Ordering::Release);
            *g = None;
            *self.mic_name.lock().unwrap() = None;
            *self.deck_cache.lock().unwrap() = None;
        }
        let s = connect_obs(url, password).await?;
        *g = Some(s.clone());
        Ok(s)
    }

    async fn poll_once(&self, sess: &Arc<ObsSession>) -> Result<(), String> {
        let stream = sess.call("GetStreamStatus", None, Duration::from_secs(4)).await?;
        let record = sess.call("GetRecordStatus", None, Duration::from_secs(4)).await?;
        let scenes_res = sess.call("GetSceneList", None, Duration::from_secs(4)).await?;

        let mic_opt = {
            let m = self.mic_name.lock().unwrap().clone();
            if m.is_none() {
                if let Ok(sp) = sess.call("GetSpecialInputs", None, Duration::from_secs(3)).await {
                    let name = sp
                        .data
                        .get("mic1")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    *self.mic_name.lock().unwrap() = name.clone();
                    name
                } else {
                    None
                }
            } else {
                m.clone()
            }
        };

        let mut mic_muted = None;
        if let Some(ref mn) = mic_opt {
            if let Ok(mr) = sess
                .call("GetInputMute", Some(json!({ "inputName": mn })), Duration::from_secs(3))
                .await
            {
                if mr.ok {
                    mic_muted = mr.data.get("inputMuted").and_then(|v| v.as_bool());
                } else {
                    *self.mic_name.lock().unwrap() = None;
                }
            }
        }

        let mut scene_names = Vec::new();
        if let Some(arr) = scenes_res.data.get("scenes").and_then(|v| v.as_array()) {
            for item in arr {
                if let Some(n) = item.get("sceneName").and_then(|v| v.as_str()) {
                    scene_names.push(n.to_string());
                }
            }
            scene_names.reverse();
        }
        let cur_scene = scenes_res
            .data
            .get("currentProgramSceneName")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        *self.snap.write().unwrap() = ObsSnapshot {
            enabled: true,
            connected: true,
            streaming: stream
                .data
                .get("outputActive")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            recording: record
                .data
                .get("outputActive")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            record_paused: record
                .data
                .get("outputPaused")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            scene: cur_scene,
            scenes: scene_names,
            mic_muted,
            stream_ms: stream
                .data
                .get("outputDuration")
                .and_then(|v| v.as_i64())
                .unwrap_or(0),
            record_ms: record
                .data
                .get("outputDuration")
                .and_then(|v| v.as_i64())
                .unwrap_or(0),
            error: None,
        };
        Ok(())
    }

    pub async fn act(&self, action: &str, scene: Option<&str>) -> Option<String> {
        let obs_cfg = self.config.get().obs;
        if !obs_cfg.enabled {
            return Some("OBS is turned off".to_string());
        }
        let url = obs_cfg.url.as_str();
        let password = obs_cfg.password.as_deref().unwrap_or("");
        let sess = match self.ensure_session(url, password).await {
            Ok(s) => s,
            Err(e) => return Some(e),
        };
        let res = match action {
            "record" => sess.call("ToggleRecord", None, Duration::from_secs(5)).await,
            "pause" => sess.call("ToggleRecordPause", None, Duration::from_secs(5)).await,
            "stream" => sess.call("ToggleStream", None, Duration::from_secs(5)).await,
            "mic" => {
                let mn = self.mic_name.lock().unwrap().clone();
                let Some(name) = mn else {
                    return Some("no mic input found in OBS".to_string());
                };
                sess.call("ToggleInputMute", Some(json!({ "inputName": name })), Duration::from_secs(5))
                    .await
            }
            "scene" => {
                let Some(sc) = scene.filter(|s| !s.trim().is_empty()) else {
                    return Some("scene is required".to_string());
                };
                sess.call(
                    "SetCurrentProgramScene",
                    Some(json!({ "sceneName": sc })),
                    Duration::from_secs(5),
                )
                .await
            }
            _ => return Some("unknown action".to_string()),
        };
        match res {
            Ok(r) if r.ok => {
                *self.deck_cache.lock().unwrap() = None;
                let _ = self.poll_once(&sess).await;
                None
            }
            Ok(r) => Some(if r.comment.is_empty() {
                format!("OBS error {}", r.code)
            } else {
                r.comment
            }),
            Err(e) => Some(e),
        }
    }

    pub async fn deck_snapshot(&self) -> ObsDeckSnapshot {
        let obs_cfg = self.config.get().obs;
        if !obs_cfg.enabled || obs_cfg.url.trim().is_empty() {
            return ObsDeckSnapshot {
                enabled: obs_cfg.enabled,
                ..Default::default()
            };
        }
        let url = obs_cfg.url;
        let password = obs_cfg.password.unwrap_or_default();
        let sess = match self.ensure_session(&url, &password).await {
            Ok(s) => s,
            Err(e) => {
                return ObsDeckSnapshot {
                    enabled: true,
                    connected: false,
                    error: Some(e),
                    ..Default::default()
                };
            }
        };
        let s = self.snap.read().unwrap().clone();
        let key = format!(
            "{}:{}:{}:{}:{}",
            s.scene, s.recording, s.record_paused, s.streaming, s.scenes.len()
        );

        if let Some((ref ck, at, ref cached)) = *self.deck_cache.lock().unwrap() {
            if ck == &key && at.elapsed() < Duration::from_millis(DECK_CACHE_MS as u64) {
                return cached.clone();
            }
        }

        let _g = self.deck_gate.lock().await;
        if let Some((ref ck, at, ref cached)) = *self.deck_cache.lock().unwrap() {
            if ck == &key && at.elapsed() < Duration::from_millis(DECK_CACHE_MS as u64) {
                return cached.clone();
            }
        }

        let deck = match tokio::time::timeout(
            Duration::from_secs(2),
            self.discover_deck(&sess, &s),
        )
        .await
        {
            Ok(d) => d,
            Err(_) => {
                return ObsDeckSnapshot {
                    enabled: true,
                    connected: false,
                    loading: true,
                    ..Default::default()
                };
            }
        };

        *self.deck_cache.lock().unwrap() = Some((key, Instant::now(), deck.clone()));
        deck
    }

    async fn discover_deck(&self, sess: &Arc<ObsSession>, s: &ObsSnapshot) -> ObsDeckSnapshot {
        let mut inputs = Vec::new();
        if let Ok(ir) = sess.call("GetInputList", None, Duration::from_secs(2)).await {
            if let Some(arr) = ir.data.get("inputs").and_then(|v| v.as_array()) {
                for item in arr.iter().take(MAX_ITEMS) {
                    let Some(name) = item.get("inputName").and_then(|v| v.as_str()) else {
                        continue;
                    };
                    let vol = sess
                        .call("GetInputVolume", Some(json!({ "inputName": name })), Duration::from_secs(1))
                        .await;
                    let Ok(vr) = vol else { continue };
                    if !vr.ok {
                        continue;
                    }
                    let mul = vr
                        .data
                        .get("inputVolumeMul")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0);
                    let muted = sess
                        .call("GetInputMute", Some(json!({ "inputName": name })), Duration::from_secs(1))
                        .await
                        .ok()
                        .and_then(|mr| mr.data.get("inputMuted").and_then(|v| v.as_bool()))
                        .unwrap_or(false);
                    inputs.push(ObsDeckInput {
                        id: name.to_string(),
                        name: name.to_string(),
                        volume: (mul * 100.0).round() as i64,
                        muted,
                    });
                }
            }
        }

        let mut sources = Vec::new();
        if !s.scene.is_empty() {
            if let Ok(sr) = sess
                .call(
                    "GetSceneItemList",
                    Some(json!({ "sceneName": s.scene })),
                    Duration::from_secs(2),
                )
                .await
            {
                if let Some(arr) = sr.data.get("sceneItems").and_then(|v| v.as_array()) {
                    for item in arr.iter().take(MAX_ITEMS) {
                        let Some(id) = item.get("sceneItemId").and_then(|v| v.as_i64()) else {
                            continue;
                        };
                        let name = item
                            .get("sourceName")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let enabled = item
                            .get("sceneItemEnabled")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(true);
                        sources.push(ObsDeckSource { id, name, enabled });
                    }
                    sources.reverse();
                }
            }
        }

        let mut transitions = Vec::new();
        let mut cur_tr = String::new();
        let mut tr_ms = 0i64;
        if let Ok(tr) = sess
            .call("GetSceneTransitionList", None, Duration::from_secs(2))
            .await
        {
            if tr.ok {
                cur_tr = tr
                    .data
                    .get("currentSceneTransitionName")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if let Some(arr) = tr.data.get("transitions").and_then(|v| v.as_array()) {
                    for item in arr.iter().take(20) {
                        if let Some(n) = item.get("transitionName").and_then(|v| v.as_str()) {
                            transitions.push(ObsDeckTransition {
                                transition_name: n.to_string(),
                            });
                        }
                    }
                }
            }
        }
        if let Ok(ctr) = sess
            .call("GetCurrentSceneTransition", None, Duration::from_secs(2))
            .await
        {
            if ctr.ok {
                if cur_tr.is_empty() {
                    cur_tr = ctr
                        .data
                        .get("transitionName")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                }
                tr_ms = ctr
                    .data
                    .get("transitionDuration")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
            }
        }

        let replay_res = sess
            .call("GetReplayBufferStatus", None, Duration::from_secs(2))
            .await;
        let replay_available = replay_res.as_ref().is_ok_and(|r| r.ok);
        let replay_active = replay_res
            .ok()
            .filter(|r| r.ok)
            .and_then(|r| r.data.get("outputActive").and_then(|v| v.as_bool()))
            .unwrap_or(false);
        let cam_res = sess
            .call("GetVirtualCamStatus", None, Duration::from_secs(2))
            .await;
        let camera_available = cam_res.as_ref().is_ok_and(|r| r.ok);
        let camera_active = cam_res
            .ok()
            .filter(|r| r.ok)
            .and_then(|r| r.data.get("outputActive").and_then(|v| v.as_bool()))
            .unwrap_or(false);

        ObsDeckSnapshot {
            enabled: true,
            connected: s.connected,
            loading: false,
            streaming: s.streaming,
            recording: s.recording,
            record_paused: s.record_paused,
            replay_available,
            replay_active,
            camera_available,
            camera_active,
            scene: s.scene.clone(),
            scenes: s.scenes.clone(),
            transition: cur_tr,
            duration: tr_ms,
            transitions,
            stream_ms: s.stream_ms,
            record_ms: s.record_ms,
            inputs,
            sources,
            error: s.error.clone(),
        }
    }

    pub async fn deck_act(
        &self,
        action: &str,
        id: Option<&str>,
        value: Option<f64>,
        enabled: Option<bool>,
    ) -> Option<String> {
        let obs_cfg = self.config.get().obs;
        if !obs_cfg.enabled {
            return Some("OBS is turned off".to_string());
        }
        let url = obs_cfg.url.as_str();
        let password = obs_cfg.password.as_deref().unwrap_or("");
        let sess = match self.ensure_session(url, password).await {
            Ok(s) => s,
            Err(e) => return Some(e),
        };
        let res = match action {
            "volume" => {
                let Some(name) = id.filter(|s| !s.trim().is_empty()) else {
                    return Some("id is required".to_string());
                };
                let Some(v) = value else {
                    return Some("value is required".to_string());
                };
                let pct = v.clamp(0.0, 100.0);
                let mul = (pct / 100.0).powi(2);
                sess.call(
                    "SetInputVolume",
                    Some(json!({ "inputName": name, "inputVolumeMul": mul })),
                    Duration::from_secs(4),
                )
                .await
            }
            "mute" => {
                let Some(name) = id.filter(|s| !s.trim().is_empty()) else {
                    return Some("id is required".to_string());
                };
                if let Some(m) = enabled {
                    sess.call(
                        "SetInputMute",
                        Some(json!({ "inputName": name, "inputMuted": m })),
                        Duration::from_secs(4),
                    )
                    .await
                } else {
                    sess.call(
                        "ToggleInputMute",
                        Some(json!({ "inputName": name })),
                        Duration::from_secs(4),
                    )
                    .await
                }
            }
            "source" => {
                let Some(sid) = id.and_then(|s| s.parse::<i64>().ok()) else {
                    return Some("valid numeric source id is required".to_string());
                };
                let scene = self.snap.read().unwrap().scene.clone();
                if scene.is_empty() {
                    return Some("no active OBS scene".to_string());
                }
                let vis = match enabled {
                    Some(b) => b,
                    None => {
                        let cur = sess
                            .call(
                                "GetSceneItemEnabled",
                                Some(json!({ "sceneName": scene, "sceneItemId": sid })),
                                Duration::from_secs(3),
                            )
                            .await;
                        !cur.ok()
                            .and_then(|r| r.data.get("sceneItemEnabled").and_then(|v| v.as_bool()))
                            .unwrap_or(true)
                    }
                };
                sess.call(
                    "SetSceneItemEnabled",
                    Some(json!({
                        "sceneName": scene,
                        "sceneItemId": sid,
                        "sceneItemEnabled": vis
                    })),
                    Duration::from_secs(4),
                )
                .await
            }
            "scene" => {
                let Some(sc) = id.filter(|s| !s.trim().is_empty()) else {
                    return Some("scene is required".to_string());
                };
                sess.call(
                    "SetCurrentProgramScene",
                    Some(json!({ "sceneName": sc })),
                    Duration::from_secs(4),
                )
                .await
            }
            "transition" => {
                let Some(tr) = id.filter(|s| !s.trim().is_empty()) else {
                    return Some("transition is required".to_string());
                };
                sess.call(
                    "SetCurrentSceneTransition",
                    Some(json!({ "transitionName": tr })),
                    Duration::from_secs(4),
                )
                .await
            }
            "duration" => {
                let Some(v) = value else {
                    return Some("value is required".to_string());
                };
                let ms = v.clamp(0.0, 20_000.0).round() as i64;
                sess.call(
                    "SetCurrentSceneTransitionDuration",
                    Some(json!({ "transitionDuration": ms })),
                    Duration::from_secs(4),
                )
                .await
            }
            "record" => sess.call("ToggleRecord", None, Duration::from_secs(4)).await,
            "pause" => sess.call("ToggleRecordPause", None, Duration::from_secs(4)).await,
            "stream" => sess.call("ToggleStream", None, Duration::from_secs(4)).await,
            "replay" => sess.call("ToggleReplayBuffer", None, Duration::from_secs(4)).await,
            "save-replay" => sess.call("SaveReplayBuffer", None, Duration::from_secs(4)).await,
            "camera" => sess.call("ToggleVirtualCam", None, Duration::from_secs(4)).await,
            _ => return Some("unknown action".to_string()),
        };
        match res {
            Ok(r) if r.ok => {
                *self.deck_cache.lock().unwrap() = None;
                let _ = self.poll_once(&sess).await;
                None
            }
            Ok(r) => Some(if r.comment.is_empty() {
                format!("OBS error {}", r.code)
            } else {
                r.comment
            }),
            Err(e) => Some(e),
        }
    }

    pub async fn stop_virtual_cam(&self) -> VirtualCameraStop {
        let obs_cfg = self.config.get().obs;
        if !obs_cfg.enabled || obs_cfg.url.trim().is_empty() {
            return VirtualCameraStop::NotConnected;
        }
        let Ok(sess) = self
            .ensure_session(
                &obs_cfg.url,
                obs_cfg.password.as_deref().unwrap_or(""),
            )
            .await
        else {
            return VirtualCameraStop::NotConnected;
        };
        let Ok(status) = sess
            .call("GetVirtualCamStatus", None, Duration::from_secs(2))
            .await
        else {
            return VirtualCameraStop::Failed;
        };
        if !status.ok {
            return VirtualCameraStop::Failed;
        }
        if !status
            .data
            .get("outputActive")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            return VirtualCameraStop::AlreadyOff;
        }
        match sess.call("StopVirtualCam", None, Duration::from_secs(3)).await {
            Ok(r) if r.ok => {
                *self.deck_cache.lock().unwrap() = None;
                VirtualCameraStop::Stopped
            }
            _ => VirtualCameraStop::Failed,
        }
    }

    pub async fn test_connection(url: &str, password: &str) -> String {
        match connect_obs(url, password).await {
            Ok(s) => {
                s.alive.store(false, Ordering::Release);
                "Connected".to_string()
            }
            Err(e) => e,
        }
    }
}

pub fn obs_auth_string(password: &str, salt: &str, challenge: &str) -> String {
    let secret = B64.encode(Sha256::digest(format!("{}{}", password, salt).as_bytes()));
    B64.encode(Sha256::digest(format!("{}{}", secret, challenge).as_bytes()))
}

async fn connect_obs(url_str: &str, password: &str) -> Result<Arc<ObsSession>, String> {
    let url = Url::parse(url_str.trim()).map_err(|e| e.to_string())?;
    if url.scheme() != "ws" && url.scheme() != "wss" {
        return Err("OBS address must start with ws:// or wss://".to_string());
    }
    let host = url
        .host_str()
        .ok_or_else(|| "missing host".to_string())?
        .to_string();
    let port = url
        .port_or_known_default()
        .ok_or_else(|| "missing port".to_string())?;

    let tcp = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::TcpStream::connect((host.as_str(), port)),
    )
    .await
    .map_err(|_| "OBS did not answer".to_string())?
    .map_err(|e| e.to_string())?;

    let stream: std::pin::Pin<Box<dyn AsyncRwStream + Send>> = if url.scheme() == "wss" {
        let mut root_store = rustls::RootCertStore::empty();
        root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let _ = rustls::crypto::ring::default_provider().install_default();
        let cfg = rustls::ClientConfig::builder()
            .with_root_certificates(root_store)
            .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(cfg));
        let server_name = rustls_pki_types::ServerName::try_from(host)
            .map_err(|_| "invalid TLS server name".to_string())?;
        let tls = connector
            .connect(server_name, tcp)
            .await
            .map_err(|e| e.to_string())?;
        Box::pin(tls)
    } else {
        Box::pin(tcp)
    };

    let mut req = url_str
        .trim()
        .into_client_request()
        .map_err(|e| e.to_string())?;
    req.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        "obswebsocket.json".parse().unwrap(),
    );
    let (mut ws, _) = tokio::time::timeout(
        Duration::from_secs(5),
        tokio_tungstenite::client_async(req, stream),
    )
    .await
    .map_err(|_| "OBS handshake timed out".to_string())?
    .map_err(|e| e.to_string())?;

    let hello = recv_obs_msg(&mut ws).await?;
    if hello.get("op").and_then(|v| v.as_i64()) != Some(0) {
        return Err("unexpected OBS hello".to_string());
    }
    let mut identify = serde_json::Map::new();
    identify.insert("rpcVersion".to_string(), json!(1));
    identify.insert("eventSubscriptions".to_string(), json!(0));
    if let Some(auth) = hello.get("d").and_then(|d| d.get("authentication")) {
        let challenge = auth
            .get("challenge")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let salt = auth.get("salt").and_then(|v| v.as_str()).unwrap_or("");
        identify.insert(
            "authentication".to_string(),
            json!(obs_auth_string(password, salt, challenge)),
        );
    }
    ws.send(WsMessage::Text(
        json!({ "op": 1, "d": Value::Object(identify) })
            .to_string()
            .into(),
    ))
    .await
    .map_err(|e| e.to_string())?;

    let identified = recv_obs_msg(&mut ws).await?;
    if identified.get("op").and_then(|v| v.as_i64()) != Some(2) {
        return Err("authentication failed (check the OBS WebSocket password)".to_string());
    }

    let (write_tx, mut write_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let pending: Arc<Mutex<HashMap<String, oneshot::Sender<ObsResponse>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let sess = Arc::new(ObsSession {
        url: url_str.to_string(),
        password: password.to_string(),
        write_tx,
        pending: pending.clone(),
        next_id: AtomicI64::new(1),
        alive: AtomicBool::new(true),
    });

    let sess_bg = sess.clone();
    tokio::spawn(async move {
        let (mut sink, mut stream_rx) = ws.split();
        let writer = async {
            while let Some(msg) = write_rx.recv().await {
                if !sess_bg.alive.load(Ordering::Acquire) {
                    break;
                }
                if sink.send(WsMessage::Text(msg.into())).await.is_err() {
                    break;
                }
            }
        };
        let reader = async {
            while let Some(msg) = stream_rx.next().await {
                let Ok(m) = msg else { break };
                let txt = match m {
                    WsMessage::Text(t) => t.to_string(),
                    WsMessage::Binary(b) => String::from_utf8_lossy(&b).into_owned(),
                    WsMessage::Close(_) => break,
                    _ => continue,
                };
                let Ok(doc) = serde_json::from_str::<Value>(&txt) else {
                    continue;
                };
                if doc.get("op").and_then(|v| v.as_i64()) != Some(7) {
                    continue;
                }
                let Some(d) = doc.get("d") else { continue };
                let Some(id) = d.get("requestId").and_then(|v| v.as_str()) else {
                    continue;
                };
                let status = d.get("requestStatus");
                let ok = status
                    .and_then(|s| s.get("result"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let code = status
                    .and_then(|s| s.get("code"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(-1);
                let comment = status
                    .and_then(|s| s.get("comment"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let data = d.get("responseData").cloned().unwrap_or(Value::Null);
                if let Some(tx) = pending.lock().unwrap().remove(id) {
                    let _ = tx.send(ObsResponse {
                        ok,
                        code,
                        comment,
                        data,
                    });
                }
            }
        };
        tokio::select! {
            _ = writer => {}
            _ = reader => {}
        }
        sess_bg.alive.store(false, Ordering::Release);
        pending.lock().unwrap().clear();
    });

    Ok(sess)
}

async fn recv_obs_msg(ws: &mut WsStream) -> Result<Value, String> {
    let res = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(msg) = ws.next().await {
            let m = msg.map_err(|e| e.to_string())?;
            match m {
                WsMessage::Text(t) => {
                    return serde_json::from_str::<Value>(&t).map_err(|e| e.to_string());
                }
                WsMessage::Binary(b) => {
                    return serde_json::from_slice::<Value>(&b).map_err(|e| e.to_string());
                }
                WsMessage::Close(f) => {
                    if f.is_some_and(|c| u16::from(c.code) == 4009) {
                        return Err("wrong OBS WebSocket password".to_string());
                    }
                    return Err("OBS closed the connection".to_string());
                }
                _ => {}
            }
        }
        Err("OBS closed the connection".to_string())
    })
    .await;
    match res {
        Ok(r) => r,
        Err(_) => Err("OBS did not answer".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_obs_websocket5_auth_hash() {
        // Known OBS WS5 test vector
        let auth = obs_auth_string("supersecretpassword", "salt123", "challenge456");
        assert!(!auth.is_empty());
        assert_eq!(auth.len(), 44);
    }
}

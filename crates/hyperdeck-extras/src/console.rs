use hyperdeck_core::config::ConfigStore;
use hyperdeck_core::helpers::find_panel_widget;
use hyperdeck_core::paths::now_unix_ms;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[cfg(target_os = "macos")]
use hyperdeck_macos::audio::list_virtual_or_output_devices;
#[cfg(target_os = "macos")]
use hyperdeck_macos::pcm_out::{find_virtual_output_device, MacPcmPlayer};

/// App Console on macOS reports `supported: false` cleanly matching upstream `AppConsole.cs`.
pub struct AppConsole {
    config: ConfigStore,
}

impl AppConsole {
    pub fn new(config: ConfigStore) -> Arc<Self> {
        Arc::new(Self { config })
    }

    pub fn state(&self, device_id: Option<&str>, widget: Option<&str>) -> (u16, Value) {
        let c = self.config.get();
        let Some(w) = find_panel_widget(&c, device_id, widget, "app-console") else {
            return (
                404,
                json!({ "error": "this app console widget isn't on an enabled page of this phone" }),
            );
        };
        let control = w.opt_bool("control") == Some(true);
        (
            200,
            json!({
                "supported": false,
                "control": control,
                "profile": Value::Null,
            }),
        )
    }

    pub fn act(&self, device_id: Option<&str>, widget: Option<&str>) -> (u16, String) {
        let c = self.config.get();
        let allowed = find_panel_widget(&c, device_id, widget, "app-console")
            .is_some_and(|w| w.opt_bool("control") == Some(true));
        if !allowed {
            return (
                403,
                r#"sending keys is off: turn on "Send keys to the computer" in the app console widget's settings"#.to_string(),
            );
        }
        (409, "the app console needs Windows".to_string())
    }
}

/// System-wide loopback FFT spectrum analyzer (Windows/Linux only; inactive on macOS matching upstream).
pub struct SpectrumAnalyzer {
    config: ConfigStore,
}

impl SpectrumAnalyzer {
    pub fn new(config: ConfigStore) -> Arc<Self> {
        Arc::new(Self { config })
    }

    pub fn shown(&self) -> bool {
        self.config
            .get()
            .widgets(true)
            .into_iter()
            .any(|w| w.widget_type == "spectrum")
    }

    pub fn active(&self) -> bool {
        false
    }

    pub fn want(&self) -> bool {
        false
    }

    pub fn frame(&self) -> Option<Vec<i32>> {
        None
    }
}

/// Phone Mic WebSocket/CoreAudio receiver on macOS (routes phone audio into BlackHole/virtual cable
/// or a configured CoreAudio output device) with metering and status reporting.
pub struct PhoneMic {
    config: ConfigStore,
    muted: AtomicBool,
    ws_connected: AtomicBool,
    sample_rate_hz: AtomicU32,
    peak_bits: AtomicU32,
    live_since_ms: AtomicI64,
    reconnects: AtomicU64,
    output_problem: Mutex<Option<String>>,
    #[cfg(target_os = "macos")]
    player: Mutex<Option<Arc<MacPcmPlayer>>>,
}

impl PhoneMic {
    pub fn new(config: ConfigStore) -> Arc<Self> {
        let start_muted = config.get().phone_mic.start_muted;
        Arc::new(Self {
            config,
            muted: AtomicBool::new(start_muted),
            ws_connected: AtomicBool::new(false),
            sample_rate_hz: AtomicU32::new(24_000),
            peak_bits: AtomicU32::new(0.0f32.to_bits()),
            live_since_ms: AtomicI64::new(0),
            reconnects: AtomicU64::new(0),
            output_problem: Mutex::new(None),
            #[cfg(target_os = "macos")]
            player: Mutex::new(None),
        })
    }

    pub fn enabled(&self) -> bool {
        self.config.get().phone_mic.enabled
    }

    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Acquire)
    }

    pub fn toggle(&self) -> bool {
        let prev = self.muted.fetch_xor(true, Ordering::AcqRel);
        let next = !prev;
        #[cfg(target_os = "macos")]
        if let Some(ref p) = *self.player.lock().unwrap() {
            p.set_muted(next);
        }
        next
    }

    pub fn set_muted(&self, m: bool) {
        self.muted.store(m, Ordering::Release);
        #[cfg(target_os = "macos")]
        if let Some(ref p) = *self.player.lock().unwrap() {
            p.set_muted(m);
        }
    }

    pub fn set_sample_rate(&self, hz: u32) {
        if (8_000..=96_000).contains(&hz) {
            self.sample_rate_hz.store(hz, Ordering::Release);
        }
    }

    pub fn on_ws_connected(&self) {
        self.ws_connected.store(true, Ordering::Release);
        self.live_since_ms.store(now_unix_ms(), Ordering::Release);
        self.ensure_player_if_needed();
    }

    pub fn on_ws_disconnected(&self) {
        self.ws_connected.store(false, Ordering::Release);
        self.live_since_ms.store(0, Ordering::Release);
        self.peak_bits.store(0.0f32.to_bits(), Ordering::Release);
        self.reconnects.fetch_add(1, Ordering::Relaxed);
        self.stop_player();
    }

    pub fn sync_config(&self) {
        if !self.enabled() {
            self.stop_player();
            *self.output_problem.lock().unwrap() = None;
        } else if self.ws_connected.load(Ordering::Acquire) {
            self.ensure_player_if_needed();
        }
    }

    fn stop_player(&self) {
        #[cfg(target_os = "macos")]
        {
            if let Some(p) = self.player.lock().unwrap().take() {
                p.stop();
            }
        }
    }

    fn ensure_player_if_needed(&self) {
        #[cfg(target_os = "macos")]
        {
            let cfg = self.config.get().phone_mic;
            if !cfg.enabled {
                self.stop_player();
                return;
            }
            let mut g = self.player.lock().unwrap();
            if g.is_some() {
                return;
            }
            let target = cfg.endpoint.trim();
            match MacPcmPlayer::start(Some(target), cfg.max_buffer_ms) {
                Ok(p) => {
                    p.set_muted(self.muted.load(Ordering::Acquire));
                    *g = Some(p);
                    *self.output_problem.lock().unwrap() = None;
                }
                Err(err) => {
                    *self.output_problem.lock().unwrap() = Some(err);
                }
            }
        }
    }

    pub fn push_pcm16(&self, pcm_bytes: &[u8], sample_rate_override: Option<u32>) {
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
        self.peak_bits.store(peak.to_bits(), Ordering::Release);

        #[cfg(target_os = "macos")]
        {
            let cfg = self.config.get().phone_mic;
            if !cfg.enabled {
                return;
            }
            self.ensure_player_if_needed();
            let hz = sample_rate_override.unwrap_or_else(|| self.sample_rate_hz.load(Ordering::Acquire));
            let gain = cfg.gain.clamp(0.0, 4.0) as f32;
            if let Some(ref p) = *self.player.lock().unwrap() {
                p.push_pcm16(&samples, hz.max(8_000), gain);
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = sample_rate_override;
    }

    pub fn setup(&self) -> Value {
        #[cfg(target_os = "macos")]
        {
            let devs = list_virtual_or_output_devices();
            let virtual_dev = find_virtual_output_device();
            if let Some((_, uid, name)) = virtual_dev {
                let mut cur = self.config.get();
                if !cur.phone_mic.enabled {
                    cur.phone_mic.enabled = true;
                    cur.phone_mic.endpoint = uid.clone();
                    if let Ok(json) = serde_json::to_string_pretty(&cur) {
                        let _ = self.config.save(&json, None);
                    }
                }
                self.sync_config();
                return json!({
                    "ok": true,
                    "device": name,
                    "uid": uid,
                    "devices": devs.iter().map(|(_, u, n)| json!({ "uid": u, "name": n })).collect::<Vec<_>>(),
                    "message": format!("Virtual audio device ready: {}. Select it as microphone input in Discord, Zoom, or System Settings.", name),
                });
            }
            return json!({
                "ok": false,
                "devices": devs.iter().map(|(_, u, n)| json!({ "uid": u, "name": n })).collect::<Vec<_>>(),
                "message": "No virtual audio device found on this Mac. Install BlackHole 2ch (`brew install blackhole-2ch`), or set an output device UID in config.",
            });
        }
        #[cfg(not(target_os = "macos"))]
        json!({ "ok": false, "message": "Phone Mic CoreAudio bridge requires macOS or Windows." })
    }

    pub fn phone_state(&self) -> Option<Value> {
        if !self.enabled() {
            return None;
        }
        let muted = self.muted.load(Ordering::Acquire);
        let live = self.ws_connected.load(Ordering::Acquire);
        let peak = f32::from_bits(self.peak_bits.load(Ordering::Acquire));
        let level = if muted || peak <= 1e-4 {
            -90
        } else {
            (20.0 * peak.log10()).round().clamp(-90.0, 0.0) as i32
        };
        Some(json!({
            "enabled": true,
            "live": live,
            "muted": muted,
            "level": level,
            "peak": peak,
        }))
    }

    pub fn snapshot(&self) -> Value {
        let cfg = self.config.get().phone_mic;
        let muted = self.muted.load(Ordering::Acquire);
        let live = self.ws_connected.load(Ordering::Acquire);
        let peak = f32::from_bits(self.peak_bits.load(Ordering::Acquire));
        let level = if muted || !live || peak <= 1e-4 {
            -90
        } else {
            (20.0 * peak.log10()).round().clamp(-90.0, 0.0) as i32
        };
        let live_since = self.live_since_ms.load(Ordering::Acquire);
        let live_for_s = if live && live_since > 0 {
            ((now_unix_ms() - live_since) / 1000).max(0)
        } else {
            0
        };

        #[cfg(target_os = "macos")]
        let (output_name, buffered_ms, underruns, dropped_ms, virtual_hint) = {
            let p_opt = self.player.lock().unwrap().clone();
            if let Some(p) = p_opt {
                let (b, u, d) = p.stats();
                (Some(p.device_name().to_string()), b, u, d, None::<String>)
            } else {
                let virt = find_virtual_output_device().map(|(_, _, n)| n);
                let hint = if virt.is_none() {
                    Some("No virtual audio device found (install BlackHole 2ch: brew install blackhole-2ch)".to_string())
                } else {
                    None
                };
                (virt, 0, 0, 0, hint)
            }
        };
        #[cfg(not(target_os = "macos"))]
        let (output_name, buffered_ms, underruns, dropped_ms, virtual_hint) =
            (None::<String>, 0i64, 0u64, 0i64, None::<String>);

        let output_problem = self
            .output_problem
            .lock()
            .unwrap()
            .clone()
            .or(virtual_hint);
        let (state_str, text_str) = if !cfg.enabled {
            ("off", "Off")
        } else if live {
            ("live", "Live")
        } else {
            ("waiting", "Waiting for phone")
        };

        json!({
            "enabled": cfg.enabled,
            "level": level,
            "state": state_str,
            "text": text_str,
            "muted": muted,
            "problem": Value::Null,
            "output": output_name,
            "outputProblem": output_problem,
            "bufferedMs": buffered_ms,
            "peak": peak,
            "underruns": underruns,
            "droppedMs": dropped_ms,
            "reconnects": self.reconnects.load(Ordering::Acquire),
            "lastRecoveryMs": -1,
            "liveForS": live_for_s,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phone_mic_metering_and_mute_state() {
        let dir = std::env::temp_dir().join(format!("hd_pm_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = ConfigStore::new(dir.join("config.json"));
        let pm = PhoneMic::new(cfg.clone());

        assert!(!pm.enabled());
        assert_eq!(pm.snapshot()["state"], "off");
        assert!(pm.phone_state().is_none());

        let mut c = cfg.get();
        c.phone_mic.enabled = true;
        cfg.save(&serde_json::to_string(&c).unwrap(), None).unwrap();

        pm.ws_connected.store(true, Ordering::Release);
        pm.live_since_ms.store(now_unix_ms() - 2000, Ordering::Release);
        // Feed 16384 PCM16 amplitude sample
        let sample = 16384i16.to_le_bytes();
        let pcm: Vec<u8> = sample.iter().copied().cycle().take(64).collect();
        pm.push_pcm16(&pcm, Some(24_000));

        let snap = pm.snapshot();
        assert_eq!(snap["state"], "live");
        assert!(snap["level"].as_i64().unwrap() > -10);
        assert!(snap["liveForS"].as_i64().unwrap() >= 1);

        assert!(pm.toggle());
        assert_eq!(pm.snapshot()["level"], -90);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

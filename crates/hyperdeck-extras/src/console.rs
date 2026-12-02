use hyperdeck_core::config::ConfigStore;
use hyperdeck_core::helpers::find_panel_widget;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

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

/// Phone Mic scrcpy-audio receiver (Windows WASAPI output only; reports unavailable/off on macOS matching upstream).
pub struct PhoneMic {
    config: ConfigStore,
    muted: AtomicBool,
}

impl PhoneMic {
    pub fn new(config: ConfigStore) -> Arc<Self> {
        let start_muted = config.get().phone_mic.start_muted;
        Arc::new(Self {
            config,
            muted: AtomicBool::new(start_muted),
        })
    }

    pub fn enabled(&self) -> bool {
        false
    }

    pub fn toggle(&self) -> bool {
        let prev = self.muted.fetch_xor(true, Ordering::AcqRel);
        !prev
    }

    pub fn set_muted(&self, m: bool) {
        self.muted.store(m, Ordering::Release);
    }

    pub fn phone_state(&self) -> Option<Value> {
        None
    }

    pub fn snapshot(&self) -> Value {
        let cfg = self.config.get();
        let muted = self.muted.load(Ordering::Acquire);
        json!({
            "enabled": cfg.phone_mic.enabled,
            "level": -90,
            "state": "off",
            "text": "Off",
            "muted": muted,
            "problem": Value::Null,
            "output": Value::Null,
            "outputProblem": Value::Null,
            "bufferedMs": 0,
            "peak": 0.0,
            "underruns": 0,
            "droppedMs": 0,
            "reconnects": 0,
            "lastRecoveryMs": -1,
            "liveForS": 0,
        })
    }
}

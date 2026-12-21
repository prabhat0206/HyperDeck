use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AudioTapAppInfo {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub bundle_id: String,
    #[serde(default)]
    pub pid: i32,
    #[serde(default)]
    pub running_output: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AudioTapInfo {
    #[serde(default)]
    pub supported: bool,
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub permission: String,
    #[serde(default)]
    pub silent_suspected: bool,
    #[serde(default)]
    pub sample_rate: f64,
    #[serde(default)]
    pub output_name: String,
    #[serde(default)]
    pub output_transport: String,
    #[serde(default)]
    pub output_latency_ms: u32,
    #[serde(default)]
    pub recommended_delay_ms: u32,
    #[serde(default)]
    pub app_filter: String,
    #[serde(default)]
    pub callback_count: u64,
    #[serde(default)]
    pub nonzero_callbacks: u64,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub apps: Vec<AudioTapAppInfo>,
}

impl Default for AudioTapInfo {
    fn default() -> Self {
        Self {
            supported: false,
            running: false,
            permission: "unsupported".to_string(),
            silent_suspected: false,
            sample_rate: 48_000.0,
            output_name: String::new(),
            output_transport: "other".to_string(),
            output_latency_ms: 0,
            recommended_delay_ms: 0,
            app_filter: String::new(),
            callback_count: 0,
            nonzero_callbacks: 0,
            last_error: None,
            apps: Vec::new(),
        }
    }
}

pub trait AudioTapSource: Send + Sync {
    fn status(&self) -> AudioTapInfo;
    fn start(&self, app_filter: Option<&str>) -> Result<AudioTapInfo, String>;
    fn stop(&self) -> Result<AudioTapInfo, String>;
    fn drain_samples(&self, out: &mut [f32]) -> (usize, u32);
}

#[cfg(target_os = "macos")]
fn convert_status(st: hyperdeck_macos::audio_tap::AudioTapStatus) -> AudioTapInfo {
    AudioTapInfo {
        supported: st.supported,
        running: st.running,
        permission: st.permission,
        silent_suspected: st.silent_suspected,
        sample_rate: st.sample_rate,
        output_name: st.output_name,
        output_transport: st.output_transport,
        output_latency_ms: st.output_latency_ms,
        recommended_delay_ms: st.recommended_delay_ms,
        app_filter: st.app_filter,
        callback_count: st.callback_count,
        nonzero_callbacks: st.nonzero_callbacks,
        last_error: st.last_error,
        apps: st
            .apps
            .into_iter()
            .map(|a| AudioTapAppInfo {
                name: a.name,
                bundle_id: a.bundle_id,
                pid: a.pid,
                running_output: a.running_output,
            })
            .collect(),
    }
}

#[cfg(target_os = "macos")]
pub struct MacAudioTapSource;

#[cfg(target_os = "macos")]
impl AudioTapSource for MacAudioTapSource {
    fn status(&self) -> AudioTapInfo {
        convert_status(hyperdeck_macos::audio_tap::status())
    }

    fn start(&self, app_filter: Option<&str>) -> Result<AudioTapInfo, String> {
        hyperdeck_macos::audio_tap::start(app_filter).map(convert_status)
    }

    fn stop(&self) -> Result<AudioTapInfo, String> {
        hyperdeck_macos::audio_tap::stop().map(convert_status)
    }

    fn drain_samples(&self, out: &mut [f32]) -> (usize, u32) {
        hyperdeck_macos::audio_tap::drain_samples(out)
    }
}

pub struct UnsupportedAudioTapSource;

impl AudioTapSource for UnsupportedAudioTapSource {
    fn status(&self) -> AudioTapInfo {
        AudioTapInfo {
            supported: false,
            last_error: Some("Mac system audio capture requires macOS 14.2 or later".to_string()),
            ..Default::default()
        }
    }

    fn start(&self, _app_filter: Option<&str>) -> Result<AudioTapInfo, String> {
        Err("Mac system audio capture requires macOS 14.2 or later".to_string())
    }

    fn stop(&self) -> Result<AudioTapInfo, String> {
        Ok(self.status())
    }

    fn drain_samples(&self, _out: &mut [f32]) -> (usize, u32) {
        (0, 48_000)
    }
}

pub fn default_audio_source() -> Arc<dyn AudioTapSource> {
    #[cfg(target_os = "macos")]
    {
        Arc::new(MacAudioTapSource)
    }
    #[cfg(not(target_os = "macos"))]
    {
        Arc::new(UnsupportedAudioTapSource)
    }
}

#[derive(Default)]
struct MockAudioInner {
    running: bool,
    app_filter: String,
    sample_rate_hz: u32,
    samples: std::collections::VecDeque<f32>,
    start_count: usize,
    stop_count: usize,
    recommended_delay_ms: u32,
    output_transport: String,
}

pub struct MockAudioTapSource {
    inner: Mutex<MockAudioInner>,
}

impl MockAudioTapSource {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(MockAudioInner {
                sample_rate_hz: 48_000,
                output_transport: "builtIn".to_string(),
                ..Default::default()
            }),
        })
    }

    pub fn push_samples(&self, data: &[f32]) {
        let mut g = self.inner.lock().unwrap();
        g.samples.extend(data.iter().copied());
    }

    pub fn set_bluetooth_hint(&self, delay_ms: u32) {
        let mut g = self.inner.lock().unwrap();
        g.output_transport = "bluetooth".to_string();
        g.recommended_delay_ms = delay_ms;
    }

    pub fn counts(&self) -> (usize, usize, bool) {
        let g = self.inner.lock().unwrap();
        (g.start_count, g.stop_count, g.running)
    }
}

impl AudioTapSource for MockAudioTapSource {
    fn status(&self) -> AudioTapInfo {
        let g = self.inner.lock().unwrap();
        AudioTapInfo {
            supported: true,
            running: g.running,
            permission: "allowed".to_string(),
            silent_suspected: false,
            sample_rate: g.sample_rate_hz as f64,
            output_name: "Mock Headphones".to_string(),
            output_transport: g.output_transport.clone(),
            output_latency_ms: g.recommended_delay_ms,
            recommended_delay_ms: g.recommended_delay_ms,
            app_filter: g.app_filter.clone(),
            callback_count: if g.running { 50 } else { 0 },
            nonzero_callbacks: if g.running { 40 } else { 0 },
            last_error: None,
            apps: Vec::new(),
        }
    }

    fn start(&self, app_filter: Option<&str>) -> Result<AudioTapInfo, String> {
        {
            let mut g = self.inner.lock().unwrap();
            g.running = true;
            g.start_count += 1;
            g.app_filter = app_filter.unwrap_or("").trim().to_string();
        }
        Ok(self.status())
    }

    fn stop(&self) -> Result<AudioTapInfo, String> {
        {
            let mut g = self.inner.lock().unwrap();
            g.running = false;
            g.stop_count += 1;
        }
        Ok(self.status())
    }

    fn drain_samples(&self, out: &mut [f32]) -> (usize, u32) {
        let mut g = self.inner.lock().unwrap();
        let n = out.len().min(g.samples.len());
        for dst in out.iter_mut().take(n) {
            *dst = g.samples.pop_front().unwrap_or(0.0);
        }
        (n, g.sample_rate_hz)
    }
}

#[cfg(target_os = "macos")]
pub mod apps;
#[cfg(target_os = "macos")]
pub mod audio;
#[cfg(target_os = "macos")]
pub mod audio_tap;
#[cfg(target_os = "macos")]
pub mod ble;
#[cfg(target_os = "macos")]
pub mod command_runner;
#[cfg(target_os = "macos")]
pub mod dictation;
#[cfg(target_os = "macos")]
pub mod dock;
#[cfg(target_os = "macos")]
pub mod input;
#[cfg(target_os = "macos")]
pub mod launch_agent;
#[cfg(target_os = "macos")]
pub mod lock;
#[cfg(target_os = "macos")]
pub mod menubar;
#[cfg(target_os = "macos")]
pub mod pasteboard;
#[cfg(target_os = "macos")]
pub mod pcm_out;
#[cfg(target_os = "macos")]
pub mod privacy;
#[cfg(target_os = "macos")]
pub mod processes;
#[cfg(target_os = "macos")]
pub mod settings_window;
#[cfg(target_os = "macos")]
pub mod shortcuts;
#[cfg(target_os = "macos")]
pub mod smc;
#[cfg(target_os = "macos")]
pub mod sys_ffi;
#[cfg(target_os = "macos")]
pub mod system;
#[cfg(target_os = "macos")]
pub mod theme;

#[cfg(target_os = "macos")]
use hyperdeck_core::traits::{
    AudioSnapshot, NetworkAdapterInfo, PcSnapshot, PingSnapshot, SystemTelemetryProvider,
};
#[cfg(target_os = "macos")]
use serde_json::Value;
#[cfg(target_os = "macos")]
use std::sync::Arc;

#[cfg(target_os = "macos")]
pub fn purge_unused_memory() -> usize {
    menubar::purge_unused_memory()
}

#[cfg(target_os = "macos")]
pub struct MacTelemetryProvider {
    pub system: Arc<system::SystemMonitor>,
    pub ping: Arc<system::PingMonitor>,
    pub audio: Arc<audio::AudioControl>,
    pub privacy: Arc<privacy::PrivacyMonitor>,
}

#[cfg(target_os = "macos")]
impl SystemTelemetryProvider for MacTelemetryProvider {
    fn pc_snapshot(&self) -> Option<PcSnapshot> {
        self.system.snapshot()
    }

    fn ping_snapshot(&self) -> Option<PingSnapshot> {
        self.ping.snapshot()
    }

    fn audio_snapshot(&self) -> Option<AudioSnapshot> {
        self.audio.snapshot()
    }

    fn privacy_snapshot(&self) -> Option<Value> {
        self.privacy.snapshot_value()
    }

    fn network_adapters(&self) -> Vec<NetworkAdapterInfo> {
        self.system.adapters()
    }
}

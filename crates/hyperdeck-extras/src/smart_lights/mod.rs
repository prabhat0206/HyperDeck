pub mod audio_source;
pub mod dsp;
pub mod manager;
pub mod modes;
pub mod music_sync;
pub mod protocol;
pub mod transport;

pub use audio_source::{
    AudioTapAppInfo, AudioTapInfo, AudioTapSource, MockAudioTapSource, default_audio_source,
};
pub use manager::{
    DiscoveredSmartLight, LightCommand, LightSnapshot, LightStateSnapshot, MusicSyncPatch,
    SmartLightError, SmartLightsManager,
};
pub use modes::{ModeCatalog, ModeEntry, catalog_for_family};
pub use music_sync::MusicSyncSnapshot;
pub use protocol::{FamilyCapabilities, ProtocolFamily, resolve_protocol_family};
pub use transport::{
    BleAdapterStatus, BleConnectInfo, BleDiscoveredDevice, BleTransport, MockBleTransport,
    default_ble_transport,
};

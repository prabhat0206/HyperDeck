pub mod manager;
pub mod modes;
pub mod protocol;
pub mod transport;

pub use manager::{
    DiscoveredSmartLight, LightCommand, LightSnapshot, LightStateSnapshot, SmartLightError,
    SmartLightsManager,
};
pub use modes::{ModeCatalog, ModeEntry, catalog_for_family};
pub use protocol::{FamilyCapabilities, ProtocolFamily, resolve_protocol_family};
pub use transport::{
    BleAdapterStatus, BleConnectInfo, BleDiscoveredDevice, BleTransport, MockBleTransport,
    default_ble_transport,
};

pub mod models;
pub mod pairing;
pub mod stream;
pub mod tls;
pub mod trackpad;
pub mod transport;
pub mod voice;
pub mod wol;

#[cfg(target_os = "android")]
pub mod jni_bridge;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_hyperdeck::init())
        .run(tauri::generate_context!())
        .expect("error while running HyperDeck mobile");
}

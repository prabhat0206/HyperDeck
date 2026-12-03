use serde::{Deserialize, Serialize};
use tauri::{
    plugin::{Builder, PluginApi, TauriPlugin},
    AppHandle, Manager, Runtime,
};

#[cfg(target_os = "android")]
use tauri::plugin::PluginHandle;

#[cfg(target_os = "android")]
const PLUGIN_IDENTIFIER: &str = "com.prabhat.hyperdeck.plugin";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct BridgePrefsPayload {
    pub clipboard_enabled: Option<bool>,
    pub notifications_enabled: Option<bool>,
    pub all_apps: Option<bool>,
    pub allowed_apps: Option<Vec<String>>,
    pub phone_media_enabled: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairManualArgs {
    pub host: String,
    pub port: u16,
    pub fingerprint: String,
    pub code: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairLinkArgs {
    pub link: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PcIdArgs {
    pub id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoverArgs {
    pub port: Option<u16>,
}

pub struct Hyperdeck<R: Runtime> {
    #[cfg(target_os = "android")]
    handle: PluginHandle<R>,
    #[cfg(not(target_os = "android"))]
    _app: AppHandle<R>,
}

impl<R: Runtime> Hyperdeck<R> {
    #[cfg(target_os = "android")]
    pub fn call_android<T: serde::de::DeserializeOwned>(
        &self,
        cmd: &str,
        args: impl Serialize,
    ) -> Result<T, String> {
        self.handle
            .run_mobile_plugin(cmd, args)
            .map_err(|e| e.to_string())
    }

    #[cfg(not(target_os = "android"))]
    pub fn call_android<T: serde::de::DeserializeOwned>(
        &self,
        _cmd: &str,
        _args: impl Serialize,
    ) -> Result<T, String> {
        Err("Only available on mobile runtime".to_string())
    }
}

#[tauri::command]
fn get_connection_state<R: Runtime>(app: AppHandle<R>) -> Result<serde_json::Value, String> {
    app.state::<Hyperdeck<R>>()
        .call_android("getConnectionState", serde_json::json!({}))
}

#[tauri::command]
fn get_paired_pcs<R: Runtime>(app: AppHandle<R>) -> Result<serde_json::Value, String> {
    app.state::<Hyperdeck<R>>()
        .call_android("getPairedPcs", serde_json::json!({}))
}

#[tauri::command]
fn select_pc<R: Runtime>(app: AppHandle<R>, args: PcIdArgs) -> Result<serde_json::Value, String> {
    app.state::<Hyperdeck<R>>().call_android("selectPc", args)
}

#[tauri::command]
fn forget_pc<R: Runtime>(app: AppHandle<R>, args: PcIdArgs) -> Result<serde_json::Value, String> {
    app.state::<Hyperdeck<R>>().call_android("forgetPc", args)
}

#[tauri::command]
fn pair_from_link<R: Runtime>(
    app: AppHandle<R>,
    args: PairLinkArgs,
) -> Result<serde_json::Value, String> {
    app.state::<Hyperdeck<R>>()
        .call_android("pairFromLink", args)
}

#[tauri::command]
fn pair_manual<R: Runtime>(
    app: AppHandle<R>,
    args: PairManualArgs,
) -> Result<serde_json::Value, String> {
    app.state::<Hyperdeck<R>>()
        .call_android("pairManual", args)
}

#[tauri::command]
fn discover_hosts<R: Runtime>(
    app: AppHandle<R>,
    args: DiscoverArgs,
) -> Result<serde_json::Value, String> {
    app.state::<Hyperdeck<R>>()
        .call_android("discoverHosts", args)
}

#[tauri::command]
fn open_bridge_settings<R: Runtime>(app: AppHandle<R>) -> Result<serde_json::Value, String> {
    app.state::<Hyperdeck<R>>()
        .call_android("openBridgeSettings", serde_json::json!({}))
}

#[tauri::command]
fn open_connection_settings<R: Runtime>(app: AppHandle<R>) -> Result<serde_json::Value, String> {
    app.state::<Hyperdeck<R>>()
        .call_android("openConnectionSettings", serde_json::json!({}))
}

#[tauri::command]
fn get_bridge_prefs<R: Runtime>(app: AppHandle<R>) -> Result<serde_json::Value, String> {
    app.state::<Hyperdeck<R>>()
        .call_android("getBridgePrefs", serde_json::json!({}))
}

#[tauri::command]
fn set_bridge_prefs<R: Runtime>(
    app: AppHandle<R>,
    args: BridgePrefsPayload,
) -> Result<serde_json::Value, String> {
    app.state::<Hyperdeck<R>>()
        .call_android("setBridgePrefs", args)
}

pub fn init<R: Runtime>() -> TauriPlugin<R> {
    Builder::new("hyperdeck")
        .invoke_handler(tauri::generate_handler![
            get_connection_state,
            get_paired_pcs,
            select_pc,
            forget_pc,
            pair_from_link,
            pair_manual,
            discover_hosts,
            open_bridge_settings,
            open_connection_settings,
            get_bridge_prefs,
            set_bridge_prefs,
        ])
        .setup(|app, api| {
            let handle = setup_plugin(app, api)?;
            app.manage(handle);
            Ok(())
        })
        .build()
}

#[cfg(target_os = "android")]
fn setup_plugin<R: Runtime, C: serde::de::DeserializeOwned>(
    _app: &AppHandle<R>,
    api: PluginApi<R, C>,
) -> Result<Hyperdeck<R>, Box<dyn std::error::Error>> {
    let handle = api.register_android_plugin(PLUGIN_IDENTIFIER, "HyperDeckPlugin")?;
    Ok(Hyperdeck { handle })
}

#[cfg(not(target_os = "android"))]
fn setup_plugin<R: Runtime, C: serde::de::DeserializeOwned>(
    app: &AppHandle<R>,
    _api: PluginApi<R, C>,
) -> Result<Hyperdeck<R>, Box<dyn std::error::Error>> {
    Ok(Hyperdeck { _app: app.clone() })
}

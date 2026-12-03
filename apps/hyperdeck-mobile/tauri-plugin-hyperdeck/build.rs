const COMMANDS: &[&str] = &[
    "get_connection_state",
    "get_paired_pcs",
    "select_pc",
    "forget_pc",
    "pair_from_link",
    "pair_manual",
    "discover_hosts",
    "open_bridge_settings",
    "open_connection_settings",
    "get_bridge_prefs",
    "set_bridge_prefs",
];

fn main() {
    tauri_plugin::Builder::new(COMMANDS)
        .android_path("android")
        .build();
}

//! Tauri shell. Thin on purpose: windows, tray, updater and OS glue live here;
//! every piece of product logic lives in `phantomyard-core` and is exposed to
//! the UI as a command.

use phantomyard_core::AppInfo;

/// First command the UI calls; proves the core <-> webview bridge end to end.
#[tauri::command]
fn app_info() -> AppInfo {
    phantomyard_core::app_info()
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![app_info])
        .run(tauri::generate_context!())
        .expect("error while running phantomyard-ai");
}

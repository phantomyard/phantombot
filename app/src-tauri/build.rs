// The page's commands are permissioned (see permissions/desktop-api.toml and
// capabilities/pwa.json): a remote origin may only call what a capability
// grants it, and only https://chat.phantomyard.ai is granted anything.
const COMMANDS: &[&str] = &[
    "desktop_get_version",
    "desktop_get_platform",
    "desktop_open_external",
    "update_get_state",
    "update_set_channel",
    "update_check_now",
    "update_install_now",
    "update_remind_later",
    "update_dismiss",
    "permissions_get",
    "permissions_set",
    "permissions_reset",
    "presence_get",
    "presence_set",
    "phantombot_call",
    "desktop_call",
    "desktop_notify",
    "desktop_notify_close",
    "desktop_notify_permission",
    "desktop_permission_preflight",
    "desktop_prompt_answer",
    "desktop_clipboard_files",
    "desktop_clipboard_read",
    "switch_get",
    "switch_read",
    "switch_finish",
    "switch_decline",
    "diag_heartbeat",
];

fn main() {
    tauri_build::try_build(
        tauri_build::Attributes::new()
            .app_manifest(tauri_build::AppManifest::new().commands(COMMANDS)),
    )
    .expect("tauri build");
}

//! Tray presence: start at login and close to tray, ported from the Electron
//! app's `electron/presence.ts`.
//!
//! The stored choice and what this desktop can deliver are kept apart: the
//! effective state is `flag && capability`, and a missing capability never
//! deletes the stored flag (logging into a desktop that has a tray again
//! restores it).

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const PRESENCE_FILE: &str = "presence-settings.json";
pub const STATUS_NOTIFIER_NAME: &str = "org.kde.StatusNotifierWatcher";
/// The flag the login entry launches with: start in the tray.
pub const HIDDEN_FLAG: &str = "--hidden";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PresenceSettings {
    pub close_to_tray: bool,
    pub start_at_login: bool,
}

impl Default for PresenceSettings {
    fn default() -> Self {
        Self {
            close_to_tray: true,
            start_at_login: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PresenceCapability {
    pub tray: bool,
    pub autostart: bool,
    pub tray_reason: Option<String>,
    pub autostart_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PresenceState {
    pub settings: PresenceSettings,
    pub capability: PresenceCapability,
    pub effective: PresenceSettings,
}

/// Field-by-field: a wrong type keeps the default for that field only.
pub fn normalize(raw: Option<&serde_json::Value>) -> PresenceSettings {
    let d = PresenceSettings::default();
    let get = |key: &str, fallback: bool| {
        raw.and_then(|v| v.get(key))
            .and_then(|v| v.as_bool())
            .unwrap_or(fallback)
    };
    PresenceSettings {
        close_to_tray: get("closeToTray", d.close_to_tray),
        start_at_login: get("startAtLogin", d.start_at_login),
    }
}

/// A page patch is untrusted input for our own config file: only real
/// booleans are taken, unknown keys are ignored.
pub fn apply_patch(settings: &mut PresenceSettings, patch: &serde_json::Value) {
    if let Some(v) = patch.get("closeToTray").and_then(|v| v.as_bool()) {
        settings.close_to_tray = v;
    }
    if let Some(v) = patch.get("startAtLogin").and_then(|v| v.as_bool()) {
        settings.start_at_login = v;
    }
}

pub fn effective(settings: &PresenceSettings, capability: &PresenceCapability) -> PresenceSettings {
    PresenceSettings {
        close_to_tray: settings.close_to_tray && capability.tray,
        start_at_login: settings.start_at_login && capability.autostart,
    }
}

pub fn state(settings: PresenceSettings, capability: PresenceCapability) -> PresenceState {
    let effective = effective(&settings, &capability);
    PresenceState {
        settings,
        capability,
        effective,
    }
}

/// Closing the window hides it only when close-to-tray is in force and this is
/// not a real quit.
pub fn close_hides_window(
    quitting: bool,
    settings: &PresenceSettings,
    capability: &PresenceCapability,
) -> bool {
    !quitting && effective(settings, capability).close_to_tray
}

/// A login launch stays in the tray, but only if there is a tray to get back
/// from. Every platform's login entry carries `--hidden`.
pub fn should_start_hidden(args: &[String], capability: &PresenceCapability) -> bool {
    capability.tray && args.iter().any(|a| a == HIDDEN_FLAG)
}

pub fn autostart_capability(packaged: bool, sandboxed: bool) -> (bool, Option<String>) {
    if !packaged {
        return (
            false,
            Some("an unpackaged run has no login entry to write".into()),
        );
    }
    if sandboxed {
        return (
            false,
            Some("sandboxed packages cannot write the autostart folder".into()),
        );
    }
    (true, None)
}

/// What the login entry should launch: the AppImage file itself (its mount
/// point changes every run), else this executable.
pub fn autostart_target(appimage: Option<&str>, exe: &Path) -> PathBuf {
    match appimage {
        Some(path) if !path.is_empty() => PathBuf::from(path),
        _ => exe.to_path_buf(),
    }
}

/// Linux login entry: `~/.config/autostart/phantomyard-ai.desktop`.
pub fn autostart_path(home: &Path) -> PathBuf {
    home.join(".config/autostart/phantomyard-ai.desktop")
}

/// Quote an executable path for a desktop entry's Exec key.
pub fn exec_token(exec: &Path) -> String {
    let escaped = exec
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('`', "\\`")
        .replace('$', "\\$")
        .replace('%', "%%");
    format!("\"{escaped}\"")
}

/// The app's display name, as PhantomChat's Electron app shows it (window
/// title, tray, prompts, autostart entry). Must equal `productName` in
/// tauri.conf.json; a test pins the two together.
pub const APP_NAME: &str = "Phantomyard Desktop";

pub fn autostart_entry(exec: &Path) -> String {
    [
        "[Desktop Entry]".to_string(),
        "Type=Application".into(),
        "Version=1.0".into(),
        format!("Name={APP_NAME}"),
        "Comment=Private, end-to-end encrypted chat with your phantoms".into(),
        format!("Exec={} {HIDDEN_FLAG}", exec_token(exec)),
        "Terminal=false".into(),
        "X-GNOME-Autostart-enabled=true".into(),
        "StartupWMClass=phantomyard-ai".into(),
    ]
    .join("\n")
        + "\n"
}

/// The dbus probes for a StatusNotifierItem host, tried in order: the first
/// tool that exists decides. A Linux tray is an SNI and nothing else, so a
/// bare GNOME session (no watcher) has no tray.
pub fn tray_probe_candidates() -> Vec<(&'static str, Vec<String>)> {
    let name = STATUS_NOTIFIER_NAME;
    vec![
        (
            "dbus-send",
            [
                "--session",
                "--dest=org.freedesktop.DBus",
                "--type=method_call",
                "--print-reply",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus.GetNameOwner",
            ]
            .iter()
            .map(|s| s.to_string())
            .chain([format!("string:{name}")])
            .collect(),
        ),
        (
            "gdbus",
            [
                "call",
                "--session",
                "--dest",
                "org.freedesktop.DBus",
                "--object-path",
                "/org/freedesktop/DBus",
                "--method",
                "org.freedesktop.DBus.GetNameOwner",
                name,
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
        ),
        (
            "busctl",
            [
                "--user",
                "call",
                "org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "GetNameOwner",
                "s",
                name,
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
        ),
    ]
}

/// Outcome of running one probe tool.
pub enum ProbeOutcome {
    Missing,
    Exit(Option<i32>),
}

pub fn probe_status_notifier(
    mut run: impl FnMut(&str, &[String]) -> ProbeOutcome,
) -> (bool, String) {
    let mut saw_tool = false;
    for (command, args) in tray_probe_candidates() {
        match run(command, &args) {
            ProbeOutcome::Missing => continue,
            ProbeOutcome::Exit(Some(0)) => {
                return (
                    true,
                    format!("{command}: {STATUS_NOTIFIER_NAME} has an owner"),
                );
            }
            ProbeOutcome::Exit(_) => saw_tool = true,
        }
    }
    let detail = if saw_tool {
        format!("no owner for {STATUS_NOTIFIER_NAME}")
    } else {
        format!("no dbus tool available to probe {STATUS_NOTIFIER_NAME}")
    };
    (false, detail)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cap(tray: bool, autostart: bool) -> PresenceCapability {
        PresenceCapability {
            tray,
            autostart,
            tray_reason: None,
            autostart_reason: None,
        }
    }

    #[test]
    fn defaults_and_field_by_field_normalize() {
        assert_eq!(normalize(None), PresenceSettings::default());
        let s = normalize(Some(&json!({"closeToTray": false, "startAtLogin": "yes"})));
        assert!(!s.close_to_tray);
        assert!(s.start_at_login);
    }

    #[test]
    fn patch_takes_only_booleans() {
        let mut s = PresenceSettings::default();
        apply_patch(
            &mut s,
            &json!({"closeToTray": 0, "startAtLogin": false, "evil": true}),
        );
        assert!(s.close_to_tray);
        assert!(!s.start_at_login);
    }

    #[test]
    fn effective_is_flag_and_capability_and_keeps_the_flag() {
        let s = PresenceSettings::default();
        let st = state(s, cap(false, true));
        assert!(
            st.settings.close_to_tray,
            "stored flag survives a missing tray"
        );
        assert!(!st.effective.close_to_tray);
        assert!(st.effective.start_at_login);
        assert_eq!(
            serde_json::to_value(&st).unwrap()["effective"]["startAtLogin"],
            json!(true)
        );
    }

    #[test]
    fn close_and_hidden_start() {
        let s = PresenceSettings::default();
        assert!(close_hides_window(false, &s, &cap(true, true)));
        assert!(!close_hides_window(true, &s, &cap(true, true)));
        assert!(!close_hides_window(false, &s, &cap(false, true)));
        let args = vec!["phantomyard-ai".to_string(), "--hidden".to_string()];
        assert!(should_start_hidden(&args, &cap(true, true)));
        assert!(
            !should_start_hidden(&args, &cap(false, true)),
            "no tray means no way back"
        );
        assert!(!should_start_hidden(&args[..1], &cap(true, true)));
    }

    #[test]
    fn autostart_rules() {
        assert!(!autostart_capability(false, false).0);
        assert!(!autostart_capability(true, true).0);
        assert_eq!(autostart_capability(true, false), (true, None));
        let exe = Path::new("/tmp/.mount_x/phantomyard-ai");
        assert_eq!(
            autostart_target(Some("/home/a/P.AppImage"), exe),
            PathBuf::from("/home/a/P.AppImage")
        );
        assert_eq!(autostart_target(Some(""), exe), exe.to_path_buf());
        assert_eq!(autostart_target(None, exe), exe.to_path_buf());
    }

    #[test]
    fn tray_probe() {
        let (present, _) = probe_status_notifier(|c, _| {
            if c == "dbus-send" {
                ProbeOutcome::Missing
            } else {
                ProbeOutcome::Exit(Some(0))
            }
        });
        assert!(present);
        let (present, detail) = probe_status_notifier(|_, _| ProbeOutcome::Exit(Some(1)));
        assert!(!present);
        assert!(detail.starts_with("no owner"));
        let (_, detail) = probe_status_notifier(|_, _| ProbeOutcome::Missing);
        assert!(detail.starts_with("no dbus tool"));
    }

    #[test]
    fn app_name_matches_the_bundle_product_name() {
        let conf: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        assert_eq!(conf["productName"], APP_NAME);
        assert_eq!(APP_NAME, "Phantomyard Desktop");
        assert!(autostart_entry(Path::new("/x")).contains("\nName=Phantomyard Desktop\n"));
    }

    /// Renaming productName renamed the Debian package (`phantomyard` ->
    /// `phantomyard-desktop`); both ship /usr/bin/phantomyard-ai and the same
    /// icons, so without Conflicts+Replaces dpkg refuses to install the new
    /// .deb over the old one.
    #[test]
    fn deb_package_takes_over_the_pre_rename_package() {
        let conf: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let deb = &conf["bundle"]["linux"]["deb"];
        for field in ["conflicts", "replaces"] {
            assert!(
                deb[field]
                    .as_array()
                    .is_some_and(|v| v.iter().any(|p| p == "phantomyard")),
                "bundle.linux.deb.{field} must list the pre-rename package `phantomyard`"
            );
        }
    }

    #[test]
    fn linux_autostart_entry_quotes_the_path() {
        let entry = autostart_entry(Path::new("/home/a b/$x/P%.AppImage"));
        assert!(
            entry.contains("Exec=\"/home/a b/\\$x/P%%.AppImage\" --hidden\n"),
            "{entry}"
        );
        assert_eq!(
            autostart_path(Path::new("/home/a")),
            PathBuf::from("/home/a/.config/autostart/phantomyard-ai.desktop")
        );
    }
}

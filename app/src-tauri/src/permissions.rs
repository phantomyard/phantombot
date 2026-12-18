//! Webview permission policy, ported from the Electron app's
//! `electron/permissions.ts` (issue #215 there).
//!
//! The app's own page gets the local-app contract: clipboard without a prompt,
//! a native Allow / Always allow / Deny prompt for everything else, remembered
//! grants, and Settings-tab overrides that win over all of it. Any other
//! origin is denied outright. Permission names are Electron's, because the
//! PWA's Permissions tab and the stored `permissions.json` use them.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const PERMISSION_SETTINGS_FILE: &str = "permissions.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionSetting {
    Ask,
    Allow,
    Deny,
}

impl PermissionSetting {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "ask" => Some(Self::Ask),
            "allow" => Some(Self::Allow),
            "deny" => Some(Self::Deny),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Deny,
    Prompt,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionSettings {
    /// Only `allow` / `deny` are stored; `ask` is the absence of an override.
    pub overrides: BTreeMap<String, PermissionSetting>,
    /// "Always allow" grants from the prompt.
    pub granted: Vec<String>,
}

/// Granted with no prompt: the app's own clipboard use.
pub const PROMPTLESS: [&str; 2] = ["clipboard-read", "clipboard-sanitized-write"];

/// The full key set the PWA's old Settings loop wrote on every save: a file
/// holding all of them with both clipboard keys `allow` is that bug, not a
/// choice, and is reset (same rule as the Electron app).
const LEGACY_LOOP_KEYS: [&str; 14] = [
    "clipboard-read",
    "clipboard-sanitized-write",
    "media",
    "notifications",
    "display-capture",
    "geolocation",
    "fileSystem",
    "midi",
    "hid",
    "serial",
    "usb",
    "window-management",
    "local-fonts",
    "sensors",
];

/// A permission name as the page and the settings file spell it.
pub fn is_valid_name(permission: &str) -> bool {
    !permission.is_empty()
        && permission.len() <= 64
        && permission
            .chars()
            .all(|c| c.is_ascii_alphabetic() || c == '-')
}

fn is_legacy_loop_corruption(overrides: &BTreeMap<String, PermissionSetting>) -> bool {
    overrides.get("clipboard-read") == Some(&PermissionSetting::Allow)
        && overrides.get("clipboard-sanitized-write") == Some(&PermissionSetting::Allow)
        && LEGACY_LOOP_KEYS.iter().all(|k| overrides.contains_key(*k))
}

/// Strict parse of `permissions.json`; anything malformed is dropped.
pub fn parse_settings(raw: &serde_json::Value) -> PermissionSettings {
    let mut settings = PermissionSettings::default();
    if let Some(obj) = raw.get("overrides").and_then(|v| v.as_object()) {
        for (permission, value) in obj {
            match value.as_str().and_then(PermissionSetting::parse) {
                Some(PermissionSetting::Ask) | None => {}
                Some(setting) => {
                    settings.overrides.insert(permission.clone(), setting);
                }
            }
        }
    }
    if let Some(list) = raw.get("granted").and_then(|v| v.as_array()) {
        for permission in list.iter().filter_map(|v| v.as_str()) {
            if is_valid_name(permission)
                && !settings.overrides.contains_key(permission)
                && !settings.granted.iter().any(|g| g == permission)
            {
                settings.granted.push(permission.to_string());
            }
        }
    }
    if is_legacy_loop_corruption(&settings.overrides) {
        return PermissionSettings::default();
    }
    settings
}

/// The interactive gate. `trusted` is whether the request comes from the
/// app's own page.
pub fn resolve(permission: &str, trusted: bool, settings: &PermissionSettings) -> Decision {
    if !trusted {
        return Decision::Deny;
    }
    match settings.overrides.get(permission) {
        Some(PermissionSetting::Allow) => return Decision::Allow,
        Some(PermissionSetting::Deny) => return Decision::Deny,
        _ => {}
    }
    if settings.granted.iter().any(|g| g == permission) || PROMPTLESS.contains(&permission) {
        return Decision::Allow;
    }
    Decision::Prompt
}

/// "Always allow" from the prompt. An override already decides, so it wins.
pub fn grant_always(settings: &mut PermissionSettings, permission: &str) {
    if settings.overrides.contains_key(permission) {
        return;
    }
    if !settings.granted.iter().any(|g| g == permission) {
        settings.granted.push(permission.to_string());
    }
}

/// The Settings tab's per-permission control. Any explicit choice clears a
/// remembered grant: `ask` means "ask me again", and an override makes the
/// grant redundant.
pub fn apply_setting(
    settings: &mut PermissionSettings,
    permission: &str,
    setting: PermissionSetting,
) {
    settings.granted.retain(|g| g != permission);
    match setting {
        PermissionSetting::Ask => {
            settings.overrides.remove(permission);
        }
        other => {
            settings.overrides.insert(permission.to_string(), other);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn foreign_pages_are_denied_whatever_the_settings() {
        let mut s = PermissionSettings::default();
        apply_setting(&mut s, "media", PermissionSetting::Allow);
        assert_eq!(resolve("media", false, &s), Decision::Deny);
        assert_eq!(resolve("clipboard-read", false, &s), Decision::Deny);
    }

    #[test]
    fn overrides_win_then_grants_then_promptless_then_prompt() {
        let mut s = PermissionSettings::default();
        assert_eq!(resolve("media", true, &s), Decision::Prompt);
        assert_eq!(resolve("clipboard-read", true, &s), Decision::Allow);
        grant_always(&mut s, "media");
        assert_eq!(resolve("media", true, &s), Decision::Allow);
        apply_setting(&mut s, "media", PermissionSetting::Deny);
        assert_eq!(resolve("media", true, &s), Decision::Deny);
        assert!(
            s.granted.is_empty(),
            "an override clears the remembered grant"
        );
        apply_setting(&mut s, "clipboard-read", PermissionSetting::Deny);
        assert_eq!(resolve("clipboard-read", true, &s), Decision::Deny);
        apply_setting(&mut s, "media", PermissionSetting::Ask);
        assert_eq!(resolve("media", true, &s), Decision::Prompt);
    }

    #[test]
    fn grant_always_never_overrides_an_override() {
        let mut s = PermissionSettings::default();
        apply_setting(&mut s, "geolocation", PermissionSetting::Deny);
        grant_always(&mut s, "geolocation");
        assert!(s.granted.is_empty());
        assert_eq!(resolve("geolocation", true, &s), Decision::Deny);
    }

    #[test]
    fn parse_is_strict() {
        let s = parse_settings(&json!({
            "overrides": {"media": "allow", "midi": "ask", "usb": "maybe", "sensors": 3},
            "granted": ["notifications", "media", "bad name!", 7, "notifications"]
        }));
        assert_eq!(s.overrides.len(), 1);
        assert_eq!(s.overrides.get("media"), Some(&PermissionSetting::Allow));
        assert_eq!(s.granted, vec!["notifications".to_string()]);
        assert_eq!(
            parse_settings(&json!("nope")),
            PermissionSettings::default()
        );
    }

    #[test]
    fn the_legacy_settings_loop_file_is_reset() {
        let mut overrides = serde_json::Map::new();
        for key in LEGACY_LOOP_KEYS {
            overrides.insert(key.into(), json!("deny"));
        }
        overrides.insert("clipboard-read".into(), json!("allow"));
        overrides.insert("clipboard-sanitized-write".into(), json!("allow"));
        let s = parse_settings(&json!({"overrides": overrides, "granted": []}));
        assert_eq!(s, PermissionSettings::default());
    }

    #[test]
    fn names() {
        assert!(is_valid_name("window-management"));
        assert!(is_valid_name("fileSystem"));
        assert!(!is_valid_name(""));
        assert!(!is_valid_name("a b"));
        assert!(!is_valid_name(&"a".repeat(65)));
    }
}

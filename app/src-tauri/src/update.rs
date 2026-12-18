//! Update state for the PWA's Settings > Updates tab, ported from the Electron
//! app's updateSettings.ts / updateNotify.ts / updater.ts.
//!
//! The page contract (UpdateState, ring switch, remind later, dismiss) is
//! complete here. The TRANSPORT is not in this PR: app releases are drafts
//! until the fleet ignores app-v* tags (docs invariant 94), so there is no
//! public feed to check. Until `FEED` is set, every install reports
//! capability `notify` with that reason and a check changes nothing. The
//! follow-up PR adds tauri-plugin-updater, the signing key and the feed.

use serde::{Deserialize, Serialize};

use crate::store;

pub const SETTINGS_FILE: &str = "update-settings.json";
/// "Remind me later" silences the notification for one check interval.
pub const REMIND_LATER_MS: i64 = 24 * 60 * 60 * 1000;

/// The per-ring update feed. None until app releases are published.
pub const FEED: Option<&str> = None;
pub const NO_FEED_REASON: &str =
    "Automatic updates start with the first published release of this app. Until then, install new versions from the releases page.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    Stable,
    Preview,
}

impl Channel {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "stable" => Some(Self::Stable),
            "preview" => Some(Self::Preview),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateSettings {
    pub channel: Channel,
    pub last_checked_at: Option<i64>,
    pub remind_later_until: Option<i64>,
}

impl Default for UpdateSettings {
    fn default() -> Self {
        Self {
            channel: Channel::Stable,
            last_checked_at: None,
            remind_later_until: None,
        }
    }
}

fn positive(v: Option<&serde_json::Value>) -> Option<i64> {
    v.and_then(|v| v.as_f64())
        .filter(|n| n.is_finite() && *n > 0.0)
        .map(|n| n as i64)
}

pub fn normalize(raw: Option<&serde_json::Value>) -> UpdateSettings {
    UpdateSettings {
        channel: raw
            .and_then(|r| r.get("channel"))
            .and_then(|c| c.as_str())
            .and_then(Channel::parse)
            .unwrap_or(Channel::Stable),
        last_checked_at: positive(raw.and_then(|r| r.get("lastCheckedAt"))),
        remind_later_until: positive(raw.and_then(|r| r.get("remindLaterUntil"))),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateState {
    pub channel: Channel,
    /// 'auto' = installs itself; 'notify' = tells you, you install it.
    pub capability: &'static str,
    pub capability_reason: Option<String>,
    pub current_version: String,
    pub last_checked_at: Option<i64>,
    pub status: &'static str,
    pub available_version: Option<String>,
    pub release_url: Option<String>,
    pub progress_percent: Option<u8>,
    pub error: Option<String>,
    pub notify_pending: bool,
}

/// A snooze further out than one interval is a corrupt or hand-edited file,
/// not a real "remind me later": ignore it.
pub fn is_snoozed(remind_later_until: Option<i64>, now: i64) -> bool {
    match remind_later_until {
        Some(until) if until - now <= REMIND_LATER_MS => now < until,
        _ => false,
    }
}

pub fn should_notify(
    status: &str,
    available: Option<&str>,
    remind_later_until: Option<i64>,
    handled: Option<&str>,
    now: i64,
) -> bool {
    if status != "available" && status != "ready" {
        return false;
    }
    let Some(version) = available else {
        return false;
    };
    if handled == Some(version) {
        return false;
    }
    !is_snoozed(remind_later_until, now)
}

/// The updater: settings on disk plus the session-only "handled" version.
pub struct Updater {
    file: std::path::PathBuf,
    settings: UpdateSettings,
    state: UpdateState,
    handled_version: Option<String>,
}

impl Updater {
    pub fn new(data_dir: &std::path::Path, current_version: String) -> Self {
        let file = data_dir.join(SETTINGS_FILE);
        let raw: Option<serde_json::Value> = store::read_json(&file);
        let settings = normalize(raw.as_ref());
        let state = UpdateState {
            channel: settings.channel,
            capability: "notify",
            capability_reason: FEED.is_none().then(|| NO_FEED_REASON.to_string()),
            current_version,
            last_checked_at: settings.last_checked_at,
            status: "idle",
            available_version: None,
            release_url: None,
            progress_percent: None,
            error: None,
            notify_pending: false,
        };
        Self {
            file,
            settings,
            state,
            handled_version: None,
        }
    }

    pub fn state(&self) -> &UpdateState {
        &self.state
    }

    fn save(&self) {
        if let Err(err) = store::write_json(&self.file, &self.settings) {
            log::warn!("could not persist update settings: {err}");
        }
    }

    /// Switch ring. Unknown values and the current ring change nothing.
    pub fn set_channel(&mut self, channel: &str) -> bool {
        let Some(channel) = Channel::parse(channel) else {
            return false;
        };
        if channel == self.settings.channel {
            return false;
        }
        self.handled_version = None;
        self.settings = UpdateSettings {
            channel,
            last_checked_at: None,
            remind_later_until: None,
        };
        self.save();
        self.state = UpdateState {
            channel,
            last_checked_at: None,
            status: "idle",
            available_version: None,
            release_url: None,
            progress_percent: None,
            error: None,
            notify_pending: false,
            ..self.state.clone()
        };
        true
    }

    /// Check now. Without a feed there is nothing to ask; see the module doc.
    pub fn check(&mut self) {
        // FEED is None: nothing to ask yet. The follow-up PR checks it here.
        let _ = FEED;
    }

    pub fn remind_later(&mut self, now: i64) {
        self.settings.remind_later_until = Some(now + REMIND_LATER_MS);
        self.save();
        self.state.notify_pending = false;
    }

    pub fn dismiss(&mut self) {
        if let Some(v) = &self.state.available_version {
            self.handled_version = Some(v.clone());
        }
        self.state.notify_pending = false;
    }

    /// Whether the page should raise the notification for the current state.
    pub fn refresh_notify(&mut self, now: i64) {
        self.state.notify_pending = should_notify(
            self.state.status,
            self.state.available_version.as_deref(),
            self.settings.remind_later_until,
            self.handled_version.as_deref(),
            now,
        );
    }

    /// Nothing to install until the transport lands.
    pub fn install(&mut self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn normalize_is_strict() {
        assert_eq!(normalize(None), UpdateSettings::default());
        let s = normalize(Some(
            &json!({"channel": "preview", "lastCheckedAt": 5, "remindLaterUntil": -1}),
        ));
        assert_eq!(s.channel, Channel::Preview);
        assert_eq!(s.last_checked_at, Some(5));
        assert_eq!(s.remind_later_until, None);
        assert_eq!(
            normalize(Some(&json!({"channel": "nightly"}))).channel,
            Channel::Stable
        );
    }

    #[test]
    fn snooze_and_notify_rules() {
        let now = 1_000_000_000;
        assert!(is_snoozed(Some(now + 10), now));
        assert!(!is_snoozed(Some(now - 10), now));
        assert!(
            !is_snoozed(Some(now + REMIND_LATER_MS + 1), now),
            "a snooze past one interval is ignored"
        );
        assert!(should_notify("available", Some("0.2.0"), None, None, now));
        assert!(should_notify(
            "ready",
            Some("0.2.0"),
            Some(now - 1),
            None,
            now
        ));
        assert!(!should_notify(
            "downloading",
            Some("0.2.0"),
            None,
            None,
            now
        ));
        assert!(!should_notify("available", None, None, None, now));
        assert!(!should_notify(
            "available",
            Some("0.2.0"),
            None,
            Some("0.2.0"),
            now
        ));
        assert!(!should_notify(
            "available",
            Some("0.2.0"),
            Some(now + 5),
            None,
            now
        ));
    }

    #[test]
    fn state_shape_and_ring_switch_persist() {
        let dir = tempfile::tempdir().unwrap();
        let mut u = Updater::new(dir.path(), "0.1.7".into());
        let v = serde_json::to_value(u.state()).unwrap();
        assert_eq!(v["channel"], json!("stable"));
        assert_eq!(v["capability"], json!("notify"));
        assert_eq!(v["capabilityReason"], json!(NO_FEED_REASON));
        assert_eq!(v["currentVersion"], json!("0.1.7"));
        assert_eq!(v["notifyPending"], json!(false));
        assert!(!u.set_channel("nightly"));
        assert!(!u.set_channel("stable"));
        assert!(u.set_channel("preview"));
        u.remind_later(1000);
        let again = Updater::new(dir.path(), "0.1.7".into());
        assert_eq!(again.state().channel, Channel::Preview);
        assert_eq!(
            again.settings.remind_later_until,
            Some(1000 + REMIND_LATER_MS)
        );
        assert!(!u.install());
    }
}

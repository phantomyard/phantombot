//! Update lifecycle: the pending-update marker and the last-notified dedup
//! file (`src/lib/updateNotify.ts`, R7).
//!
//! Two concerns, one module:
//!
//!   1. **Pending-update marker.** The `/update` slash command writes
//!      `~/.config/phantombot/.pending-update.json` BEFORE triggering the
//!      restart. On startup the engine reads it and confirms, on the channel
//!      that asked, whether the version that came up matches the target. The
//!      marker is the proof-of-life for "the new binary is up and answering".
//!
//!   2. **Last-notified dedup file.** The heartbeat hits GitHub for the latest
//!      release; if it is newer than current and at least 72 hours old, it
//!      sends ONE message pointing the user at `/update`. Deduped via
//!      `~/.config/phantombot/.last-update-notified` so a user who has
//!      seen-but-not-yet-installed a release is not pinged every half hour.
//!
//! Both files live next to the phantombot config so they survive binary swaps
//! and do not pollute `$HOME`.
//!
//! This slice is the whole IO/pure half: marker read/write/clear, the dedup
//! state (including the legacy plain-version file), channel routing
//! ([`pending_update_channel`]), the shared success/failure line
//! ([`render_post_restart_message`]) and the PhantomChat post-restart notify
//! ([`notify_phantomchat_post_restart`]). The compose functions that reach
//! outside this file — `runUpdateFlow` (needs `externalUpdates` +
//! `githubReleases` + `runUpdate`), `checkAndNotifyOnce` (needs
//! `githubReleases` + the Telegram transport) and `notifyPostRestartIfPending`
//! (needs the typed `[channels.telegram]` config) — land once those R5/R6/R7
//! backends are on `rust`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::paths;

/// `AUTO_UPDATE_NOTIFY_DELAY_MS`: 72 hours. New releases are held this long
/// before the automatic heartbeat heads-up; manual `phantombot update` and
/// `/update` stay immediate.
pub const AUTO_UPDATE_NOTIFY_DELAY_MS: i64 = 72 * 60 * 60 * 1000;

/// `pendingUpdatePath()`: `$XDG_CONFIG_HOME/phantombot/.pending-update.json`.
pub fn pending_update_path() -> PathBuf {
    paths::join(&paths::xdg_config_home(), "phantombot").join(".pending-update.json")
}

/// `lastNotifiedPath()`: `$XDG_CONFIG_HOME/phantombot/.last-update-notified`.
pub fn last_notified_path() -> PathBuf {
    paths::join(&paths::xdg_config_home(), "phantombot").join(".last-update-notified")
}

/* -------------------------------------------------------------------------- *
 * Pending-update marker
 * -------------------------------------------------------------------------- */

/// The marker written before a `/update` restart.
///
/// `chat_id` is a JSON number in the marker. JavaScript may write `null` here
/// (`Number(hexPubkey)` is `NaN`, and `JSON.stringify(NaN)` is `null`), and
/// the TypeScript reader never type-checks it: absent, `null` and any other
/// value pass through as read. `None` is "the key is not in the file",
/// `Some(Value::Null)` is "the key is there and null" — use [`chat_id_number`]
/// to mirror the JS number coercion (non-finite -> `null`).
#[derive(Debug, Clone, PartialEq)]
pub struct PendingUpdate {
    /// Version we expect to be running after the restart, no `v` prefix.
    pub target_version: String,
    /// Tag string (with `v`), e.g. `v1.0.99`. Used to render notifications.
    pub target_tag: String,
    /// Telegram chat to notify on success. Set when the update was triggered
    /// by an explicit `/update`; absent when it came from a non-chat path.
    pub chat_id: Option<Value>,
    /// Channel-neutral conversation key of the chat that issued `/update`,
    /// e.g. `telegram:42` or `phantomchat:<64-hex>`. The AUTHORITATIVE routing
    /// field: `chat_id` only works for Telegram (a numeric id), so a
    /// PhantomChat-origin `/update` (a hex pubkey) used to coerce to NaN and
    /// wrongly fall back to a Telegram broadcast.
    pub conversation: Option<String>,
    /// Persona whose listener handled `/update`. Used after restart to send
    /// the confirmation through the same bot in hybrid default+persona configs.
    pub persona: Option<String>,
    /// Version we were on before the update (`v1.0.42 → v1.0.99` on success).
    pub previous_version: String,
    /// ISO timestamp the marker was written. Used to flag stale markers.
    pub written_at: String,
}

/// The JS number coercion for `chat_id`: a finite number stays a JSON number
/// (whole numbers as integers, as `JSON.stringify(42)` writes them); `NaN` /
/// `±Infinity` serialize as `null`, exactly as `JSON.stringify` does.
pub fn chat_id_number(n: f64) -> Option<Value> {
    if !n.is_finite() {
        return Some(Value::Null);
    }
    if n.fract() == 0.0 && n.abs() < 9.0e15 {
        return Some(Value::from(n as i64));
    }
    Some(serde_json::Number::from_f64(n).map_or(Value::Null, Value::Number))
}

impl PendingUpdate {
    /// The marker as `JSON.stringify(p, null, 2)` writes it: field order from
    /// the TS object literal in `runUpdateFlow`, `undefined` fields omitted.
    fn to_json_text(&self) -> String {
        pretty_object(&self.to_fields())
    }

    /// The object this marker serializes to (round-trip checks only).
    #[cfg(test)]
    fn to_json(&self) -> Value {
        let mut map = serde_json::Map::new();
        for (k, v) in self.to_fields() {
            map.insert(k.into(), v);
        }
        Value::Object(map)
    }

    fn to_fields(&self) -> Vec<(&'static str, Value)> {
        let mut fields: Vec<(&'static str, Value)> = Vec::new();
        fields.push(("targetVersion", Value::String(self.target_version.clone())));
        fields.push(("targetTag", Value::String(self.target_tag.clone())));
        if let Some(chat_id) = &self.chat_id {
            fields.push(("chatId", chat_id.clone()));
        }
        if let Some(conversation) = &self.conversation {
            fields.push(("conversation", Value::String(conversation.clone())));
        }
        if let Some(persona) = &self.persona {
            fields.push(("persona", Value::String(persona.clone())));
        }
        fields.push((
            "previousVersion",
            Value::String(self.previous_version.clone()),
        ));
        fields.push(("writtenAt", Value::String(self.written_at.clone())));
        fields
    }

    /// `readPendingUpdate`'s validation: the four required strings, plus the
    /// two optional strings when present. A marker that fails is ignored
    /// (returns `None`), never thrown.
    fn from_json(v: &Value) -> Option<PendingUpdate> {
        let obj = v.as_object()?;
        let req_str = |key: &str| -> Option<String> {
            obj.get(key).and_then(Value::as_str).map(str::to_string)
        };
        let opt_str = |key: &str| -> Result<Option<String>, ()> {
            match obj.get(key) {
                None => Ok(None),
                Some(Value::String(s)) => Ok(Some(s.clone())),
                Some(_) => Err(()),
            }
        };
        let target_version = req_str("targetVersion")?;
        let target_tag = req_str("targetTag")?;
        let previous_version = req_str("previousVersion")?;
        let written_at = req_str("writtenAt")?;
        let persona = opt_str("persona").ok()?;
        let conversation = opt_str("conversation").ok()?;
        let chat_id = obj.get("chatId").cloned();
        Some(PendingUpdate {
            target_version,
            target_tag,
            chat_id,
            conversation,
            persona,
            previous_version,
            written_at,
        })
    }
}

/// A JSON object as `JSON.stringify(obj, null, 2)` writes it: keys in
/// insertion order, two-space indent, no trailing newline. `serde_json`'s
/// `Value` map sorts keys, so the field list is explicit. Every value here is
/// a scalar (string, number, null), so `Value::to_string` is the JSON text.
fn pretty_object(fields: &[(&str, Value)]) -> String {
    if fields.is_empty() {
        return "{}".into();
    }
    let mut out = String::from("{\n");
    for (i, (k, v)) in fields.iter().enumerate() {
        out.push_str("  ");
        out.push_str(&Value::String((*k).into()).to_string());
        out.push_str(": ");
        out.push_str(&v.to_string());
        if i + 1 < fields.len() {
            out.push(',');
        }
        out.push('\n');
    }
    out.push('}');
    out
}

/// Atomic write: a crash mid-write must not leave a half-parsed marker.
fn write_atomic(path: &Path, text: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let tmp = PathBuf::from(format!("{}.tmp", path.display()));
    fs::write(&tmp, text.as_bytes())?;
    fs::rename(&tmp, path)
}

/// Atomic write so a crash mid-write can't leave a half-parsed marker.
pub fn write_pending_update(p: &PendingUpdate, path: &Path) -> io::Result<()> {
    write_atomic(path, &p.to_json_text())
}

/// `undefined` if the marker doesn't exist or is unparseable.
pub fn read_pending_update(path: &Path) -> Option<PendingUpdate> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            if e.kind() != io::ErrorKind::NotFound {
                crate::log::warn(
                    "updateNotify: failed to read pending-update marker",
                    &[
                        ("error", Value::String(e.to_string())),
                        ("path", Value::String(path.display().to_string())),
                    ],
                );
            }
            return None;
        }
    };
    let parsed: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            crate::log::warn(
                "updateNotify: pending-update marker is unparseable JSON",
                &[
                    ("error", Value::String(e.to_string())),
                    ("path", Value::String(path.display().to_string())),
                ],
            );
            return None;
        }
    };
    let out = PendingUpdate::from_json(&parsed);
    if out.is_none() {
        crate::log::warn(
            "updateNotify: pending-update marker missing required fields",
            &[("path", Value::String(path.display().to_string()))],
        );
    }
    out
}

/// Idempotent: a missing marker is a no-op.
pub fn clear_pending_update(path: &Path) {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => {
            crate::log::warn(
                "updateNotify: failed to clear pending-update marker",
                &[
                    ("error", Value::String(e.to_string())),
                    ("path", Value::String(path.display().to_string())),
                ],
            );
        }
    }
}

/* -------------------------------------------------------------------------- *
 * Last-notified dedup file
 * -------------------------------------------------------------------------- */

#[derive(Debug, Clone, PartialEq)]
struct LastNotifiedState {
    version: String,
    first_seen_at: String,
    notified_at: Option<String>,
}

impl LastNotifiedState {
    fn to_json_text(&self) -> String {
        let mut fields: Vec<(&str, Value)> = vec![
            ("version", Value::String(self.version.clone())),
            ("firstSeenAt", Value::String(self.first_seen_at.clone())),
        ];
        if let Some(notified_at) = &self.notified_at {
            fields.push(("notifiedAt", Value::String(notified_at.clone())));
        }
        pretty_object(&fields)
    }

    fn from_json(v: &Value) -> Option<LastNotifiedState> {
        let obj = v.as_object()?;
        let version = obj.get("version").and_then(Value::as_str)?;
        let first_seen_at = obj.get("firstSeenAt").and_then(Value::as_str)?;
        let notified_at = match obj.get("notifiedAt") {
            None => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => return None,
        };
        Some(LastNotifiedState {
            version: version.to_string(),
            first_seen_at: first_seen_at.to_string(),
            notified_at,
        })
    }
}

/// `parseLastNotifiedState`. The file may also be the OLD plain-version dedup
/// file (one version on a line): that is treated as already notified, so
/// existing installs do not get re-pinged after upgrading. Whitespace is
/// trimmed with JavaScript's `trim` (BOM/NEL included).
fn parse_last_notified_state(text: &str) -> Option<LastNotifiedState> {
    let trimmed = crate::js::trim(text);
    if trimmed.is_empty() {
        return None;
    }
    if !trimmed.starts_with('{') {
        // Back-compat for the old plain-version dedup file.
        let legacy_time = "1970-01-01T00:00:00.000Z".to_string();
        return Some(LastNotifiedState {
            version: trimmed.to_string(),
            first_seen_at: legacy_time.clone(),
            notified_at: Some(legacy_time),
        });
    }
    let parsed: Value = serde_json::from_str(trimmed).ok()?;
    LastNotifiedState::from_json(&parsed)
}

fn read_last_notified_state(path: &Path) -> Option<LastNotifiedState> {
    match fs::read_to_string(path) {
        Ok(text) => parse_last_notified_state(&text),
        Err(e) => {
            if e.kind() != io::ErrorKind::NotFound {
                crate::log::warn(
                    "updateNotify: failed to read last-notified",
                    &[
                        ("error", Value::String(e.to_string())),
                        ("path", Value::String(path.display().to_string())),
                    ],
                );
            }
            None
        }
    }
}

fn write_last_notified_state(state: &LastNotifiedState, path: &Path) -> io::Result<()> {
    write_atomic(path, &state.to_json_text())
}

/// The version the heartbeat last notified about, or `None` when there is
/// nothing deduped yet (or the state has no `notifiedAt`).
pub fn read_last_notified(path: &Path) -> Option<String> {
    let state = read_last_notified_state(path)?;
    state.notified_at?;
    Some(state.version)
}

/// Record `version` as notified now (`firstSeenAt` = `notifiedAt` = now).
pub fn write_last_notified(version: &str, path: &Path) -> io::Result<()> {
    let now = crate::js::iso(crate::js::now_ms());
    write_last_notified_state(
        &LastNotifiedState {
            version: version.to_string(),
            first_seen_at: now.clone(),
            notified_at: Some(now),
        },
        path,
    )
}

/* -------------------------------------------------------------------------- *
 * Post-restart routing + message
 * -------------------------------------------------------------------------- */

/// Which channel a pending-update marker should be confirmed back on.
/// Derived from the channel-neutral `conversation` key. Legacy markers
/// without `conversation` (or with a `telegram:` prefix) are Telegram — that
/// is the only channel older binaries and the heartbeat path ever wrote.
pub fn pending_update_channel(marker_conversation: Option<&str>) -> &'static str {
    match marker_conversation {
        // `if (!conv) return "telegram"`: absent and the empty string are both
        // falsy in JavaScript.
        None | Some("") => "telegram",
        Some(c) if c.starts_with("phantomchat:") => "phantomchat",
        Some(c) if c.starts_with("telegram:") => "telegram",
        Some(_) => "other",
    }
}

/// The success/failure line shown after a restart. Shared by every channel's
/// post-restart notify so PhantomChat and Telegram render identically.
///
/// Returns `(success, message)`.
pub fn render_post_restart_message(
    marker: &PendingUpdate,
    current_version: &str,
) -> (bool, String) {
    let success = marker.target_version == current_version;
    let message = if success {
        format!(
            "✅ Updated to {} (was v{}). Back online.",
            marker.target_tag, marker.previous_version
        )
    } else {
        format!(
            "⚠️ Update to {} didn't take — still on v{}. Check phantombot logs and try /update again.",
            marker.target_tag, current_version
        )
    };
    (success, message)
}

/* -------------------------------------------------------------------------- *
 * Post-restart confirmation — PhantomChat origin
 * -------------------------------------------------------------------------- */

/// Minimal transport seam: just enough to DM a hex pubkey. The real
/// PhantomChat transport satisfies this; tests pass a fake.
pub trait PhantomchatNotifyTransport {
    fn send_message(&self, conversation_id: &str, text: &str) -> Result<(), String>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhantomchatNotifyStatus {
    /// Nothing pending.
    NoMarker,
    /// Marker exists but is not a PhantomChat origin.
    NotPhantomchat,
    /// PhantomChat marker, but a different persona owns it.
    NotThisPersona,
    SuccessNotified,
    FailureNotified,
}

impl PhantomchatNotifyStatus {
    /// The TS status string.
    pub fn as_str(self) -> &'static str {
        match self {
            PhantomchatNotifyStatus::NoMarker => "no_marker",
            PhantomchatNotifyStatus::NotPhantomchat => "not_phantomchat",
            PhantomchatNotifyStatus::NotThisPersona => "not_this_persona",
            PhantomchatNotifyStatus::SuccessNotified => "success_notified",
            PhantomchatNotifyStatus::FailureNotified => "failure_notified",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PhantomchatNotifyResult {
    pub status: PhantomchatNotifyStatus,
    pub marker: Option<PendingUpdate>,
}

/// PhantomChat counterpart to `notifyPostRestartIfPending`. Run once per
/// PhantomChat persona at startup (after its relay transport is built). It
/// claims a pending-update marker ONLY when the marker came from PhantomChat
/// AND names this persona, then DMs the success/failure line straight back to
/// the originating pubkey — the conversation `/update` was typed in — and
/// clears the marker so no other listener re-sends it.
///
/// Multi-persona safety: a marker whose `persona` is someone else's is left
/// untouched (`NotThisPersona`) so the persona that actually handled
/// `/update` is the one that confirms it. Telegram-origin markers are ignored
/// here (`NotPhantomchat`) and handled by the Telegram path.
pub fn notify_phantomchat_post_restart(
    persona: &str,
    transport: &dyn PhantomchatNotifyTransport,
    current_version: &str,
    pending_path: &Path,
) -> PhantomchatNotifyResult {
    let marker = match read_pending_update(pending_path) {
        Some(m) => m,
        None => {
            return PhantomchatNotifyResult {
                status: PhantomchatNotifyStatus::NoMarker,
                marker: None,
            }
        }
    };
    if pending_update_channel(marker.conversation.as_deref()) != "phantomchat" {
        return PhantomchatNotifyResult {
            status: PhantomchatNotifyStatus::NotPhantomchat,
            marker: Some(marker),
        };
    }
    // A PhantomChat marker should always name the persona that handled it, so
    // a multi-persona box only lets the right listener claim it. If persona is
    // unset we don't guess — leave it.
    if marker.persona.as_deref() != Some(persona) {
        return PhantomchatNotifyResult {
            status: PhantomchatNotifyStatus::NotThisPersona,
            marker: Some(marker),
        };
    }

    // conversation is "phantomchat:<hex>"; the recipient is the bare hex pubkey.
    let recipient_hex = marker
        .conversation
        .as_deref()
        .unwrap_or("")
        .strip_prefix("phantomchat:")
        .unwrap_or("");
    let (success, message) = render_post_restart_message(&marker, current_version);
    let status = if success {
        PhantomchatNotifyStatus::SuccessNotified
    } else {
        PhantomchatNotifyStatus::FailureNotified
    };

    if let Err(e) = transport.send_message(recipient_hex, &message) {
        crate::log::warn(
            "updateNotify: phantomchat post-restart notify send failed",
            &[
                ("persona", Value::String(persona.to_string())),
                ("error", Value::String(e)),
            ],
        );
        // Send failed — leave the marker in place so a later restart can
        // retry. There's exactly one recipient here, so retry can't
        // double-spam a group.
        return PhantomchatNotifyResult {
            status,
            marker: Some(marker),
        };
    }

    clear_pending_update(pending_path);
    PhantomchatNotifyResult {
        status,
        marker: Some(marker),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn tmpdir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn marker() -> PendingUpdate {
        PendingUpdate {
            target_version: "1.0.99".into(),
            target_tag: "v1.0.99".into(),
            chat_id: Some(Value::from(42)),
            conversation: None,
            persona: Some("miles".into()),
            previous_version: "1.0.42".into(),
            written_at: "2026-05-11T09:00:00.000Z".into(),
        }
    }

    fn pc_marker(persona: &str, current_target: &str) -> PendingUpdate {
        PendingUpdate {
            target_version: current_target.into(),
            target_tag: "v1.0.99".into(),
            chat_id: None,
            conversation: Some(format!("phantomchat:{}", "ab".repeat(32))),
            persona: Some(persona.into()),
            previous_version: "1.0.42".into(),
            written_at: "2026-06-28T00:00:00Z".into(),
        }
    }

    struct FakePhantomchatTransport {
        sent: RefCell<Vec<(String, String)>>,
        should_fail: bool,
    }

    impl FakePhantomchatTransport {
        fn new() -> Self {
            FakePhantomchatTransport {
                sent: RefCell::new(Vec::new()),
                should_fail: false,
            }
        }
        fn failing() -> Self {
            FakePhantomchatTransport {
                sent: RefCell::new(Vec::new()),
                should_fail: true,
            }
        }
        fn sent(&self) -> Vec<(String, String)> {
            self.sent.borrow().clone()
        }
    }

    impl PhantomchatNotifyTransport for FakePhantomchatTransport {
        fn send_message(&self, conversation_id: &str, text: &str) -> Result<(), String> {
            if self.should_fail {
                return Err("fake send failure".into());
            }
            self.sent
                .borrow_mut()
                .push((conversation_id.to_string(), text.to_string()));
            Ok(())
        }
    }

    // ---- pending-update marker -------------------------------------------

    #[test]
    fn write_read_round_trip_preserves_all_fields() {
        let dir = tmpdir();
        let path = dir.path().join(".pending-update.json");
        let m = marker();
        write_pending_update(&m, &path).unwrap();
        assert_eq!(read_pending_update(&path), Some(m));
    }

    #[test]
    fn read_returns_none_when_missing() {
        let dir = tmpdir();
        assert_eq!(
            read_pending_update(&dir.path().join("nonexistent.json")),
            None
        );
    }

    #[test]
    fn read_returns_none_on_malformed_json() {
        let dir = tmpdir();
        let path = dir.path().join(".pending-update.json");
        fs::write(&path, "{not json").unwrap();
        assert_eq!(read_pending_update(&path), None);
    }

    #[test]
    fn read_rejects_markers_missing_required_fields() {
        let dir = tmpdir();
        let path = dir.path().join(".pending-update.json");
        fs::write(&path, r#"{"targetVersion":"1.0.99"}"#).unwrap();
        assert_eq!(read_pending_update(&path), None);
    }

    #[test]
    fn read_rejects_wrong_typed_optional_fields() {
        let dir = tmpdir();
        let path = dir.path().join(".pending-update.json");
        let body = r#"{"targetVersion":"1.0.99","targetTag":"v1.0.99","persona":7,"previousVersion":"1.0.42","writtenAt":"2026-05-11T00:00:00Z"}"#;
        fs::write(&path, body).unwrap();
        assert_eq!(read_pending_update(&path), None);
        let body = r#"{"targetVersion":"1.0.99","targetTag":"v1.0.99","conversation":false,"previousVersion":"1.0.42","writtenAt":"2026-05-11T00:00:00Z"}"#;
        fs::write(&path, body).unwrap();
        assert_eq!(read_pending_update(&path), None);
    }

    #[test]
    fn clear_is_idempotent() {
        let dir = tmpdir();
        let path = dir.path().join(".pending-update.json");
        // Absent: no-op.
        clear_pending_update(&path);
        // Present: removed.
        write_pending_update(&marker(), &path).unwrap();
        clear_pending_update(&path);
        assert_eq!(read_pending_update(&path), None);
    }

    #[test]
    fn chat_id_is_optional() {
        let dir = tmpdir();
        let path = dir.path().join(".pending-update.json");
        let m = PendingUpdate {
            chat_id: None,
            persona: None,
            ..marker()
        };
        write_pending_update(&m, &path).unwrap();
        let read = read_pending_update(&path).unwrap();
        assert_eq!(read.chat_id, None);
        assert_eq!(read.target_tag, "v1.0.99");
    }

    #[test]
    fn json_matches_json_stringify_pretty_without_undefined_fields() {
        let dir = tmpdir();
        let path = dir.path().join(".pending-update.json");
        let m = PendingUpdate {
            chat_id: None,
            conversation: Some("phantomchat:abc".into()),
            persona: Some("lena".into()),
            ..marker()
        };
        write_pending_update(&m, &path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(
            text,
            "{\n  \"targetVersion\": \"1.0.99\",\n  \"targetTag\": \"v1.0.99\",\n  \"conversation\": \"phantomchat:abc\",\n  \"persona\": \"lena\",\n  \"previousVersion\": \"1.0.42\",\n  \"writtenAt\": \"2026-05-11T09:00:00.000Z\"\n}"
        );
        // No trailing newline (JSON.stringify writes none).
        assert!(!text.ends_with('\n'));
    }

    #[test]
    fn write_creates_parent_directories() {
        let dir = tmpdir();
        let path = dir
            .path()
            .join("nested")
            .join("config")
            .join(".pending-update.json");
        write_pending_update(&marker(), &path).unwrap();
        assert!(path.exists());
        // The temp file is renamed away, not left behind.
        assert!(!dir
            .path()
            .join("nested")
            .join("config")
            .join(".pending-update.json.tmp")
            .exists());
    }

    #[test]
    fn chat_id_number_mirrors_the_js_coercion() {
        assert_eq!(chat_id_number(42.0), Some(Value::from(42)));
        assert_eq!(chat_id_number(f64::NAN), Some(Value::Null));
        assert_eq!(chat_id_number(f64::INFINITY), Some(Value::Null));
        // A NaN chat id serializes as null, like JSON.stringify(NaN).
        let m = PendingUpdate {
            chat_id: chat_id_number(f64::NAN),
            conversation: Some("phantomchat:abc".into()),
            ..marker()
        };
        let text = m.to_json_text();
        assert!(text.contains("\"chatId\": null"));
        // Reading it back keeps the present null.
        assert_eq!(
            PendingUpdate::from_json(&m.to_json()).unwrap().chat_id,
            Some(Value::Null)
        );
    }

    // ---- last-notified dedup ---------------------------------------------

    #[test]
    fn last_notified_round_trip() {
        let dir = tmpdir();
        let path = dir.path().join(".last-update-notified");
        write_last_notified("1.0.99", &path).unwrap();
        assert_eq!(read_last_notified(&path), Some("1.0.99".into()));
    }

    #[test]
    fn last_notified_missing_is_none() {
        let dir = tmpdir();
        assert_eq!(read_last_notified(&dir.path().join("absent")), None);
    }

    #[test]
    fn last_notified_trims_whitespace_on_read() {
        let dir = tmpdir();
        let path = dir.path().join(".last-update-notified");
        fs::write(&path, "  1.0.99  \n").unwrap();
        assert_eq!(read_last_notified(&path), Some("1.0.99".into()));
    }

    #[test]
    fn legacy_plain_version_file_counts_as_already_notified() {
        let state = parse_last_notified_state("1.0.90").unwrap();
        assert_eq!(state.version, "1.0.90");
        assert_eq!(state.first_seen_at, "1970-01-01T00:00:00.000Z");
        assert_eq!(
            state.notified_at.as_deref(),
            Some("1970-01-01T00:00:00.000Z")
        );
    }

    #[test]
    fn last_notified_empty_or_invalid_is_none() {
        assert_eq!(parse_last_notified_state("   \n"), None);
        assert_eq!(parse_last_notified_state("{\"version\":\"1.0.99\"}"), None);
        assert_eq!(
            parse_last_notified_state(
                "{\"version\":\"1.0.99\",\"firstSeenAt\":\"x\",\"notifiedAt\":1}"
            ),
            None
        );
        assert_eq!(parse_last_notified_state("{not json"), None);
    }

    #[test]
    fn last_notified_without_notified_at_reads_as_none() {
        let dir = tmpdir();
        let path = dir.path().join(".last-update-notified");
        fs::write(
            &path,
            "{\n  \"version\": \"1.0.99\",\n  \"firstSeenAt\": \"2026-05-01T00:00:00.000Z\"\n}",
        )
        .unwrap();
        assert_eq!(read_last_notified(&path), None);
        // The raw state is still parsed (firstSeenAt is kept for the delay).
        let state = read_last_notified_state(&path).unwrap();
        assert_eq!(state.version, "1.0.99");
        assert_eq!(state.notified_at, None);
    }

    #[test]
    fn last_notified_file_is_pretty_json_with_the_ts_shape() {
        let dir = tmpdir();
        let path = dir.path().join(".last-update-notified");
        write_last_notified("1.0.99", &path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let parsed: Value = serde_json::from_str(&text).unwrap();
        let obj = parsed.as_object().unwrap();
        assert_eq!(obj["version"], "1.0.99");
        assert_eq!(obj["firstSeenAt"], obj["notifiedAt"]);
        assert!(obj["notifiedAt"].as_str().unwrap().ends_with('Z'));
        assert!(text.starts_with("{\n  \"version\": \"1.0.99\",\n  \"firstSeenAt\": \""));
    }

    // ---- routing + message ------------------------------------------------

    #[test]
    fn pending_update_channel_from_conversation_key() {
        assert_eq!(pending_update_channel(None), "telegram");
        assert_eq!(pending_update_channel(Some("telegram:42")), "telegram");
        assert_eq!(
            pending_update_channel(Some("phantomchat:abcdef")),
            "phantomchat"
        );
        assert_eq!(pending_update_channel(Some("slack:1")), "other");
        // The empty string is falsy in JS, so it reads as telegram.
        assert_eq!(pending_update_channel(Some("")), "telegram");
    }

    #[test]
    fn render_post_restart_message_success_and_failure() {
        let m = marker();
        let (success, message) = render_post_restart_message(&m, "1.0.99");
        assert!(success);
        assert_eq!(message, "✅ Updated to v1.0.99 (was v1.0.42). Back online.");
        let (success, message) = render_post_restart_message(&m, "1.0.42");
        assert!(!success);
        assert_eq!(
            message,
            "⚠️ Update to v1.0.99 didn't take — still on v1.0.42. Check phantombot logs and try /update again."
        );
    }

    // ---- notifyPhantomchatPostRestart -------------------------------------

    #[test]
    fn phantomchat_matching_persona_success_dms_pubkey_and_clears_marker() {
        let dir = tmpdir();
        let path = dir.path().join(".pending-update.json");
        let hex = "ab".repeat(32);
        write_pending_update(&pc_marker("lena", "1.0.99"), &path).unwrap();
        let transport = FakePhantomchatTransport::new();
        let r = notify_phantomchat_post_restart("lena", &transport, "1.0.99", &path);
        assert_eq!(r.status, PhantomchatNotifyStatus::SuccessNotified);
        assert_eq!(r.status.as_str(), "success_notified");
        let sent = transport.sent();
        assert_eq!(sent.len(), 1);
        // Sent to the bare hex pubkey (no "phantomchat:" prefix).
        assert_eq!(sent[0].0, hex);
        assert!(sent[0].1.contains('✅'));
        assert!(sent[0].1.contains("v1.0.99"));
        assert_eq!(read_pending_update(&path), None);
    }

    #[test]
    fn phantomchat_version_mismatch_sends_failure_dm_and_clears_marker() {
        let dir = tmpdir();
        let path = dir.path().join(".pending-update.json");
        write_pending_update(&pc_marker("lena", "1.0.99"), &path).unwrap();
        let transport = FakePhantomchatTransport::new();
        let r = notify_phantomchat_post_restart("lena", &transport, "1.0.42", &path);
        assert_eq!(r.status, PhantomchatNotifyStatus::FailureNotified);
        let sent = transport.sent();
        assert!(sent[0].1.contains('⚠'));
        assert_eq!(read_pending_update(&path), None);
    }

    #[test]
    fn phantomchat_different_persona_leaves_marker_untouched() {
        let dir = tmpdir();
        let path = dir.path().join(".pending-update.json");
        write_pending_update(&pc_marker("lena", "1.0.99"), &path).unwrap();
        let transport = FakePhantomchatTransport::new();
        let r = notify_phantomchat_post_restart("kai", &transport, "1.0.99", &path);
        assert_eq!(r.status, PhantomchatNotifyStatus::NotThisPersona);
        assert!(transport.sent().is_empty());
        assert!(read_pending_update(&path).is_some());
    }

    #[test]
    fn phantomchat_ignores_telegram_origin_marker() {
        let dir = tmpdir();
        let path = dir.path().join(".pending-update.json");
        let m = PendingUpdate {
            conversation: Some("telegram:42".into()),
            persona: None,
            ..marker()
        };
        write_pending_update(&m, &path).unwrap();
        let transport = FakePhantomchatTransport::new();
        let r = notify_phantomchat_post_restart("lena", &transport, "1.0.99", &path);
        assert_eq!(r.status, PhantomchatNotifyStatus::NotPhantomchat);
        assert!(transport.sent().is_empty());
        assert!(read_pending_update(&path).is_some());
    }

    #[test]
    fn phantomchat_marker_without_persona_is_not_claimed() {
        let dir = tmpdir();
        let path = dir.path().join(".pending-update.json");
        let mut m = pc_marker("lena", "1.0.99");
        m.persona = None;
        write_pending_update(&m, &path).unwrap();
        let transport = FakePhantomchatTransport::new();
        let r = notify_phantomchat_post_restart("lena", &transport, "1.0.99", &path);
        assert_eq!(r.status, PhantomchatNotifyStatus::NotThisPersona);
        assert!(read_pending_update(&path).is_some());
    }

    #[test]
    fn phantomchat_send_failure_keeps_marker_for_retry() {
        let dir = tmpdir();
        let path = dir.path().join(".pending-update.json");
        write_pending_update(&pc_marker("lena", "1.0.99"), &path).unwrap();
        let transport = FakePhantomchatTransport::failing();
        let r = notify_phantomchat_post_restart("lena", &transport, "1.0.99", &path);
        // Still reports the would-be outcome, but keeps the marker (one
        // recipient, so a retry can't double-spam).
        assert_eq!(r.status, PhantomchatNotifyStatus::SuccessNotified);
        assert!(read_pending_update(&path).is_some());
    }

    #[test]
    fn phantomchat_no_marker_is_a_noop() {
        let dir = tmpdir();
        let path = dir.path().join(".pending-update.json");
        let transport = FakePhantomchatTransport::new();
        let r = notify_phantomchat_post_restart("lena", &transport, "1.0.99", &path);
        assert_eq!(r.status, PhantomchatNotifyStatus::NoMarker);
        assert_eq!(r.marker, None);
        assert!(transport.sent().is_empty());
    }

    #[test]
    fn phantomchat_malformed_marker_reads_as_no_marker() {
        let dir = tmpdir();
        let path = dir.path().join(".pending-update.json");
        fs::write(&path, "{not json").unwrap();
        let transport = FakePhantomchatTransport::new();
        let r = notify_phantomchat_post_restart("lena", &transport, "1.0.99", &path);
        assert_eq!(r.status, PhantomchatNotifyStatus::NoMarker);
        // The malformed file is left alone (same as the TS test).
        assert_eq!(fs::read_to_string(&path).unwrap(), "{not json");
    }

    #[test]
    fn paths_are_under_xdg_config_home() {
        let p = pending_update_path();
        assert!(p.ends_with("phantombot/.pending-update.json"));
        let l = last_notified_path();
        assert!(l.ends_with("phantombot/.last-update-notified"));
    }
}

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
//! This module holds the IO/pure half — marker read/write/clear, the dedup
//! state (including the legacy plain-version file), channel routing
//! ([`pending_update_channel`]), the shared success/failure line
//! ([`render_post_restart_message`]) and the PhantomChat post-restart notify
//! ([`notify_phantomchat_post_restart`]) — plus the three compose flows:
//! `runUpdateFlow` ([`run_update_flow`]), `checkAndNotifyOnce`
//! ([`check_and_notify_once`]) and `notifyPostRestartIfPending`
//! ([`notify_post_restart_if_pending`]). The flows reach the network, the
//! updater and the Telegram transport through seam traits
//! ([`UpdateFlowDeps`], [`HeartbeatNotifyDeps`],
//! [`PostRestartTelegramDeps`]); the wiring plugs in `externalUpdates`,
//! `githubReleases`, `runUpdate`, `services/platform` and the Telegram
//! transport once those backends are on `rust`.

use std::collections::BTreeMap;
use std::fs;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use serde_json::Value;

use crate::config::Config;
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
/// PhantomChat transport satisfies this; tests pass a fake. The send is a
/// boxed local future so the caller can drive it on the engine's own
/// single-threaded runtime (`&dyn` stays object safe).
pub trait PhantomchatNotifyTransport {
    fn send_message<'a>(
        &'a self,
        conversation_id: &'a str,
        text: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + 'a>>;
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
pub async fn notify_phantomchat_post_restart(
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

    if let Err(e) = transport.send_message(recipient_hex, &message).await {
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

/* -------------------------------------------------------------------------- *
 * Compose: the /update flow (runUpdateFlow)
 * -------------------------------------------------------------------------- */

/// `DEFAULT_UPDATE_CHANNEL` (src/lib/githubReleases.ts).
pub const DEFAULT_UPDATE_CHANNEL: &str = "stable";

/// What the flows read off a `LatestRelease` (src/lib/githubReleases.ts).
#[derive(Debug, Clone, PartialEq)]
pub struct UpdateRelease {
    pub version: String,
    pub tag: String,
    pub published_at: Option<String>,
}

/// `process.platform` for this build.
pub fn default_proc_platform() -> String {
    match std::env::consts::OS {
        "macos" => "darwin".into(),
        "windows" => "win32".into(),
        other => other.into(),
    }
}

/// `process.arch` for this build.
pub fn default_proc_arch() -> String {
    match std::env::consts::ARCH {
        "x86_64" => "x64".into(),
        "aarch64" => "arm64".into(),
        other => other.into(),
    }
}

/// What the flow hands the `runUpdate` CLI handler.
#[derive(Debug, Clone, PartialEq)]
pub struct RunUpdateRequest<'a> {
    /// Always `true`: `/update` is an explicit request.
    pub force: bool,
    /// Always `false`: the caller sends the reply first, then restarts.
    pub restart: bool,
    /// The ring just resolved, so the swap cannot pick a different one.
    pub channel: &'a str,
    pub current_version: &'a str,
    pub proc_platform: Option<&'a str>,
    pub proc_arch: Option<&'a str>,
}

/// `runUpdateFlow`'s reach-outs, as a seam: tests pass fakes exactly like the
/// TypeScript suite does. `update/flow_host.rs` (`SystemUpdateFlowDeps`)
/// supplies the real backends (external manager detection, releases, the
/// `runUpdate` action and `services/platform.rs`'s `self_restart`).
pub trait UpdateFlowDeps {
    /// `detectExternalUpdateManager` + `externalUpdateMessage`: `Some(reply)`
    /// when a package manager (mise, ...) owns this binary.
    fn external_manager_reply(
        &mut self,
        bin_path: Option<&str>,
        env: Option<&BTreeMap<String, String>>,
    ) -> Option<String>;
    /// `detectSupportedTarget(platform, arch)`.
    fn detect_target(&mut self, platform: &str, arch: &str) -> Option<String>;
    /// `findLatestRelease` for the resolved ring.
    fn find_latest_release(&mut self, target: &str, channel: &str)
        -> Result<UpdateRelease, String>;
    /// `runUpdate`: the process exit code (0 = the binary was swapped).
    fn run_update(&mut self, request: &RunUpdateRequest<'_>) -> i32;
    /// `selfRestart`: `Err(stderr)` when the restart did not go out.
    fn self_restart(&mut self, platform: &str) -> Result<(), String>;
}

pub struct RunUpdateFlowInput<'a> {
    pub config: &'a Config,
    pub current_version: &'a str,
    /// Chat that issued `/update` (persisted into the marker).
    pub chat_id: f64,
    /// Channel-neutral conversation key that issued `/update`.
    pub conversation: Option<&'a str>,
    /// Persona whose listener handled `/update`.
    pub persona: Option<&'a str>,
    pub pending_path: Option<&'a Path>,
    pub last_notified_path: Option<&'a Path>,
    pub proc_platform: Option<&'a str>,
    pub proc_arch: Option<&'a str>,
    /// Binary path for package-manager detection (`process.execPath`).
    pub bin_path: Option<&'a str>,
    /// Environment for package-manager detection (`process.env`).
    pub env: Option<&'a BTreeMap<String, String>>,
}

/// The restart trigger a successful swap hands back. Invoke it through
/// [`invoke_restart`] after the reply has been sent.
#[derive(Debug, Clone, PartialEq)]
pub struct RestartTrigger {
    platform: String,
}

/// Fire the restart the flow staged. POSIX delegates to the supervisor;
/// Windows exits cleanly and lets the keep-alive task relaunch from the
/// swapped binary. A failed restart logs and leaves the marker in place so a
/// manual restart still surfaces the result.
pub fn invoke_restart(trigger: RestartTrigger, deps: &mut dyn UpdateFlowDeps) {
    if let Err(stderr) = deps.self_restart(&trigger.platform) {
        crate::log::error(
            "updateNotify: restart failed after binary swap",
            &[("stderr", Value::String(stderr))],
        );
    }
}

/// What to tell the user via the channel, plus the restart trigger.
pub struct UpdateFlowResult {
    pub reply: String,
    /// Set when the flow staged a successful binary swap. The caller MUST send
    /// `reply` first, THEN call [`invoke_restart`] — invoking it from inside
    /// the handler would race the send against a `systemctl restart` that
    /// SIGTERMs us.
    pub restart: Option<RestartTrigger>,
}

/// The `/update` command's core. Idempotent — already on latest returns a
/// no-op reply without touching the filesystem. `Err` mirrors the TS promise
/// rejection on a marker write failure.
pub fn run_update_flow(
    input: &RunUpdateFlowInput<'_>,
    deps: &mut dyn UpdateFlowDeps,
) -> Result<UpdateFlowResult, String> {
    let platform = input
        .proc_platform
        .map(str::to_string)
        .unwrap_or_else(default_proc_platform);
    let arch = input
        .proc_arch
        .map(str::to_string)
        .unwrap_or_else(default_proc_arch);

    // A package manager owns this binary: say so before the network, the
    // marker or the binary. Checked first so the answer is the same on every
    // platform.
    if let Some(reply) = deps.external_manager_reply(input.bin_path, input.env) {
        return Ok(UpdateFlowResult {
            reply,
            restart: None,
        });
    }

    let Some(target) = deps.detect_target(&platform, &arch) else {
        return Ok(UpdateFlowResult {
            reply: format!(
                "can't self-update on this host: phantombot only ships binaries for linux-x64, linux-arm64, darwin-x64, darwin-arm64, windows-x64, and windows-arm64 (this machine reports platform={platform} arch={arch})"
            ),
            restart: None,
        });
    };

    // Same ring the `update` CLI would install from, so `/update` can never
    // pull a build the host's configured channel would not have offered.
    let channel = input
        .config
        .update_channel
        .clone()
        .unwrap_or_else(|| DEFAULT_UPDATE_CHANNEL.to_string());
    let release = match deps.find_latest_release(&target, &channel) {
        Ok(release) => release,
        Err(error) => {
            return Ok(UpdateFlowResult {
                reply: format!("couldn't check for updates: {error}"),
                restart: None,
            })
        }
    };

    // Idempotent no-op: already current.
    if release.version == input.current_version {
        return Ok(UpdateFlowResult {
            reply: format!("already on {} — nothing to do", release.tag),
            restart: None,
        });
    }

    let pending_path = input
        .pending_path
        .map(Path::to_path_buf)
        .unwrap_or_else(pending_update_path);
    let last_notified_path = input
        .last_notified_path
        .map(Path::to_path_buf)
        .unwrap_or_else(last_notified_path);

    // Write the marker BEFORE touching the binary: if anything up to the
    // restart goes wrong, a manual restart still surfaces the result. A swap
    // failure clears it again below.
    write_pending_update(
        &PendingUpdate {
            target_version: release.version.clone(),
            target_tag: release.tag.clone(),
            chat_id: Some(chat_id_number(input.chat_id).unwrap_or(Value::Null)),
            conversation: input.conversation.map(str::to_string),
            persona: input.persona.map(str::to_string),
            previous_version: input.current_version.to_string(),
            written_at: crate::js::iso(crate::js::now_ms()),
        },
        &pending_path,
    )
    .map_err(|e| e.to_string())?;

    // Run the in-process update: download, SHA256-verify, swap atomically.
    // `restart: false` — the reply goes out before the restart kills us.
    let request = RunUpdateRequest {
        force: true,
        restart: false,
        channel: &channel,
        current_version: input.current_version,
        proc_platform: input.proc_platform,
        proc_arch: input.proc_arch,
    };
    let exit_code = deps.run_update(&request);
    if exit_code != 0 {
        clear_pending_update(&pending_path);
        return Ok(UpdateFlowResult {
            reply: format!(
                "update to {} failed during download/install (exit {exit_code}). Check phantombot logs.",
                release.tag
            ),
            restart: None,
        });
    }

    // Refresh the dedup cache so the heartbeat does not immediately re-notify
    // "v1.0.99 available" while we are mid-restart.
    if let Err(error) = write_last_notified(&release.version, &last_notified_path) {
        crate::log::warn(
            "updateNotify: failed to write last-notified",
            &[("error", Value::String(error.to_string()))],
        );
    }

    Ok(UpdateFlowResult {
        reply: format!(
            "installed {} (was {}). Restarting now to load the new binary…",
            release.tag, input.current_version
        ),
        restart: Some(RestartTrigger { platform }),
    })
}

/* -------------------------------------------------------------------------- *
 * Compose: heartbeat check + once-per-version notify (checkAndNotifyOnce)
 * -------------------------------------------------------------------------- */

/// `[channels.telegram]` / `channels.telegramPersonas.<persona>` as these
/// flows read it: the token and the numeric allowlist. R5 owns the typed
/// account; this module only reads the two fields.
#[derive(Debug, Clone, PartialEq)]
pub struct TelegramNotifyAccount {
    pub token: String,
    pub allowed_user_ids: Vec<Value>,
}

/// Parse one Telegram account object. `None` when the value is not an object
/// or carries no string `token` (the config loader guarantees both in TS).
fn parse_telegram_account(v: Option<&Value>) -> Option<TelegramNotifyAccount> {
    let obj = v?.as_object()?;
    let token = obj.get("token").and_then(Value::as_str)?.to_string();
    let allowed = obj
        .get("allowedUserIds")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Some(TelegramNotifyAccount {
        token,
        allowed_user_ids: allowed,
    })
}

pub struct CheckAndNotifyOnceInput<'a> {
    pub config: &'a Config,
    pub current_version: &'a str,
    pub now_ms: Option<f64>,
    pub last_notified_path: Option<&'a Path>,
    pub proc_platform: Option<&'a str>,
    pub proc_arch: Option<&'a str>,
    pub bin_path: Option<&'a str>,
    pub env: Option<&'a BTreeMap<String, String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckStatus {
    NoTelegram,
    ExternallyManaged,
    NoTarget,
    ReleaseCheckFailed,
    AlreadyCurrent,
    WaitingDelay,
    AlreadyNotified,
    NoAllowedUsers,
    Notified,
}

impl CheckStatus {
    /// The TS status string.
    pub fn as_str(self) -> &'static str {
        match self {
            CheckStatus::NoTelegram => "no_telegram",
            CheckStatus::ExternallyManaged => "externally_managed",
            CheckStatus::NoTarget => "no_target",
            CheckStatus::ReleaseCheckFailed => "release_check_failed",
            CheckStatus::AlreadyCurrent => "already_current",
            CheckStatus::WaitingDelay => "waiting_delay",
            CheckStatus::AlreadyNotified => "already_notified",
            CheckStatus::NoAllowedUsers => "no_allowed_users",
            CheckStatus::Notified => "notified",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CheckAndNotifyOnceResult {
    pub status: CheckStatus,
    pub latest_version: Option<String>,
    pub notified_recipients: Option<u32>,
    pub error: Option<String>,
}

impl CheckAndNotifyOnceResult {
    fn status(status: CheckStatus) -> Self {
        CheckAndNotifyOnceResult {
            status,
            latest_version: None,
            notified_recipients: None,
            error: None,
        }
    }

    fn with_latest(status: CheckStatus, latest_version: &str) -> Self {
        CheckAndNotifyOnceResult {
            status,
            latest_version: Some(latest_version.to_string()),
            notified_recipients: None,
            error: None,
        }
    }
}

/// `checkAndNotifyOnce`'s reach-outs, as a seam.
pub trait HeartbeatNotifyDeps {
    /// `detectExternalUpdateManager(...) !== null`.
    fn externally_managed(
        &mut self,
        bin_path: Option<&str>,
        env: Option<&BTreeMap<String, String>>,
    ) -> bool;
    /// `detectSupportedTarget(platform, arch)`.
    fn detect_target(&mut self, platform: &str, arch: &str) -> Option<String>;
    /// `findLatestRelease` for the configured ring.
    fn find_latest_release(&mut self, target: &str, channel: &str)
        -> Result<UpdateRelease, String>;
    /// `transport.sendMessage(String(chatId), message)`.
    fn send_telegram(&mut self, token: &str, chat_id: &str, message: &str) -> Result<(), String>;
}

/// Heartbeat-time update check. Idempotent: a release already notified about
/// is a no-op, even across restarts (the dedup file is on disk). New releases
/// are held for 72 hours before the automatic Telegram heads-up; manual
/// `phantombot update` and `/update` stay immediate.
///
/// Failure modes are logged and returned as a status; like TypeScript this
/// does not throw, because a transient network blip must not take the
/// heartbeat down.
pub fn check_and_notify_once(
    input: &CheckAndNotifyOnceInput<'_>,
    deps: &mut dyn HeartbeatNotifyDeps,
) -> CheckAndNotifyOnceResult {
    let Some(account) = parse_telegram_account(input.config.channels.get("telegram")) else {
        return CheckAndNotifyOnceResult::status(CheckStatus::NoTelegram);
    };

    // A package manager owns updates here: pointing the user at `/update`
    // would only earn a refusal. Skip the GitHub call entirely.
    if deps.externally_managed(input.bin_path, input.env) {
        return CheckAndNotifyOnceResult::status(CheckStatus::ExternallyManaged);
    }

    let platform = input
        .proc_platform
        .map(str::to_string)
        .unwrap_or_else(default_proc_platform);
    let arch = input
        .proc_arch
        .map(str::to_string)
        .unwrap_or_else(default_proc_arch);
    let Some(target) = deps.detect_target(&platform, &arch) else {
        return CheckAndNotifyOnceResult::status(CheckStatus::NoTarget);
    };

    let channel = input
        .config
        .update_channel
        .clone()
        .unwrap_or_else(|| DEFAULT_UPDATE_CHANNEL.to_string());
    let release = match deps.find_latest_release(&target, &channel) {
        Ok(release) => release,
        Err(error) => {
            crate::log::warn(
                "updateNotify: heartbeat release-check failed",
                &[("error", Value::String(error.clone()))],
            );
            return CheckAndNotifyOnceResult {
                status: CheckStatus::ReleaseCheckFailed,
                latest_version: None,
                notified_recipients: None,
                error: Some(error),
            };
        }
    };
    let now = input.now_ms.unwrap_or_else(crate::js::now_ms);

    if release.version == input.current_version {
        return CheckAndNotifyOnceResult::with_latest(
            CheckStatus::AlreadyCurrent,
            &release.version,
        );
    }

    let last_path = input
        .last_notified_path
        .map(Path::to_path_buf)
        .unwrap_or_else(last_notified_path);
    let state = read_last_notified_state(&last_path);
    if let Some(state) = &state {
        if state.version == release.version && state.notified_at.is_some() {
            return CheckAndNotifyOnceResult::with_latest(
                CheckStatus::AlreadyNotified,
                &release.version,
            );
        }
    }

    let first_seen_at = state
        .as_ref()
        .filter(|s| s.version == release.version)
        .map(|s| s.first_seen_at.clone())
        .or_else(|| release.published_at.clone())
        .unwrap_or_else(|| crate::js::iso(now));
    let release_age_ms = crate::js::parse_iso(&first_seen_at).map(|t| now - t);
    let ready = matches!(release_age_ms, Some(age) if age.is_finite() && age >= AUTO_UPDATE_NOTIFY_DELAY_MS as f64);
    if !ready {
        if let Err(error) = write_last_notified_state(
            &LastNotifiedState {
                version: release.version.clone(),
                first_seen_at,
                notified_at: None,
            },
            &last_path,
        ) {
            crate::log::warn(
                "updateNotify: failed to write last-notified",
                &[("error", Value::String(error.to_string()))],
            );
        }
        return CheckAndNotifyOnceResult::with_latest(CheckStatus::WaitingDelay, &release.version);
    }

    if account.allowed_user_ids.is_empty() {
        crate::log::warn(
            "updateNotify: telegram has no allowed_user_ids; refusing to broadcast",
            &[],
        );
        return CheckAndNotifyOnceResult::with_latest(
            CheckStatus::NoAllowedUsers,
            &release.version,
        );
    }

    let message = format!(
        "📦 phantombot {} is available (you're on {}).\n\nSend /update to install it.",
        release.tag, input.current_version
    );

    let mut sent: u32 = 0;
    for chat_id in &account.allowed_user_ids {
        // The channel-neutral string id at the transport boundary; these
        // recipients come from the numeric config allowlist.
        let id = crate::js::to_string(Some(chat_id));
        match deps.send_telegram(&account.token, &id, &message) {
            Ok(()) => sent += 1,
            Err(error) => {
                crate::log::warn(
                    "updateNotify: heartbeat notify send failed",
                    &[("chatId", chat_id.clone()), ("error", Value::String(error))],
                );
            }
        }
    }

    // Write the dedup marker even if some sends failed — otherwise a partial
    // broadcast gets re-notified forever. Better one missed user than one
    // re-pinged user.
    if let Err(error) = write_last_notified_state(
        &LastNotifiedState {
            version: release.version.clone(),
            first_seen_at,
            notified_at: Some(crate::js::iso(now)),
        },
        &last_path,
    ) {
        crate::log::warn(
            "updateNotify: failed to write last-notified",
            &[("error", Value::String(error.to_string()))],
        );
    }

    crate::log::info(
        "updateNotify: heartbeat notified update available",
        &[
            ("latestVersion", Value::String(release.version.clone())),
            ("recipients", Value::from(sent)),
        ],
    );

    CheckAndNotifyOnceResult {
        status: CheckStatus::Notified,
        latest_version: Some(release.version),
        notified_recipients: Some(sent),
        error: None,
    }
}

/* -------------------------------------------------------------------------- *
 * Compose: post-restart confirmation on startup (Telegram origin)
 * -------------------------------------------------------------------------- */

pub struct NotifyPostRestartInput<'a> {
    pub config: &'a Config,
    pub current_version: &'a str,
    pub pending_path: Option<&'a Path>,
    /// Account to use when there is no default `[channels.telegram]` block
    /// (personas-only setup): the admin listener's account.
    pub admin_account: Option<&'a Value>,
}

/// `notifyPostRestartIfPending`'s only reach-out: the Telegram send.
pub trait PostRestartTelegramDeps {
    fn send_telegram(&mut self, token: &str, chat_id: &str, message: &str) -> Result<(), String>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostRestartStatus {
    NoMarker,
    SuccessNotified,
    FailureNotified,
    NoTelegram,
    /// The marker was raised by a non-Telegram channel (e.g. PhantomChat):
    /// the marker is left UNTOUCHED for that channel's own post-restart
    /// notify, instead of broadcasting to Telegram.
    DeferredOtherChannel,
}

impl PostRestartStatus {
    /// The TS status string.
    pub fn as_str(self) -> &'static str {
        match self {
            PostRestartStatus::NoMarker => "no_marker",
            PostRestartStatus::SuccessNotified => "success_notified",
            PostRestartStatus::FailureNotified => "failure_notified",
            PostRestartStatus::NoTelegram => "no_telegram",
            PostRestartStatus::DeferredOtherChannel => "deferred_other_channel",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PostRestartResult {
    pub status: PostRestartStatus,
    pub marker: Option<PendingUpdate>,
}

/// Read the pending-update marker (if any), notify Telegram with the
/// appropriate success/failure message, and delete the marker.
///
/// Recipient: `marker.chat_id` when it is a number, otherwise broadcasts to
/// the account's `allowedUserIds` (same fan-out as `phantombot notify`).
pub fn notify_post_restart_if_pending(
    input: &NotifyPostRestartInput<'_>,
    deps: &mut dyn PostRestartTelegramDeps,
) -> PostRestartResult {
    let pending_path = input
        .pending_path
        .map(Path::to_path_buf)
        .unwrap_or_else(pending_update_path);
    let Some(marker) = read_pending_update(&pending_path) else {
        return PostRestartResult {
            status: PostRestartStatus::NoMarker,
            marker: None,
        };
    };

    // Non-Telegram origin: leave the marker in place so the owning channel's
    // post-restart notify routes the confirmation back to the conversation
    // that asked. Do NOT clear and do NOT broadcast to Telegram.
    if pending_update_channel(marker.conversation.as_deref()) == "phantomchat" {
        return PostRestartResult {
            status: PostRestartStatus::DeferredOtherChannel,
            marker: Some(marker),
        };
    }

    // New markers name the persona that handled `/update`, so hybrid
    // default+persona configs reply through that same bot. Older markers
    // have no persona and fall back to the admin/default account.
    let account = marker
        .persona
        .as_deref()
        .and_then(|persona| {
            parse_telegram_account(
                input
                    .config
                    .channels
                    .get("telegramPersonas")
                    .and_then(|personas| personas.get(persona)),
            )
        })
        .or_else(|| parse_telegram_account(input.admin_account))
        .or_else(|| parse_telegram_account(input.config.channels.get("telegram")));
    let Some(account) = account else {
        // Marker exists but Telegram is not configured — just clear it. No
        // way to notify; the user will see the version change on their next
        // CLI call.
        crate::log::info(
            "updateNotify: pending-update marker present but telegram not configured; clearing without notify",
            &[("targetTag", Value::String(marker.target_tag.clone()))],
        );
        clear_pending_update(&pending_path);
        return PostRestartResult {
            status: PostRestartStatus::NoTelegram,
            marker: Some(marker),
        };
    };

    let (success, message) = render_post_restart_message(&marker, input.current_version);

    // Recipient rule: an explicit numeric chatId from the marker wins; fall
    // back to broadcasting to allowed_user_ids when the marker came from a
    // non-chat path (e.g. heartbeat-triggered, future feature).
    let recipients: Vec<Value> = match &marker.chat_id {
        Some(value @ Value::Number(_)) => vec![value.clone()],
        _ => account.allowed_user_ids.clone(),
    };

    for chat_id in &recipients {
        let id = crate::js::to_string(Some(chat_id));
        if let Err(error) = deps.send_telegram(&account.token, &id, &message) {
            crate::log::warn(
                "updateNotify: post-restart notify send failed",
                &[("chatId", chat_id.clone()), ("error", Value::String(error))],
            );
        }
    }

    clear_pending_update(&pending_path);

    PostRestartResult {
        status: if success {
            PostRestartStatus::SuccessNotified
        } else {
            PostRestartStatus::FailureNotified
        },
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
        fn send_message<'a>(
            &'a self,
            conversation_id: &'a str,
            text: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<(), String>> + 'a>> {
            if self.should_fail {
                return Box::pin(async { Err("fake send failure".into()) });
            }
            self.sent
                .borrow_mut()
                .push((conversation_id.to_string(), text.to_string()));
            Box::pin(async { Ok(()) })
        }
    }

    /// Drive one notice on a throwaway runtime: only the send is async.
    fn run<F: Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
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
        let r = run(notify_phantomchat_post_restart(
            "lena", &transport, "1.0.99", &path,
        ));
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
        let r = run(notify_phantomchat_post_restart(
            "lena", &transport, "1.0.42", &path,
        ));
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
        let r = run(notify_phantomchat_post_restart(
            "kai", &transport, "1.0.99", &path,
        ));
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
        let r = run(notify_phantomchat_post_restart(
            "lena", &transport, "1.0.99", &path,
        ));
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
        let r = run(notify_phantomchat_post_restart(
            "lena", &transport, "1.0.99", &path,
        ));
        assert_eq!(r.status, PhantomchatNotifyStatus::NotThisPersona);
        assert!(read_pending_update(&path).is_some());
    }

    #[test]
    fn phantomchat_send_failure_keeps_marker_for_retry() {
        let dir = tmpdir();
        let path = dir.path().join(".pending-update.json");
        write_pending_update(&pc_marker("lena", "1.0.99"), &path).unwrap();
        let transport = FakePhantomchatTransport::failing();
        let r = run(notify_phantomchat_post_restart(
            "lena", &transport, "1.0.99", &path,
        ));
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
        let r = run(notify_phantomchat_post_restart(
            "lena", &transport, "1.0.99", &path,
        ));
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
        let r = run(notify_phantomchat_post_restart(
            "lena", &transport, "1.0.99", &path,
        ));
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

    // ---- shared fixtures for the compose flows --------------------------

    fn base_config(channels: Value) -> Config {
        Config {
            default_persona: "miles".into(),
            autostart_personas: None,
            autostart_modes: None,
            persona_layer: None,
            harness_idle_timeout_ms: 300_000,
            harness_hard_timeout_ms: 3_600_000,
            harness_soft_timeout_ms: None,
            harness_nudge_cap: None,
            harness_tool_timeout_ms: None,
            harness_thinking_timeout_ms: None,
            harness_startup_timeout_ms: 30_000,
            personas_dir: std::path::PathBuf::from("/tmp/personas"),
            memory_db_path: std::path::PathBuf::from("/tmp/personas/memory.sqlite"),
            config_path: std::path::PathBuf::from("/tmp/config.toml"),
            harnesses: crate::config::Harnesses {
                chain: Vec::new(),
                personas: None,
                own_bins: None,
                instances: None,
                claude: crate::config::ClaudeHarness {
                    bin: "claude".into(),
                    model: "m".into(),
                    fallback_model: "fm".into(),
                },
                pi: crate::config::PiHarness::default(),
                codex: None,
            },
            channels,
            telegram_streaming: None,
            prompt_cache: None,
            tick: None,
            chattiness: None,
            update_channel: None,
            vault_agent_env: None,
            embeddings: Value::Null,
            retrieval: None,
            durable_facts: None,
            voice: Value::Null,
            jev: None,
            p2p: None,
        }
    }

    fn telegram_channels(ids: &[i64]) -> Value {
        serde_json::json!({"telegram": {"token": "tok", "allowedUserIds": ids}})
    }

    fn release(version: &str, tag: &str, published_at: Option<&str>) -> UpdateRelease {
        UpdateRelease {
            version: version.into(),
            tag: tag.into(),
            published_at: published_at.map(str::to_string),
        }
    }

    #[derive(Debug, Default, Clone, PartialEq)]
    struct RecordedUpdate {
        force: bool,
        restart: bool,
        channel: String,
        current_version: String,
        proc_platform: Option<String>,
        proc_arch: Option<String>,
    }

    struct FakeFlowDeps {
        manager_reply: Option<String>,
        target: Option<String>,
        release: Result<UpdateRelease, String>,
        update_exit: i32,
        restart_result: Result<(), String>,
        targets_asked: RefCell<Vec<String>>,
        updates: RefCell<Vec<RecordedUpdate>>,
        restart_platforms: RefCell<Vec<String>>,
    }

    impl FakeFlowDeps {
        fn new() -> Self {
            FakeFlowDeps {
                manager_reply: None,
                target: Some("linux-x64".into()),
                release: Ok(release("1.0.99", "v1.0.99", Some("2026-05-01T00:00:00Z"))),
                update_exit: 0,
                restart_result: Ok(()),
                targets_asked: RefCell::new(Vec::new()),
                updates: RefCell::new(Vec::new()),
                restart_platforms: RefCell::new(Vec::new()),
            }
        }
    }

    impl UpdateFlowDeps for FakeFlowDeps {
        fn external_manager_reply(
            &mut self,
            _bin_path: Option<&str>,
            _env: Option<&BTreeMap<String, String>>,
        ) -> Option<String> {
            self.manager_reply.clone()
        }
        fn detect_target(&mut self, platform: &str, arch: &str) -> Option<String> {
            self.targets_asked
                .borrow_mut()
                .push(format!("{platform}/{arch}"));
            self.target.clone()
        }
        fn find_latest_release(
            &mut self,
            _target: &str,
            _channel: &str,
        ) -> Result<UpdateRelease, String> {
            self.release.clone()
        }
        fn run_update(&mut self, request: &RunUpdateRequest<'_>) -> i32 {
            self.updates.borrow_mut().push(RecordedUpdate {
                force: request.force,
                restart: request.restart,
                channel: request.channel.to_string(),
                current_version: request.current_version.to_string(),
                proc_platform: request.proc_platform.map(str::to_string),
                proc_arch: request.proc_arch.map(str::to_string),
            });
            self.update_exit
        }
        fn self_restart(&mut self, platform: &str) -> Result<(), String> {
            self.restart_platforms
                .borrow_mut()
                .push(platform.to_string());
            self.restart_result.clone()
        }
    }

    fn flow_input<'a>(
        config: &'a Config,
        current: &'a str,
        pending: &'a Path,
        last: &'a Path,
    ) -> RunUpdateFlowInput<'a> {
        RunUpdateFlowInput {
            config,
            current_version: current,
            chat_id: 42.0,
            conversation: None,
            persona: None,
            pending_path: Some(pending),
            last_notified_path: Some(last),
            proc_platform: Some("linux"),
            proc_arch: Some("x64"),
            bin_path: None,
            env: None,
        }
    }

    // ---- runUpdateFlow ---------------------------------------------------

    #[test]
    fn flow_mise_managed_binary_refuses_before_marker_or_swap() {
        let dir = tmpdir();
        let pending = dir.path().join(".pending-update.json");
        let last = dir.path().join(".last-update-notified");
        let config = base_config(Value::Null);
        let mut deps = FakeFlowDeps::new();
        deps.manager_reply =
            Some("this binary is managed by mise — run `mise upgrade phantombot` instead".into());
        let input = flow_input(&config, "1.0.42", &pending, &last);
        let r = run_update_flow(&input, &mut deps).unwrap();
        assert!(r.reply.contains("mise upgrade phantombot"));
        assert!(r.restart.is_none());
        assert!(deps.updates.borrow().is_empty());
        assert!(deps.restart_platforms.borrow().is_empty());
        assert_eq!(read_pending_update(&pending), None);
    }

    #[test]
    fn flow_already_on_latest_is_a_noop() {
        let dir = tmpdir();
        let pending = dir.path().join(".pending-update.json");
        let last = dir.path().join(".last-update-notified");
        let config = base_config(Value::Null);
        let mut deps = FakeFlowDeps::new();
        let input = flow_input(&config, "1.0.99", &pending, &last);
        let r = run_update_flow(&input, &mut deps).unwrap();
        assert!(r.reply.contains("already on v1.0.99"));
        assert!(r.restart.is_none());
        assert_eq!(read_pending_update(&pending), None);
        assert!(deps.updates.borrow().is_empty());
        assert!(deps.restart_platforms.borrow().is_empty());
    }

    #[test]
    fn flow_update_available_writes_marker_swaps_and_returns_restart() {
        let dir = tmpdir();
        let pending = dir.path().join(".pending-update.json");
        let last = dir.path().join(".last-update-notified");
        let config = base_config(Value::Null);
        let mut deps = FakeFlowDeps::new();
        let input = RunUpdateFlowInput {
            conversation: Some("telegram:42"),
            ..flow_input(&config, "1.0.42", &pending, &last)
        };
        let r = run_update_flow(&input, &mut deps).unwrap();
        assert_eq!(
            r.reply,
            "installed v1.0.99 (was 1.0.42). Restarting now to load the new binary…"
        );
        let marker = read_pending_update(&pending).unwrap();
        assert_eq!(marker.target_version, "1.0.99");
        assert_eq!(marker.target_tag, "v1.0.99");
        assert_eq!(marker.chat_id, Some(Value::from(42)));
        assert_eq!(marker.conversation.as_deref(), Some("telegram:42"));
        assert_eq!(marker.previous_version, "1.0.42");
        assert_eq!(
            deps.updates.borrow().as_slice(),
            &[RecordedUpdate {
                force: true,
                restart: false,
                channel: "stable".into(),
                current_version: "1.0.42".into(),
                proc_platform: Some("linux".into()),
                proc_arch: Some("x64".into()),
            }]
        );
        assert_eq!(read_last_notified(&last).as_deref(), Some("1.0.99"));
        // The restart callback is the caller's to invoke after sending reply.
        assert!(deps.restart_platforms.borrow().is_empty());
        invoke_restart(r.restart.unwrap(), &mut deps);
        assert_eq!(deps.restart_platforms.borrow().as_slice(), &["linux"]);
    }

    #[test]
    fn flow_failed_restart_keeps_the_marker() {
        let dir = tmpdir();
        let pending = dir.path().join(".pending-update.json");
        let last = dir.path().join(".last-update-notified");
        let config = base_config(Value::Null);
        let mut deps = FakeFlowDeps::new();
        deps.restart_result = Err("systemctl failed".into());
        let input = flow_input(&config, "1.0.42", &pending, &last);
        let r = run_update_flow(&input, &mut deps).unwrap();
        invoke_restart(r.restart.unwrap(), &mut deps);
        assert_eq!(deps.restart_platforms.borrow().as_slice(), &["linux"]);
        // Marker stays so a manual restart still surfaces the result.
        assert!(read_pending_update(&pending).is_some());
    }

    #[test]
    fn flow_failed_swap_clears_the_marker_and_reports_exit_code() {
        let dir = tmpdir();
        let pending = dir.path().join(".pending-update.json");
        let last = dir.path().join(".last-update-notified");
        let config = base_config(Value::Null);
        let mut deps = FakeFlowDeps::new();
        deps.update_exit = 3;
        let input = flow_input(&config, "1.0.42", &pending, &last);
        let r = run_update_flow(&input, &mut deps).unwrap();
        assert_eq!(
            r.reply,
            "update to v1.0.99 failed during download/install (exit 3). Check phantombot logs."
        );
        assert!(r.restart.is_none());
        assert_eq!(read_pending_update(&pending), None);
        assert_eq!(read_last_notified(&last), None);
    }

    #[test]
    fn flow_release_check_failure_reports_error_and_writes_nothing() {
        let dir = tmpdir();
        let pending = dir.path().join(".pending-update.json");
        let last = dir.path().join(".last-update-notified");
        let config = base_config(Value::Null);
        let mut deps = FakeFlowDeps::new();
        deps.release = Err("github API HTTP 503".into());
        let input = flow_input(&config, "1.0.42", &pending, &last);
        let r = run_update_flow(&input, &mut deps).unwrap();
        assert_eq!(r.reply, "couldn't check for updates: github API HTTP 503");
        assert!(r.restart.is_none());
        assert_eq!(read_pending_update(&pending), None);
        assert!(deps.updates.borrow().is_empty());
    }

    #[test]
    fn flow_unsupported_platform_refuses_with_platform_and_arch() {
        let dir = tmpdir();
        let pending = dir.path().join(".pending-update.json");
        let last = dir.path().join(".last-update-notified");
        let config = base_config(Value::Null);
        let mut deps = FakeFlowDeps::new();
        deps.target = None;
        let input = RunUpdateFlowInput {
            proc_platform: Some("plan9"),
            proc_arch: Some("mips"),
            ..flow_input(&config, "1.0.42", &pending, &last)
        };
        let r = run_update_flow(&input, &mut deps).unwrap();
        assert_eq!(
            r.reply,
            "can't self-update on this host: phantombot only ships binaries for linux-x64, linux-arm64, darwin-x64, darwin-arm64, windows-x64, and windows-arm64 (this machine reports platform=plan9 arch=mips)"
        );
        assert!(r.restart.is_none());
        assert_eq!(read_pending_update(&pending), None);
    }

    #[test]
    fn flow_persists_the_conversation_key_and_nan_chat_id_as_null() {
        let dir = tmpdir();
        let pending = dir.path().join(".pending-update.json");
        let last = dir.path().join(".last-update-notified");
        let config = base_config(Value::Null);
        let mut deps = FakeFlowDeps::new();
        let conversation = format!("phantomchat:{}", "ab".repeat(32));
        let input = RunUpdateFlowInput {
            chat_id: f64::NAN,
            conversation: Some(&conversation),
            persona: Some("lena"),
            ..flow_input(&config, "1.0.42", &pending, &last)
        };
        let _ = run_update_flow(&input, &mut deps).unwrap();
        let marker = read_pending_update(&pending).unwrap();
        assert_eq!(marker.conversation.as_deref(), Some(conversation.as_str()));
        assert_eq!(marker.persona.as_deref(), Some("lena"));
        assert_eq!(marker.chat_id, Some(Value::Null));
    }

    #[test]
    fn flow_passes_the_configured_channel_to_the_swap() {
        let dir = tmpdir();
        let pending = dir.path().join(".pending-update.json");
        let last = dir.path().join(".last-update-notified");
        let mut config = base_config(Value::Null);
        config.update_channel = Some("preview".into());
        let mut deps = FakeFlowDeps::new();
        let input = flow_input(&config, "1.0.42", &pending, &last);
        let _ = run_update_flow(&input, &mut deps).unwrap();
        assert_eq!(deps.updates.borrow()[0].channel, "preview");
    }

    #[test]
    fn flow_win32_is_supported() {
        let dir = tmpdir();
        let pending = dir.path().join(".pending-update.json");
        let last = dir.path().join(".last-update-notified");
        let config = base_config(Value::Null);
        let mut deps = FakeFlowDeps::new();
        deps.target = Some("windows-x64".into());
        let input = RunUpdateFlowInput {
            proc_platform: Some("win32"),
            ..flow_input(&config, "1.0.42", &pending, &last)
        };
        let r = run_update_flow(&input, &mut deps).unwrap();
        assert!(r.restart.is_some());
        assert_eq!(deps.targets_asked.borrow().as_slice(), &["win32/x64"]);
    }

    // ---- checkAndNotifyOnce ---------------------------------------------

    struct FakeHeartbeat {
        managed: bool,
        target: Option<String>,
        release: Result<UpdateRelease, String>,
        sent: RefCell<Vec<(String, String, String)>>,
        fail_chat: Option<String>,
        release_checks: RefCell<u32>,
    }

    impl FakeHeartbeat {
        fn new() -> Self {
            FakeHeartbeat {
                managed: false,
                target: Some("linux-x64".into()),
                release: Ok(release("1.0.99", "v1.0.99", Some("2026-05-01T00:00:00Z"))),
                sent: RefCell::new(Vec::new()),
                fail_chat: None,
                release_checks: RefCell::new(0),
            }
        }
    }

    impl HeartbeatNotifyDeps for FakeHeartbeat {
        fn externally_managed(
            &mut self,
            _bin_path: Option<&str>,
            _env: Option<&BTreeMap<String, String>>,
        ) -> bool {
            self.managed
        }
        fn detect_target(&mut self, _platform: &str, _arch: &str) -> Option<String> {
            self.target.clone()
        }
        fn find_latest_release(
            &mut self,
            _target: &str,
            _channel: &str,
        ) -> Result<UpdateRelease, String> {
            *self.release_checks.borrow_mut() += 1;
            self.release.clone()
        }
        fn send_telegram(
            &mut self,
            token: &str,
            chat_id: &str,
            message: &str,
        ) -> Result<(), String> {
            if self.fail_chat.as_deref() == Some(chat_id) {
                return Err("network error".into());
            }
            self.sent.borrow_mut().push((
                token.to_string(),
                chat_id.to_string(),
                message.to_string(),
            ));
            Ok(())
        }
    }

    fn heartbeat_input<'a>(
        config: &'a Config,
        current: &'a str,
        now_ms: f64,
        last: &'a Path,
    ) -> CheckAndNotifyOnceInput<'a> {
        CheckAndNotifyOnceInput {
            config,
            current_version: current,
            now_ms: Some(now_ms),
            last_notified_path: Some(last),
            proc_platform: Some("linux"),
            proc_arch: Some("x64"),
            bin_path: None,
            env: None,
        }
    }

    const MAY_05: f64 = 1_777_939_200_000.0; // 2026-05-05T00:00:00Z
    const MAY_02: f64 = 1_777_680_000_000.0; // 2026-05-02T00:00:00Z

    #[test]
    fn heartbeat_no_telegram_is_a_noop() {
        let dir = tmpdir();
        let last = dir.path().join(".last-update-notified");
        let config = base_config(Value::Null);
        let mut deps = FakeHeartbeat::new();
        let r = check_and_notify_once(
            &heartbeat_input(&config, "1.0.42", MAY_05, &last),
            &mut deps,
        );
        assert_eq!(r.status, CheckStatus::NoTelegram);
        assert_eq!(*deps.release_checks.borrow(), 0);
        assert!(deps.sent.borrow().is_empty());
    }

    #[test]
    fn heartbeat_mise_managed_binary_skips_the_release_check() {
        let dir = tmpdir();
        let last = dir.path().join(".last-update-notified");
        let config = base_config(telegram_channels(&[111, 222]));
        let mut deps = FakeHeartbeat::new();
        deps.managed = true;
        let r = check_and_notify_once(
            &heartbeat_input(&config, "1.0.42", MAY_05, &last),
            &mut deps,
        );
        assert_eq!(r.status, CheckStatus::ExternallyManaged);
        assert_eq!(*deps.release_checks.borrow(), 0);
        assert!(deps.sent.borrow().is_empty());
    }

    #[test]
    fn heartbeat_unsupported_platform_is_no_target() {
        let dir = tmpdir();
        let last = dir.path().join(".last-update-notified");
        let config = base_config(telegram_channels(&[111]));
        let mut deps = FakeHeartbeat::new();
        deps.target = None;
        let r = check_and_notify_once(
            &heartbeat_input(&config, "1.0.42", MAY_05, &last),
            &mut deps,
        );
        assert_eq!(r.status, CheckStatus::NoTarget);
        assert_eq!(*deps.release_checks.borrow(), 0);
        assert!(deps.sent.borrow().is_empty());
    }

    #[test]
    fn heartbeat_release_check_failure_reports_the_error() {
        let dir = tmpdir();
        let last = dir.path().join(".last-update-notified");
        let config = base_config(telegram_channels(&[111]));
        let mut deps = FakeHeartbeat::new();
        deps.release = Err("github API HTTP 503".into());
        let r = check_and_notify_once(
            &heartbeat_input(&config, "1.0.42", MAY_05, &last),
            &mut deps,
        );
        assert_eq!(r.status, CheckStatus::ReleaseCheckFailed);
        assert_eq!(r.error.as_deref(), Some("github API HTTP 503"));
        assert!(deps.sent.borrow().is_empty());
        assert_eq!(read_last_notified(&last), None);
    }

    #[test]
    fn heartbeat_update_available_sends_one_message_per_recipient_and_writes_dedup() {
        let dir = tmpdir();
        let last = dir.path().join(".last-update-notified");
        let config = base_config(telegram_channels(&[111, 222]));
        let mut deps = FakeHeartbeat::new();
        let r = check_and_notify_once(
            &heartbeat_input(&config, "1.0.42", MAY_05, &last),
            &mut deps,
        );
        assert_eq!(r.status, CheckStatus::Notified);
        assert_eq!(r.latest_version.as_deref(), Some("1.0.99"));
        assert_eq!(r.notified_recipients, Some(2));
        let sent = deps.sent.borrow();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].0, "tok");
        assert_eq!(sent[0].1, "111");
        assert_eq!(sent[1].1, "222");
        assert_eq!(
            sent[0].2,
            "📦 phantombot v1.0.99 is available (you're on 1.0.42).\n\nSend /update to install it."
        );
        assert_eq!(read_last_notified(&last).as_deref(), Some("1.0.99"));
    }

    #[test]
    fn heartbeat_release_younger_than_72h_records_first_seen_without_notifying() {
        let dir = tmpdir();
        let last = dir.path().join(".last-update-notified");
        let config = base_config(telegram_channels(&[111, 222]));
        let mut deps = FakeHeartbeat::new();
        let r = check_and_notify_once(
            &heartbeat_input(&config, "1.0.42", MAY_02, &last),
            &mut deps,
        );
        assert_eq!(r.status, CheckStatus::WaitingDelay);
        assert_eq!(r.latest_version.as_deref(), Some("1.0.99"));
        assert!(deps.sent.borrow().is_empty());
        // Not notified: read_last_notified stays None, the state records firstSeenAt.
        assert_eq!(read_last_notified(&last), None);
        let state = read_last_notified_state(&last).unwrap();
        assert_eq!(state.version, "1.0.99");
        assert_eq!(state.first_seen_at, "2026-05-01T00:00:00Z");
        assert_eq!(state.notified_at, None);
    }

    #[test]
    fn heartbeat_same_pending_release_notifies_after_the_72h_delay() {
        let dir = tmpdir();
        let last = dir.path().join(".last-update-notified");
        let config = base_config(telegram_channels(&[111, 222]));
        let mut deps = FakeHeartbeat::new();
        let first = check_and_notify_once(
            &heartbeat_input(&config, "1.0.42", MAY_02, &last),
            &mut deps,
        );
        assert_eq!(first.status, CheckStatus::WaitingDelay);
        // Release with no published_at: the recorded firstSeenAt is what ages.
        deps.release = Ok(release("1.0.99", "v1.0.99", None));
        let second = check_and_notify_once(
            &heartbeat_input(&config, "1.0.42", MAY_05 + 1000.0, &last),
            &mut deps,
        );
        assert_eq!(second.status, CheckStatus::Notified);
        assert_eq!(deps.sent.borrow().len(), 2);
        assert_eq!(read_last_notified(&last).as_deref(), Some("1.0.99"));
    }

    #[test]
    fn heartbeat_already_current_sends_nothing_and_writes_no_dedup() {
        let dir = tmpdir();
        let last = dir.path().join(".last-update-notified");
        let config = base_config(telegram_channels(&[111, 222]));
        let mut deps = FakeHeartbeat::new();
        let r = check_and_notify_once(
            &heartbeat_input(&config, "1.0.99", MAY_05, &last),
            &mut deps,
        );
        assert_eq!(r.status, CheckStatus::AlreadyCurrent);
        assert_eq!(r.latest_version.as_deref(), Some("1.0.99"));
        assert!(deps.sent.borrow().is_empty());
        assert_eq!(read_last_notified(&last), None);
    }

    #[test]
    fn heartbeat_already_notified_dedup_wins_and_is_idempotent() {
        let dir = tmpdir();
        let last = dir.path().join(".last-update-notified");
        let config = base_config(telegram_channels(&[111, 222]));
        let mut deps = FakeHeartbeat::new();
        write_last_notified("1.0.99", &last).unwrap();
        let r = check_and_notify_once(
            &heartbeat_input(&config, "1.0.42", MAY_05, &last),
            &mut deps,
        );
        assert_eq!(r.status, CheckStatus::AlreadyNotified);
        assert!(deps.sent.borrow().is_empty());

        // Two consecutive heartbeats after a fresh notify: only the first sends.
        let last2 = dir.path().join(".last-update-notified.2");
        let first = check_and_notify_once(
            &heartbeat_input(&config, "1.0.42", MAY_05, &last2),
            &mut deps,
        );
        assert_eq!(first.status, CheckStatus::Notified);
        let second = check_and_notify_once(
            &heartbeat_input(&config, "1.0.42", MAY_05, &last2),
            &mut deps,
        );
        assert_eq!(second.status, CheckStatus::AlreadyNotified);
        assert_eq!(deps.sent.borrow().len(), 2);
    }

    #[test]
    fn heartbeat_empty_allowlist_refuses_to_broadcast() {
        let dir = tmpdir();
        let last = dir.path().join(".last-update-notified");
        let config = base_config(telegram_channels(&[]));
        let mut deps = FakeHeartbeat::new();
        let r = check_and_notify_once(
            &heartbeat_input(&config, "1.0.42", MAY_05, &last),
            &mut deps,
        );
        assert_eq!(r.status, CheckStatus::NoAllowedUsers);
        assert_eq!(r.latest_version.as_deref(), Some("1.0.99"));
        assert!(deps.sent.borrow().is_empty());
        assert_eq!(read_last_notified(&last), None);
    }

    #[test]
    fn heartbeat_writes_dedup_even_on_partial_send_failure() {
        let dir = tmpdir();
        let last = dir.path().join(".last-update-notified");
        let config = base_config(telegram_channels(&[111, 222]));
        let mut deps = FakeHeartbeat::new();
        deps.fail_chat = Some("222".into());
        let r = check_and_notify_once(
            &heartbeat_input(&config, "1.0.42", MAY_05, &last),
            &mut deps,
        );
        assert_eq!(r.status, CheckStatus::Notified);
        assert_eq!(r.notified_recipients, Some(1));
        assert_eq!(deps.sent.borrow().len(), 1);
        assert_eq!(read_last_notified(&last).as_deref(), Some("1.0.99"));
    }

    // ---- notifyPostRestartIfPending -------------------------------------

    struct FakeTelegram {
        sent: RefCell<Vec<(String, String, String)>>,
        fail: bool,
    }

    impl FakeTelegram {
        fn new() -> Self {
            FakeTelegram {
                sent: RefCell::new(Vec::new()),
                fail: false,
            }
        }
    }

    impl PostRestartTelegramDeps for FakeTelegram {
        fn send_telegram(
            &mut self,
            token: &str,
            chat_id: &str,
            message: &str,
        ) -> Result<(), String> {
            if self.fail {
                return Err("blocked by test".into());
            }
            self.sent.borrow_mut().push((
                token.to_string(),
                chat_id.to_string(),
                message.to_string(),
            ));
            Ok(())
        }
    }

    fn post_restart_input<'a>(
        config: &'a Config,
        current: &'a str,
        pending: &'a Path,
    ) -> NotifyPostRestartInput<'a> {
        NotifyPostRestartInput {
            config,
            current_version: current,
            pending_path: Some(pending),
            admin_account: None,
        }
    }

    #[test]
    fn post_restart_no_marker_is_a_noop() {
        let dir = tmpdir();
        let pending = dir.path().join(".pending-update.json");
        let config = base_config(telegram_channels(&[111, 222]));
        let deps = FakeTelegram::new();
        let mut deps = deps;
        let r = notify_post_restart_if_pending(
            &post_restart_input(&config, "1.0.99", &pending),
            &mut deps,
        );
        assert_eq!(r.status, PostRestartStatus::NoMarker);
        assert!(deps.sent.borrow().is_empty());
    }

    #[test]
    fn post_restart_matching_version_notifies_marker_chat_only_and_clears() {
        let dir = tmpdir();
        let pending = dir.path().join(".pending-update.json");
        write_pending_update(&marker(), &pending).unwrap();
        let config = base_config(telegram_channels(&[111, 222]));
        let mut deps = FakeTelegram::new();
        let r = notify_post_restart_if_pending(
            &post_restart_input(&config, "1.0.99", &pending),
            &mut deps,
        );
        assert_eq!(r.status, PostRestartStatus::SuccessNotified);
        assert_eq!(
            deps.sent.borrow().as_slice(),
            &[(
                "tok".into(),
                "42".into(),
                "✅ Updated to v1.0.99 (was v1.0.42). Back online.".into()
            )]
        );
        assert_eq!(read_pending_update(&pending), None);
    }

    #[test]
    fn post_restart_mismatch_notifies_failure_and_clears() {
        let dir = tmpdir();
        let pending = dir.path().join(".pending-update.json");
        write_pending_update(&marker(), &pending).unwrap();
        let config = base_config(telegram_channels(&[111]));
        let mut deps = FakeTelegram::new();
        let r = notify_post_restart_if_pending(
            &post_restart_input(&config, "1.0.42", &pending),
            &mut deps,
        );
        assert_eq!(r.status, PostRestartStatus::FailureNotified);
        assert_eq!(deps.sent.borrow()[0].2, "⚠️ Update to v1.0.99 didn't take — still on v1.0.42. Check phantombot logs and try /update again.");
        assert_eq!(read_pending_update(&pending), None);
    }

    #[test]
    fn post_restart_without_chat_id_broadcasts_to_allowlist() {
        let dir = tmpdir();
        let pending = dir.path().join(".pending-update.json");
        let m = PendingUpdate {
            chat_id: None,
            ..marker()
        };
        write_pending_update(&m, &pending).unwrap();
        let config = base_config(telegram_channels(&[111, 222]));
        let mut deps = FakeTelegram::new();
        let r = notify_post_restart_if_pending(
            &post_restart_input(&config, "1.0.99", &pending),
            &mut deps,
        );
        assert_eq!(r.status, PostRestartStatus::SuccessNotified);
        let sent = deps.sent.borrow();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].1, "111");
        assert_eq!(sent[1].1, "222");
    }

    #[test]
    fn post_restart_no_telegram_clears_without_notify() {
        let dir = tmpdir();
        let pending = dir.path().join(".pending-update.json");
        write_pending_update(&marker(), &pending).unwrap();
        let config = base_config(Value::Null);
        let mut deps = FakeTelegram::new();
        let r = notify_post_restart_if_pending(
            &post_restart_input(&config, "1.0.99", &pending),
            &mut deps,
        );
        assert_eq!(r.status, PostRestartStatus::NoTelegram);
        assert!(deps.sent.borrow().is_empty());
        assert_eq!(read_pending_update(&pending), None);
    }

    #[test]
    fn post_restart_malformed_marker_reads_as_no_marker() {
        let dir = tmpdir();
        let pending = dir.path().join(".pending-update.json");
        fs::write(&pending, "{not json").unwrap();
        let config = base_config(telegram_channels(&[111]));
        let mut deps = FakeTelegram::new();
        let r = notify_post_restart_if_pending(
            &post_restart_input(&config, "1.0.99", &pending),
            &mut deps,
        );
        assert_eq!(r.status, PostRestartStatus::NoMarker);
        assert_eq!(fs::read_to_string(&pending).unwrap(), "{not json");
    }

    #[test]
    fn post_restart_personas_only_setup_uses_the_admin_account() {
        let dir = tmpdir();
        let pending = dir.path().join(".pending-update.json");
        let m = PendingUpdate {
            chat_id: None,
            persona: None,
            ..marker()
        };
        write_pending_update(&m, &pending).unwrap();
        let config = base_config(Value::Null);
        let admin = serde_json::json!({"token": "admintok", "allowedUserIds": [777]});
        let mut deps = FakeTelegram::new();
        let input = NotifyPostRestartInput {
            admin_account: Some(&admin),
            ..post_restart_input(&config, "1.0.99", &pending)
        };
        let r = notify_post_restart_if_pending(&input, &mut deps);
        assert_eq!(r.status, PostRestartStatus::SuccessNotified);
        assert_eq!(deps.sent.borrow().as_slice()[0].0, "admintok");
        assert_eq!(deps.sent.borrow()[0].1, "777");
    }

    #[test]
    fn post_restart_hybrid_marker_with_persona_uses_the_persona_account() {
        let dir = tmpdir();
        let pending = dir.path().join(".pending-update.json");
        write_pending_update(&marker(), &pending).unwrap(); // persona: miles, chatId 42
        let config = base_config(serde_json::json!({
            "telegram": {"token": "defaulttok", "allowedUserIds": [111]},
            "telegramPersonas": {"miles": {"token": "milestok", "allowedUserIds": [999]}}
        }));
        let mut deps = FakeTelegram::new();
        let r = notify_post_restart_if_pending(
            &post_restart_input(&config, "1.0.99", &pending),
            &mut deps,
        );
        assert_eq!(r.status, PostRestartStatus::SuccessNotified);
        assert_eq!(
            deps.sent.borrow().as_slice(),
            &[(
                "milestok".into(),
                "42".into(),
                "✅ Updated to v1.0.99 (was v1.0.42). Back online.".into()
            )]
        );
    }

    #[test]
    fn post_restart_defers_phantomchat_markers_without_sending_or_clearing() {
        let dir = tmpdir();
        let pending = dir.path().join(".pending-update.json");
        let m = pc_marker("lena", "1.0.99");
        write_pending_update(&m, &pending).unwrap();
        let config = base_config(telegram_channels(&[111]));
        let mut deps = FakeTelegram::new();
        let r = notify_post_restart_if_pending(
            &post_restart_input(&config, "1.0.99", &pending),
            &mut deps,
        );
        assert_eq!(r.status, PostRestartStatus::DeferredOtherChannel);
        assert!(deps.sent.borrow().is_empty());
        assert!(read_pending_update(&pending).is_some());
    }

    #[test]
    fn status_strings_match_typescript() {
        for (s, want) in [
            (CheckStatus::NoTelegram, "no_telegram"),
            (CheckStatus::ExternallyManaged, "externally_managed"),
            (CheckStatus::NoTarget, "no_target"),
            (CheckStatus::ReleaseCheckFailed, "release_check_failed"),
            (CheckStatus::AlreadyCurrent, "already_current"),
            (CheckStatus::WaitingDelay, "waiting_delay"),
            (CheckStatus::AlreadyNotified, "already_notified"),
            (CheckStatus::NoAllowedUsers, "no_allowed_users"),
            (CheckStatus::Notified, "notified"),
        ] {
            assert_eq!(s.as_str(), want);
        }
        for (s, want) in [
            (PostRestartStatus::NoMarker, "no_marker"),
            (PostRestartStatus::SuccessNotified, "success_notified"),
            (PostRestartStatus::FailureNotified, "failure_notified"),
            (PostRestartStatus::NoTelegram, "no_telegram"),
            (
                PostRestartStatus::DeferredOtherChannel,
                "deferred_other_channel",
            ),
        ] {
            assert_eq!(s.as_str(), want);
        }
    }
}

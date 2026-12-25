//! The settings rows' callbacks (`src/tui/App.tsx`), R8b.
//!
//! The Configure screen's rows (Autostart, Channels, Memory, Voice, Decision
//! model) plus the persona routes (import, restore, create, identity edit,
//! remove) are callbacks in `App.tsx`: each one ASKS, decides, and lands on a
//! notice. The flows that ask are their own modules (`brain_flow`,
//! `channels_flow`, `memory_flow`, `voice_flow`, `decision_model_flow`) and
//! the writes are `actions.rs`; this module is the row handler around them —
//! the picker a row opens, the gate that decides whether a flow result is a
//! save or a no-op, the confirm it asks, and the notice it leaves behind.
//!
//! Keeping these decisions here (and not inline in the render shell) means
//! every text a user reads and every branch a row takes is pinned by a test
//! without a terminal: the module returns [`ChooseRequest`] / [`AskRequest`] /
//! [`ConfirmRequest`] values and notice strings; the host does the I/O.

use std::path::Path;

use super::actions::{
    describe_persona_removal, ApplyEmbeddingResult, ApplyRemovePersonaResult, AutostartChoice,
    Consequence,
};
use super::ask::{AskDescription, AskRequest};
use super::canvas::Color;
use super::choose::{ChooseOption, ChooseRequest};
use super::confirm::{ConfirmRequest, Consequence as ScreenConsequence};
use super::decision_model_flow::{DecisionModelConfigUpdate, DecisionModelFlowResult};
use super::gate::valid_persona_name;
use super::memory_flow::{EmbeddingConfigUpdate, MemoryFlowResult};
use super::reembed::ReembedState;
use super::theme::COLOR_BAD;
use super::voice_flow::VoiceFlowResult;
use crate::voice::VoiceProvider;

// ---------------------------------------------------------------------------
// Screen consequence adapter
// ---------------------------------------------------------------------------

fn opt_string(s: &str) -> Option<String> {
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

/// The `actions.ts` consequence on the Confirm screen: an empty summary or
/// detail is absent, not an empty line.
pub fn screen_consequence(consequence: &Consequence) -> ScreenConsequence {
    ScreenConsequence {
        summary: opt_string(&consequence.summary),
        detail: opt_string(&consequence.detail),
        long_running: consequence.long_running,
        restarts: consequence.restarts,
    }
}

// ---------------------------------------------------------------------------
// Autostart row
// ---------------------------------------------------------------------------

/// One sentence explaining what the selector's two values do.
pub const AUTOSTART_DESCRIPTION: &str =
    "Login starts the daemon when you sign in. Boot starts it without a login (needs your password once).";

/// Appended when Off cannot be delivered for the default persona.
pub const AUTOSTART_OFF_UNAVAILABLE: &str = " The default persona always starts with the daemon — to stop it, make another persona Default, or stop the daemon itself.";

/// `Boot start isn't available on macOS yet` — the macOS notice.
pub const BOOT_UNAVAILABLE_MACOS: &str = "Boot start isn’t available on macOS yet (needs the LaunchDaemon installer) — choose Login for now.";

/// One persona's autostart facts the row reads (`PersonaSnapshot`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutostartRow<'a> {
    pub name: &'a str,
    pub autostart: bool,
    pub autostart_mode: Option<&'a str>,
    pub is_default: bool,
    /// The daemon serves the default unconditionally, so the list is not what
    /// is keeping it on: Off is not the default's to leave.
    pub autostart_via_default: bool,
}

impl AutostartRow<'_> {
    /// `current`: the mode when on, `"off"` when not. `None` when it is on
    /// without a recorded mode (a login-level sibling).
    pub fn current(&self) -> Option<&str> {
        if self.autostart {
            self.autostart_mode
        } else {
            Some("off")
        }
    }

    /// Off is withheld only when the default's start comes from the daemon
    /// itself, not from the list.
    pub fn off_unavailable(&self) -> bool {
        self.is_default && self.autostart_via_default
    }
}

/// The Autostart selector's question: default persona gets Off/Login/Boot
/// (Off only when it can be delivered), a sibling gets On/Off.
pub fn autostart_prompt(row: &AutostartRow) -> ChooseRequest {
    let off_unavailable = row.off_unavailable();
    let description = if off_unavailable {
        format!("{AUTOSTART_DESCRIPTION}{AUTOSTART_OFF_UNAVAILABLE}")
    } else {
        AUTOSTART_DESCRIPTION.to_string()
    };
    let options = if row.is_default {
        let mut options = Vec::new();
        if !off_unavailable {
            options.push(ChooseOption {
                value: "off".to_string(),
                label: "Off".to_string(),
                hint: Some("not started with the daemon".to_string()),
            });
        }
        options.push(ChooseOption {
            value: "login".to_string(),
            label: "Login".to_string(),
            hint: Some("starts at login — no password needed".to_string()),
        });
        options.push(ChooseOption {
            value: "boot".to_string(),
            label: "Boot".to_string(),
            hint: Some("starts at boot without a login — asks for your password once".to_string()),
        });
        options
    } else {
        vec![
            ChooseOption {
                value: "login".to_string(),
                label: "On".to_string(),
                hint: Some("starts at login with the daemon".to_string()),
            },
            ChooseOption {
                value: "off".to_string(),
                label: "Off".to_string(),
                hint: Some("not started with the daemon".to_string()),
            },
        ]
    };
    let initial = if row.is_default {
        row.current().map(str::to_string)
    } else {
        Some(if row.autostart { "login" } else { "off" }.to_string())
    };
    ChooseRequest {
        title: format!("Autostart for {}?", row.name),
        description: Some(AskDescription::Plain(description)),
        options,
        initial,
    }
}

/// The picker's answer as the selector value: `"on"` is the sibling's Login.
/// Anything else is `None`.
pub fn autostart_choice_from_pick(pick: &str) -> Option<AutostartChoice> {
    match pick {
        "on" | "login" => Some(AutostartChoice::Login),
        "off" => Some(AutostartChoice::Off),
        "boot" => Some(AutostartChoice::Boot),
        _ => None,
    }
}

/// The selector value's `current` spelling.
pub fn autostart_choice_name(choice: AutostartChoice) -> &'static str {
    match choice {
        AutostartChoice::Off => "off",
        AutostartChoice::Login => "login",
        AutostartChoice::Boot => "boot",
    }
}

/// `↵` on the current value is a no-op: nothing written, no notice.
pub fn autostart_is_noop(row: &AutostartRow, choice: AutostartChoice) -> bool {
    row.current() == Some(autostart_choice_name(choice))
}

/// The boot privilege ask: a masked password box. Linux uses it once and
/// never stores it; Windows keeps it in the phantom's vault for task
/// re-registration.
pub fn boot_password_prompt(platform: &str) -> AskRequest {
    let windows = platform == "windows";
    AskRequest {
        title: if windows {
            "Windows account password"
        } else {
            "sudo password"
        }
        .to_string(),
        description: Some(AskDescription::Plain(
            if windows {
                "Stored in this phantom’s vault (encrypted at rest) so task re-registration can reuse it."
            } else {
                "Used once to enable boot — never stored."
            }
            .to_string(),
        )),
        hint: None,
        masked: true,
        initial: None,
        allow_empty: false,
    }
}

pub const BOOT_CANCELLED: &str = "boot setup cancelled — nothing changed";

/// `boot setup failed: <error> — nothing changed`.
pub fn boot_setup_failed(error: Option<&str>) -> String {
    format!(
        "boot setup failed: {} — nothing changed",
        error.unwrap_or("cancelled")
    )
}

/// A failed boot credential check: the re-prompt line.
pub fn boot_credential_rejected(error: Option<&str>) -> String {
    format!(
        "{} — try again, or esc to cancel",
        error.unwrap_or("the password was rejected")
    )
}

/// The boot write's landing notice: the selector value was changed, or the
/// boot start was set up but the daemon update failed.
pub fn autostart_boot_notice(ok: bool, error: Option<&str>) -> String {
    if ok {
        "autostart: boot — starts without a login".to_string()
    } else {
        format!(
            "boot set up, but the daemon update failed: {}",
            error.unwrap_or("")
        )
    }
}

/// A config that cannot be read lands as `autostart failed: <error>`.
pub fn autostart_failed(message: &str) -> String {
    format!("autostart failed: {message}")
}

/// `boot teardown failed: <error> — nothing changed`.
pub fn boot_teardown_failed(error: Option<&str>) -> String {
    format!(
        "boot teardown failed: {} — nothing changed",
        error.unwrap_or("the teardown failed")
    )
}

/// The macOS teardown's sudo ask: used once, never stored.
pub fn sudo_teardown_prompt() -> AskRequest {
    AskRequest {
        title: "sudo password".to_string(),
        description: Some(AskDescription::Plain(
            "Needed once to remove the boot start — never stored.".to_string(),
        )),
        hint: None,
        masked: true,
        initial: None,
        allow_empty: false,
    }
}

/// The teardown was cancelled at its sudo ask — the boot start stays in place.
pub const BOOT_CANCELLED_TEARDOWN: &str = "autostart change cancelled — boot start stays in place";

/// Linux: the daemon unit was disabled and no login line was needed.
pub const BOOT_NOTE_START_REMOVED: &str = " — boot start removed";

/// Linux: the boot start moved to the marked ~/.profile line.
pub const BOOT_NOTE_START_MOVED_TO_LOGIN: &str =
    " — boot start moved to login (~/.profile; GUI-only sessions may not fire it)";

/// Windows: the persona's task set was deleted.
pub const BOOT_NOTE_TASKS_REMOVED: &str = " — boot tasks removed";

/// Windows: the persona's task set was downgraded to interactive.
pub const BOOT_NOTE_TASKS_TO_LOGIN: &str = " — boot tasks moved to login";

/// The Off/Login landing notice; `teardown_note` is the platform teardown's
/// suffix (empty when nothing needed tearing down).
pub fn autostart_applied_notice(
    choice: AutostartChoice,
    name: &str,
    teardown_note: &str,
    ok: bool,
    error: Option<&str>,
) -> String {
    if !ok {
        return format!("failed: {}", error.unwrap_or(""));
    }
    match choice {
        AutostartChoice::Off => {
            format!("autostart: off — {name} no longer starts with the daemon{teardown_note}")
        }
        _ => format!("autostart: login{teardown_note}"),
    }
}

// ---------------------------------------------------------------------------
// Channels row
// ---------------------------------------------------------------------------

/// The phantomchat block as the row's hint reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhantomchatChannelInfo {
    pub allowed_npubs: usize,
}

/// The telegram block as the row's hint reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TelegramChannelInfo {
    pub has_token: bool,
    pub allowed_user_ids: usize,
}

fn phantomchat_hint(info: Option<&PhantomchatChannelInfo>) -> String {
    match info {
        None => "not set up".to_string(),
        Some(info) if info.allowed_npubs > 0 => format!("{} allowed npub(s)", info.allowed_npubs),
        Some(_) => "trust-on-first-use armed".to_string(),
    }
}

fn telegram_hint(info: Option<&TelegramChannelInfo>) -> String {
    match info {
        Some(info) if info.has_token => format!("{} allowed user(s)", info.allowed_user_ids),
        _ => "not set up".to_string(),
    }
}

/// The channel picker. The current state sits in each row's hint so the pick
/// is an informed one; `esc` answers nothing and leaves channels unchanged.
pub fn channels_prompt(
    name: &str,
    phantomchat: Option<&PhantomchatChannelInfo>,
    telegram: Option<&TelegramChannelInfo>,
) -> ChooseRequest {
    ChooseRequest {
        title: format!("Chat channel for {name}"),
        description: Some(AskDescription::Plain(
            "which chat surface this phantom answers on".to_string(),
        )),
        initial: None,
        options: vec![
            ChooseOption {
                value: "phantomchat".to_string(),
                label: "PhantomChat".to_string(),
                hint: Some(phantomchat_hint(phantomchat)),
            },
            ChooseOption {
                value: "telegram".to_string(),
                label: "Telegram".to_string(),
                hint: Some(telegram_hint(telegram)),
            },
        ],
    }
}

pub const CHANNELS_UNCHANGED: &str = "channels unchanged";

/// The row's landing notice: the flow notes joined, or "channels unchanged".
pub fn channels_notice(notices: &[String]) -> String {
    if notices.is_empty() {
        CHANNELS_UNCHANGED.to_string()
    } else {
        notices.join(" · ")
    }
}

/// Only a real save earns the restart offer — a visit that wrote nothing
/// must not offer one.
pub fn channels_saved(notices: &[String]) -> bool {
    notices.iter().any(|n| n.contains("saved"))
}

pub fn channels_failed(message: &str) -> String {
    format!("channels failed: {message}")
}

// ---------------------------------------------------------------------------
// Memory row
// ---------------------------------------------------------------------------

/// What the memory flow's answer means for the row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryGate<'a> {
    /// The flow was cancelled: "memory unchanged".
    Cancelled,
    /// A live check failed and nothing was written.
    Rejected(&'a str),
    /// The update equals the current config: "already set", confirm not shown.
    AlreadySet,
    /// The confirm that guards the write.
    Proceed {
        update: &'a EmbeddingConfigUpdate,
        summary: &'a str,
    },
}

impl MemoryGate<'_> {
    /// The notice for the answers that stop here; `None` when the row proceeds
    /// to its confirm.
    pub fn notice(&self) -> Option<String> {
        match self {
            MemoryGate::Cancelled => Some("memory unchanged".to_string()),
            MemoryGate::Rejected(rejected) => {
                Some(format!("memory unchanged — rejected: {rejected}"))
            }
            MemoryGate::AlreadySet => Some("memory unchanged — already set".to_string()),
            MemoryGate::Proceed { .. } => None,
        }
    }
}

/// Classify the flow's result: `equals` is the idempotence check
/// (`embedding_update_equals`) and is only asked when there is an update.
pub fn memory_gate<'a>(
    result: Option<&'a MemoryFlowResult>,
    equals: impl FnOnce(&EmbeddingConfigUpdate) -> bool,
) -> MemoryGate<'a> {
    match result {
        None => MemoryGate::Cancelled,
        Some(MemoryFlowResult::Rejected { rejected }) => MemoryGate::Rejected(rejected.as_str()),
        Some(MemoryFlowResult::Update { update, summary }) => {
            if equals(update) {
                MemoryGate::AlreadySet
            } else {
                MemoryGate::Proceed {
                    update,
                    summary: summary.as_str(),
                }
            }
        }
    }
}

/// The confirm title guarding the embeddings write.
pub fn memory_confirm_title(persona: &str, summary: &str) -> String {
    format!("Change {persona}'s embeddings to {summary}?")
}

/// The confirm the Memory row raises, carrying `actions.rs`'s consequence.
pub fn memory_confirm(persona: &str, summary: &str, consequence: &Consequence) -> ConfirmRequest {
    ConfirmRequest {
        title: memory_confirm_title(persona, summary),
        consequence: screen_consequence(consequence),
        danger: false,
        confirm_name: None,
    }
}

/// The re-embed panel opened when the write starts: the old space's
/// fingerprint, or `"new space"` when there is none.
pub fn memory_reembed_start(
    fingerprint: Option<&str>,
    indexed_total: Option<u64>,
) -> (String, ReembedState) {
    (
        fingerprint.unwrap_or("new space").to_string(),
        ReembedState {
            done: 0,
            total: indexed_total.unwrap_or(0),
            path: String::new(),
            errors: 0,
            finished: false,
            error: None,
        },
    )
}

/// The notice after the write action ran.
pub fn memory_applied_notice(result: &ApplyEmbeddingResult) -> String {
    if result.ok {
        if result.reembedded {
            "embeddings changed and the index is back in sync".to_string()
        } else {
            "embedding settings saved; no re-embed was needed".to_string()
        }
    } else {
        format!("failed: {}", result.error.as_deref().unwrap_or(""))
    }
}

pub fn memory_failed(message: &str) -> String {
    format!("memory failed: {message}")
}

// ---------------------------------------------------------------------------
// Voice row
// ---------------------------------------------------------------------------

/// The voice provider picker: three rows, the current one said so in its
/// hint, the cursor starts on it.
pub fn voice_prompt(persona: &str, current: VoiceProvider) -> ChooseRequest {
    let hint_for = |provider, current_hint: &str, plain_hint: &str| {
        if current == provider {
            current_hint.to_string()
        } else {
            plain_hint.to_string()
        }
    };
    ChooseRequest {
        title: format!("Voice for {persona}"),
        description: Some(AskDescription::Plain(
            "how this phantom speaks and hears voice notes".to_string(),
        )),
        initial: Some(current.as_str().to_string()),
        options: vec![
            ChooseOption {
                value: "elevenlabs".to_string(),
                label: "ElevenLabs".to_string(),
                hint: Some(hint_for(
                    VoiceProvider::ElevenLabs,
                    "current · premium · paid (API key required)",
                    "premium · paid (API key required)",
                )),
            },
            ChooseOption {
                value: "openai-compatible".to_string(),
                label: "OpenAI Compatible".to_string(),
                hint: Some(hint_for(
                    VoiceProvider::OpenAiCompatible,
                    "current · paid (API key required)",
                    "paid (API key required)",
                )),
            },
            ChooseOption {
                value: "none".to_string(),
                label: "None — disable TTS/STT".to_string(),
                hint: Some(hint_for(
                    VoiceProvider::None,
                    "current · text only",
                    "text only",
                )),
            },
        ],
    }
}

/// What the voice flow's answer means for the row.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum VoiceGate<'a> {
    Cancelled,
    Rejected(&'a str),
    Proceed {
        voice: &'a crate::voice::VoiceConfig,
        api_key: Option<&'a str>,
        summary: &'a str,
    },
}

impl VoiceGate<'_> {
    pub fn notice(&self) -> Option<String> {
        match self {
            VoiceGate::Cancelled => Some("voice unchanged".to_string()),
            VoiceGate::Rejected(rejected) => Some(format!("voice unchanged — {rejected}")),
            VoiceGate::Proceed { .. } => None,
        }
    }
}

pub fn voice_gate<'a>(result: Option<&'a VoiceFlowResult>) -> VoiceGate<'a> {
    match result {
        None => VoiceGate::Cancelled,
        Some(VoiceFlowResult::Rejected { rejected }) => VoiceGate::Rejected(rejected.as_str()),
        Some(VoiceFlowResult::Configured {
            voice,
            api_key,
            summary,
        }) => VoiceGate::Proceed {
            voice,
            api_key: api_key.as_deref(),
            summary,
        },
    }
}

pub fn voice_confirm_title(persona: &str, summary: &str) -> String {
    format!("Set {persona}'s voice to {summary}?")
}

pub fn voice_confirm(persona: &str, summary: &str, consequence: &Consequence) -> ConfirmRequest {
    ConfirmRequest {
        title: voice_confirm_title(persona, summary),
        consequence: screen_consequence(consequence),
        danger: false,
        confirm_name: None,
    }
}

/// The notice after the voice write action ran.
pub fn voice_applied_notice(summary: &str, ok: bool, error: Option<&str>) -> String {
    if ok {
        format!("voice saved: {summary}")
    } else {
        format!("failed: {}", error.unwrap_or(""))
    }
}

pub fn voice_failed(message: &str) -> String {
    format!("voice failed: {message}")
}

// ---------------------------------------------------------------------------
// Decision model row
// ---------------------------------------------------------------------------

/// What the decision-model flow's answer means for the row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecisionModelGate<'a> {
    Cancelled,
    Rejected(&'a str),
    AlreadySet,
    Proceed {
        update: &'a DecisionModelConfigUpdate,
        summary: &'a str,
    },
}

impl DecisionModelGate<'_> {
    pub fn notice(&self) -> Option<String> {
        match self {
            DecisionModelGate::Cancelled => Some("decision model unchanged".to_string()),
            DecisionModelGate::Rejected(rejected) => {
                Some(format!("decision model unchanged — rejected: {rejected}"))
            }
            DecisionModelGate::AlreadySet => {
                Some("decision model unchanged — already set".to_string())
            }
            DecisionModelGate::Proceed { .. } => None,
        }
    }
}

pub fn decision_model_gate<'a>(
    result: Option<&'a DecisionModelFlowResult>,
    equals: impl FnOnce(&DecisionModelConfigUpdate) -> bool,
) -> DecisionModelGate<'a> {
    match result {
        None => DecisionModelGate::Cancelled,
        Some(DecisionModelFlowResult::Rejected(rejected)) => {
            DecisionModelGate::Rejected(rejected.as_str())
        }
        Some(DecisionModelFlowResult::Update { update, summary }) => {
            if equals(update) {
                DecisionModelGate::AlreadySet
            } else {
                DecisionModelGate::Proceed {
                    update,
                    summary: summary.as_str(),
                }
            }
        }
    }
}

pub fn decision_model_confirm_title(persona: &str, summary: &str) -> String {
    format!("Set {persona}'s decision model to {summary}?")
}

pub fn decision_model_confirm(
    persona: &str,
    summary: &str,
    consequence: &Consequence,
) -> ConfirmRequest {
    ConfirmRequest {
        title: decision_model_confirm_title(persona, summary),
        consequence: screen_consequence(consequence),
        danger: false,
        confirm_name: None,
    }
}

pub fn decision_model_applied_notice(summary: &str, ok: bool, error: Option<&str>) -> String {
    if ok {
        format!("decision model saved: {summary}")
    } else {
        format!("failed: {}", error.unwrap_or(""))
    }
}

pub fn decision_model_failed(message: &str) -> String {
    format!("decision model failed: {message}")
}

// ---------------------------------------------------------------------------
// Brain row
// ---------------------------------------------------------------------------

/// The Brain row delegates to the wizard's own brain flow, so a failed
/// setup lands back on Configure with this notice and is never masked.
pub fn brain_failed_notice(message: &str) -> String {
    format!("brain setup failed: {message}")
}

/// The reload warning: the config IS saved, and the next app start picks it
/// up regardless — a reload failure never masks the flow's own outcome.
pub const REFRESH_BRAIN_WARN: &str = "tui: could not refresh the chat harness chain";

// ---------------------------------------------------------------------------
// Import / restore / create persona
// ---------------------------------------------------------------------------

/// `Import from OpenClaw` — the source box, pre-filled with OpenClaw's
/// default workspace only when it is really there.
pub fn import_source_prompt(openclaw_default: Option<&str>) -> AskRequest {
    AskRequest {
        title: "Import from OpenClaw".to_string(),
        description: None,
        hint: Some(
            "path to the OpenClaw agent directory (the one holding SOUL.md / IDENTITY.md)"
                .to_string(),
        ),
        masked: false,
        initial: openclaw_default.map(str::to_string),
        allow_empty: false,
    }
}

pub const IMPORT_CANCELLED: &str = "import cancelled";

/// `import failed: no such directory: <source>`.
pub fn import_source_missing(source: &str) -> String {
    format!("import failed: no such directory: {source}")
}

/// The name offered for an OpenClaw import: the folder's basename only when
/// it is a valid persona name and NOT the literal `workspace` (OpenClaw's
/// default dir names the folder, not the agent).
pub fn import_suggested_name(source: &str) -> Option<String> {
    let base = Path::new(source)
        .file_name()?
        .to_string_lossy()
        .into_owned();
    if base != "workspace" && valid_persona_name(&base) {
        Some(base)
    } else {
        None
    }
}

/// The import's persona-name box: blank keeps the suggestion when there is
/// one, and the hint states which rule applies.
pub fn import_name_prompt(suggested: Option<&str>) -> AskRequest {
    AskRequest {
        title: "Persona name".to_string(),
        description: None,
        hint: Some(match suggested {
            Some(s) => format!("blank keeps '{s}'"),
            None => {
                "lowercase letters, digits, '-' or '_', starting with a letter or digit".to_string()
            }
        }),
        masked: false,
        initial: suggested.map(str::to_string),
        allow_empty: true,
    }
}

/// A blank box keeps the suggestion; with no suggestion the target is empty
/// and fails validation below.
pub fn import_target(typed: &str, suggested: Option<&str>) -> String {
    if typed.is_empty() {
        suggested.unwrap_or("").to_string()
    } else {
        typed.to_string()
    }
}

pub const IMPORT_INVALID_NAME: &str =
    "import failed: use lowercase letters, digits, '-' or '_', starting with a letter or digit";

pub const RESTORE_INVALID_NAME: &str = "restore failed: use lowercase letters, digits, '-' or '_'";

/// The overwrite confirm shared by import and restore: danger with the
/// archive consequence stated first.
pub fn overwrite_confirm(target: &str) -> ConfirmRequest {
    ConfirmRequest {
        title: format!("Persona '{target}' already exists — overwrite it?"),
        consequence: ScreenConsequence {
            summary: Some(
                "the current directory is archived to personas-archive/ first".to_string(),
            ),
            detail: None,
            long_running: false,
            restarts: false,
        },
        danger: true,
        confirm_name: None,
    }
}

/// The import's failure notice: the importer's own first output line when it
/// said something, otherwise `import of <target> failed`.
pub fn import_failure_notice(output: &str, target: &str) -> String {
    let trimmed = output.trim();
    let first = trimmed.split('\n').next().unwrap_or("");
    if first.is_empty() {
        format!("import of {target} failed")
    } else {
        first.to_string()
    }
}

pub fn import_error_notice(message: &str) -> String {
    format!("import failed: {message}")
}

pub fn import_success_notice(target: &str) -> String {
    format!("imported {target} from OpenClaw")
}

/// The Configure-door landing: the persona was imported, its settings are
/// still to do.
pub fn import_configure_notice(target: &str) -> String {
    format!("imported {target} from OpenClaw — finish its settings below")
}

pub const RESTORE_NONE: &str = "no archived personas to restore";
pub const RESTORE_CANCELLED: &str = "restore cancelled";

/// One archived persona row (`listArchives`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveRow {
    pub archive_name: String,
    pub name: String,
    pub dir: String,
}

/// The archived-persona picker: the archive name is the value, the persona
/// name the label, the directory the hint.
pub fn restore_prompt(archives: &[ArchiveRow]) -> ChooseRequest {
    ChooseRequest {
        title: "Restore an archived persona".to_string(),
        description: Some(AskDescription::Plain(
            "the archive is copied back under personas/ — nothing is removed from personas-archive/"
                .to_string(),
        )),
        initial: None,
        options: archives
            .iter()
            .map(|a| ChooseOption {
                value: a.archive_name.clone(),
                label: a.name.clone(),
                hint: Some(a.dir.clone()),
            })
            .collect(),
    }
}

/// The restore's name box, pre-filled with the archived persona's name.
pub fn restore_name_prompt(chosen_name: &str) -> AskRequest {
    AskRequest {
        title: "Persona name".to_string(),
        description: None,
        hint: Some(format!("blank keeps '{chosen_name}'")),
        masked: false,
        initial: Some(chosen_name.to_string()),
        allow_empty: true,
    }
}

/// Blank keeps the archived persona's own name.
pub fn restore_target(typed: &str, chosen_name: &str) -> String {
    if typed.is_empty() {
        chosen_name.to_string()
    } else {
        typed.to_string()
    }
}

/// The restore's landing notice; an overwrite that archived the previous
/// directory says so.
pub fn restore_success_notice(target: &str, archive_name: &str, also_archived: bool) -> String {
    if also_archived {
        format!("restored {target} from {archive_name} — previous {target} archived")
    } else {
        format!("restored {target} from {archive_name}")
    }
}

pub fn restore_error_notice(message: &str) -> String {
    format!("restore failed: {message}")
}

/// The wizard's creation line: a resumed wizard updates, a fresh one creates.
pub fn wizard_created_notice(personas_dir: &str, name: &str, created: bool) -> String {
    if created {
        format!("created {personas_dir}/{name} · identity.json · config.toml")
    } else {
        format!("updated {name} · config.toml")
    }
}

/// The Create Persona screen's landing notice.
pub fn persona_created_notice(personas_dir: &str, name: &str) -> String {
    format!("created {personas_dir}/{name} — finish setup in Configure")
}

/// `could not create <name>: <message>` — shared by the wizard and Create.
pub fn create_persona_error(name: &str, message: &str) -> String {
    format!("could not create {name}: {message}")
}

// ---------------------------------------------------------------------------
// Identity editor
// ---------------------------------------------------------------------------

/// One prompt file the identity picker offers (`PersonaSnapshot.identity`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentityFileRow {
    pub name: String,
    pub path: String,
    pub present: bool,
}

/// The identity file picker: a missing file is offered too — opening it
/// creates it, which is the point.
pub fn identity_prompt(persona: &str, files: &[IdentityFileRow]) -> ChooseRequest {
    ChooseRequest {
        title: format!("Which file for {persona}?"),
        description: None,
        initial: None,
        options: files
            .iter()
            .map(|f| ChooseOption {
                value: f.path.clone(),
                label: f.name.clone(),
                hint: if f.present {
                    None
                } else {
                    Some("does not exist yet".to_string())
                },
            })
            .collect(),
    }
}

/// The editor's `onBack` notice: the file's basename (the path's last
/// segment, as `editorPath.split("/").pop()`), and what happened to it.
pub fn editor_result_notice(path: &str, saved: bool, changed: bool, error: Option<&str>) -> String {
    let file = path.split('/').next_back().unwrap_or(path);
    if let Some(error) = error {
        format!("save failed: {error}")
    } else if saved {
        format!("{file} saved — restart to load it")
    } else if changed {
        format!("{file} discarded")
    } else {
        format!("{file} unchanged")
    }
}

// ---------------------------------------------------------------------------
// Persona removal row
// ---------------------------------------------------------------------------

/// The default persona cannot be removed out from under the host: it owns
/// `/update` and `/restart`. The guard says WHY instead of letting a generic
/// "failed" come back after the confirm.
pub fn remove_guard_notice(
    default_persona: &str,
    persona_count: usize,
    name: &str,
) -> Option<String> {
    if default_persona != name {
        return None;
    }
    Some(if persona_count > 1 {
        format!("{name} is the default — make another phantom the default before removing it")
    } else {
        format!(
            "{name} is the only phantom on this host and the default — nothing to hand the host to"
        )
    })
}

/// The removal confirm: danger, the exact name typed by hand, and
/// `actions.rs`'s removal consequence.
pub fn remove_confirm(name: &str, autostarted: bool) -> ConfirmRequest {
    ConfirmRequest {
        title: format!("Remove {name} from this host?"),
        consequence: screen_consequence(&describe_persona_removal(name, autostarted)),
        danger: true,
        confirm_name: Some(name.to_string()),
    }
}

/// The removal's landing notice.
pub fn removal_notice(name: &str, result: &ApplyRemovePersonaResult) -> String {
    if result.ok {
        format!(
            "removed {name} — archived as {}",
            result.archive.as_deref().unwrap_or("")
        )
    } else {
        format!("failed: {}", result.error.as_deref().unwrap_or(""))
    }
}

// ---------------------------------------------------------------------------
// Chat banner status
// ---------------------------------------------------------------------------

/// The chat-screen header's persona facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BannerPersona<'a> {
    pub is_default: bool,
    pub autostart: bool,
    pub autostart_mode: Option<&'a str>,
}

/// The header line: which release ring, and the autostart fact that decides
/// whether this phantom is here after a reboot. A default phantom with
/// nothing starting it is LOUD on screen ([`chat_banner_bad`]).
pub fn chat_banner_status(update_channel: &str, persona: Option<&BannerPersona>) -> String {
    let Some(persona) = persona else {
        return format!("channel: {update_channel}");
    };
    let label = if persona.is_default {
        if persona.autostart {
            persona.autostart_mode.unwrap_or("login")
        } else {
            "off"
        }
    } else if persona.autostart {
        "on"
    } else {
        "off"
    };
    format!("channel: {update_channel} · autostart: {label}")
}

/// The header turns red only for the default phantom with autostart off.
pub fn chat_banner_bad(persona: Option<&BannerPersona>) -> bool {
    match persona {
        Some(persona) if persona.is_default => !persona.autostart,
        _ => false,
    }
}

/// The chat header's status colour (`Chat.tsx` `statusColor`): red for the
/// loud state, the dim bar treatment for everything else.
pub fn chat_banner_status_color(persona: Option<&BannerPersona>) -> Option<Color> {
    chat_banner_bad(persona).then_some(COLOR_BAD)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row<'a>(name: &'a str, is_default: bool) -> AutostartRow<'a> {
        AutostartRow {
            name,
            autostart: false,
            autostart_mode: None,
            is_default,
            autostart_via_default: false,
        }
    }

    // -- autostart ----------------------------------------------------------

    #[test]
    fn autostart_default_offers_off_login_boot() {
        let r = row("phantom", true);
        let prompt = autostart_prompt(&r);
        assert_eq!(prompt.title, "Autostart for phantom?");
        let values: Vec<&str> = prompt.options.iter().map(|o| o.value.as_str()).collect();
        assert_eq!(values, ["off", "login", "boot"]);
        assert_eq!(prompt.initial.as_deref(), Some("off"));
        assert_eq!(
            prompt.description,
            Some(AskDescription::Plain(AUTOSTART_DESCRIPTION.to_string()))
        );
    }

    #[test]
    fn autostart_default_via_default_withholds_off_and_says_why() {
        let r = AutostartRow {
            autostart: true,
            autostart_via_default: true,
            ..row("phantom", true)
        };
        let prompt = autostart_prompt(&r);
        let values: Vec<&str> = prompt.options.iter().map(|o| o.value.as_str()).collect();
        assert_eq!(values, ["login", "boot"]);
        assert_eq!(
            prompt.description,
            Some(AskDescription::Plain(
                "Login starts the daemon when you sign in. Boot starts it without a login (needs \
                 your password once). The default persona always starts with the daemon — to \
                 stop it, make another persona Default, or stop the daemon itself."
                    .to_string()
            ))
        );
    }

    #[test]
    fn autostart_default_initial_follows_the_recorded_mode() {
        let r = AutostartRow {
            autostart: true,
            autostart_mode: Some("boot"),
            ..row("phantom", true)
        };
        assert_eq!(autostart_prompt(&r).initial.as_deref(), Some("boot"));
    }

    #[test]
    fn autostart_default_initial_absent_when_on_without_a_mode() {
        let r = AutostartRow {
            autostart: true,
            autostart_mode: None,
            ..row("phantom", true)
        };
        assert_eq!(autostart_prompt(&r).initial, None);
        assert!(!autostart_is_noop(&r, AutostartChoice::Login));
    }

    #[test]
    fn autostart_sibling_offers_on_off() {
        let r = AutostartRow {
            autostart: true,
            autostart_mode: Some("login"),
            ..row("bob", false)
        };
        let prompt = autostart_prompt(&r);
        let rows: Vec<(&str, &str)> = prompt
            .options
            .iter()
            .map(|o| (o.value.as_str(), o.label.as_str()))
            .collect();
        assert_eq!(rows, [("login", "On"), ("off", "Off")]);
        assert_eq!(prompt.initial.as_deref(), Some("login"));

        let off = AutostartRow {
            autostart: false,
            ..row("bob", false)
        };
        assert_eq!(autostart_prompt(&off).initial.as_deref(), Some("off"));
    }

    #[test]
    fn autostart_choice_from_pick_maps_on_to_login() {
        assert_eq!(
            autostart_choice_from_pick("on"),
            Some(AutostartChoice::Login)
        );
        assert_eq!(
            autostart_choice_from_pick("login"),
            Some(AutostartChoice::Login)
        );
        assert_eq!(
            autostart_choice_from_pick("off"),
            Some(AutostartChoice::Off)
        );
        assert_eq!(
            autostart_choice_from_pick("boot"),
            Some(AutostartChoice::Boot)
        );
        assert_eq!(autostart_choice_from_pick("later"), None);
    }

    #[test]
    fn autostart_enter_on_the_current_value_is_a_noop() {
        let off = row("phantom", true);
        assert!(autostart_is_noop(&off, AutostartChoice::Off));
        assert!(!autostart_is_noop(&off, AutostartChoice::Login));

        let boot = AutostartRow {
            autostart: true,
            autostart_mode: Some("boot"),
            ..row("phantom", true)
        };
        assert!(autostart_is_noop(&boot, AutostartChoice::Boot));
        assert!(!autostart_is_noop(&boot, AutostartChoice::Login));
    }

    #[test]
    fn boot_password_prompt_is_masked_and_platform_specific() {
        let linux = boot_password_prompt("linux");
        assert_eq!(linux.title, "sudo password");
        assert!(linux.masked);
        assert!(!linux.allow_empty);
        assert_eq!(
            linux.description,
            Some(AskDescription::Plain(
                "Used once to enable boot — never stored.".to_string()
            ))
        );

        let windows = boot_password_prompt("windows");
        assert_eq!(windows.title, "Windows account password");
        assert_eq!(
            windows.description,
            Some(AskDescription::Plain(
                "Stored in this phantom’s vault (encrypted at rest) so task re-registration can reuse it."
                    .to_string()
            ))
        );
    }

    #[test]
    fn boot_notices() {
        assert_eq!(
            autostart_boot_notice(true, None),
            "autostart: boot — starts without a login"
        );
        assert_eq!(
            autostart_boot_notice(false, Some("unit failed")),
            "boot set up, but the daemon update failed: unit failed"
        );
        assert_eq!(
            boot_setup_failed(Some("permission denied")),
            "boot setup failed: permission denied — nothing changed"
        );
        assert_eq!(
            boot_setup_failed(None),
            "boot setup failed: cancelled — nothing changed"
        );
        assert_eq!(
            boot_credential_rejected(None),
            "the password was rejected — try again, or esc to cancel"
        );
    }

    #[test]
    fn autostart_applied_notices() {
        assert_eq!(
            autostart_applied_notice(AutostartChoice::Off, "bob", "", true, None),
            "autostart: off — bob no longer starts with the daemon"
        );
        assert_eq!(
            autostart_applied_notice(
                AutostartChoice::Off,
                "bob",
                " — boot start removed",
                true,
                None
            ),
            "autostart: off — bob no longer starts with the daemon — boot start removed"
        );
        assert_eq!(
            autostart_applied_notice(
                AutostartChoice::Login,
                "bob",
                " — boot tasks moved to login",
                true,
                None
            ),
            "autostart: login — boot tasks moved to login"
        );
        assert_eq!(
            autostart_applied_notice(AutostartChoice::Login, "bob", "", false, Some("nope")),
            "failed: nope"
        );
    }

    // -- channels -----------------------------------------------------------

    #[test]
    fn channels_hints_report_the_current_state() {
        let r = channels_prompt(
            "bob",
            Some(&PhantomchatChannelInfo { allowed_npubs: 2 }),
            Some(&TelegramChannelInfo {
                has_token: true,
                allowed_user_ids: 3,
            }),
        );
        assert_eq!(r.title, "Chat channel for bob");
        assert_eq!(
            r.description,
            Some(AskDescription::Plain(
                "which chat surface this phantom answers on".to_string()
            ))
        );
        assert_eq!(r.options[0].value, "phantomchat");
        assert_eq!(r.options[0].hint.as_deref(), Some("2 allowed npub(s)"));
        assert_eq!(r.options[1].value, "telegram");
        assert_eq!(r.options[1].hint.as_deref(), Some("3 allowed user(s)"));
    }

    #[test]
    fn channels_hints_distinguish_armed_from_unset() {
        let armed = channels_prompt(
            "bob",
            Some(&PhantomchatChannelInfo { allowed_npubs: 0 }),
            Some(&TelegramChannelInfo {
                has_token: false,
                allowed_user_ids: 4,
            }),
        );
        assert_eq!(
            armed.options[0].hint.as_deref(),
            Some("trust-on-first-use armed")
        );
        // A telegram block without a token is not set up, whatever the list holds.
        assert_eq!(armed.options[1].hint.as_deref(), Some("not set up"));

        let unset = channels_prompt("bob", None, None);
        assert_eq!(unset.options[0].hint.as_deref(), Some("not set up"));
        assert_eq!(unset.options[1].hint.as_deref(), Some("not set up"));
    }

    #[test]
    fn channels_notice_joins_notes_and_falls_back_to_unchanged() {
        assert_eq!(channels_notice(&[]), "channels unchanged");
        assert_eq!(
            channels_notice(&["saved phantomchat".to_string(), "restart later".to_string()]),
            "saved phantomchat · restart later"
        );
        assert!(channels_saved(&["phantomchat saved".to_string()]));
        assert!(!channels_saved(&["channels unchanged".to_string()]));
        assert_eq!(channels_failed("boom"), "channels failed: boom");
    }

    // -- memory -------------------------------------------------------------

    fn memory_update() -> MemoryFlowResult {
        MemoryFlowResult::Update {
            update: EmbeddingConfigUpdate::None,
            summary: "off".to_string(),
        }
    }

    #[test]
    fn memory_gate_cancelled_and_rejected_leave_notices() {
        assert_eq!(
            memory_gate(None, |_| false).notice().as_deref(),
            Some("memory unchanged")
        );
        let rejected = MemoryFlowResult::Rejected {
            rejected: "bad key".to_string(),
        };
        assert_eq!(
            memory_gate(Some(&rejected), |_| false).notice().as_deref(),
            Some("memory unchanged — rejected: bad key")
        );
    }

    #[test]
    fn memory_gate_already_set_is_not_a_proceed() {
        let update = memory_update();
        let gate = memory_gate(Some(&update), |_| true);
        assert_eq!(gate, MemoryGate::AlreadySet);
        assert_eq!(
            gate.notice().as_deref(),
            Some("memory unchanged — already set")
        );
    }

    #[test]
    fn memory_gate_proceeds_when_the_update_changes_something() {
        let update = memory_update();
        let gate = memory_gate(Some(&update), |_| false);
        assert_eq!(
            gate,
            MemoryGate::Proceed {
                update: match &update {
                    MemoryFlowResult::Update { update, .. } => update,
                    _ => unreachable!(),
                },
                summary: "off",
            }
        );
        assert!(gate.notice().is_none());
    }

    #[test]
    fn memory_confirm_title_and_request() {
        assert_eq!(
            memory_confirm_title("bob", "off"),
            "Change bob's embeddings to off?"
        );
        let consequence = Consequence {
            summary: "writes the setting; no re-embed needed".to_string(),
            detail: String::new(),
            long_running: false,
            restarts: false,
        };
        let request = memory_confirm("bob", "off", &consequence);
        assert!(!request.danger);
        assert_eq!(request.confirm_name, None);
        assert_eq!(
            request.consequence.summary.as_deref(),
            Some("writes the setting; no re-embed needed")
        );
        assert_eq!(request.consequence.detail, None);
    }

    #[test]
    fn memory_reembed_start_uses_the_fingerprint_or_new_space() {
        let (space, state) = memory_reembed_start(Some("v1:abc"), Some(120));
        assert_eq!(space, "v1:abc");
        assert_eq!(state.total, 120);
        assert_eq!(state.done, 0);
        assert_eq!(state.path, "");
        assert!(!state.finished);

        let (space, state) = memory_reembed_start(None, None);
        assert_eq!(space, "new space");
        assert_eq!(state.total, 0);
    }

    #[test]
    fn memory_applied_notices() {
        assert_eq!(
            memory_applied_notice(&ApplyEmbeddingResult {
                ok: true,
                reembedded: true,
                error: None,
            }),
            "embeddings changed and the index is back in sync"
        );
        assert_eq!(
            memory_applied_notice(&ApplyEmbeddingResult {
                ok: true,
                reembedded: false,
                error: None,
            }),
            "embedding settings saved; no re-embed was needed"
        );
        assert_eq!(
            memory_applied_notice(&ApplyEmbeddingResult {
                ok: false,
                reembedded: false,
                error: Some("disk full".to_string()),
            }),
            "failed: disk full"
        );
        assert_eq!(memory_failed("boom"), "memory failed: boom");
    }

    // -- voice --------------------------------------------------------------

    #[test]
    fn voice_prompt_marks_the_current_provider_and_starts_there() {
        let prompt = voice_prompt("bob", VoiceProvider::OpenAiCompatible);
        assert_eq!(prompt.title, "Voice for bob");
        assert_eq!(prompt.initial.as_deref(), Some("openai-compatible"));
        assert_eq!(
            prompt.options[0].hint.as_deref(),
            Some("premium · paid (API key required)")
        );
        assert_eq!(
            prompt.options[1].hint.as_deref(),
            Some("current · paid (API key required)")
        );
        assert_eq!(prompt.options[2].hint.as_deref(), Some("text only"));

        let none = voice_prompt("bob", VoiceProvider::None);
        assert_eq!(none.options[2].hint.as_deref(), Some("current · text only"));
    }

    #[test]
    fn voice_gate_notices() {
        assert_eq!(
            voice_gate(None).notice().as_deref(),
            Some("voice unchanged")
        );
        let rejected = VoiceFlowResult::Rejected {
            rejected: "basic key refused".to_string(),
        };
        assert_eq!(
            voice_gate(Some(&rejected)).notice().as_deref(),
            Some("voice unchanged — basic key refused")
        );
    }

    #[test]
    fn voice_gate_proceeds_with_the_configured_voice() {
        let voice = crate::voice::VoiceConfig {
            key_env: None,
            tts: None,
            stt: None,
            provider: VoiceProvider::None,
            elevenlabs: None,
            openai_compatible: None,
            azure_edge: None,
            stt_timeout_ms: None,
        };
        let result = VoiceFlowResult::Configured {
            voice: Box::new(voice),
            api_key: None,
            summary: "text only".to_string(),
        };
        match voice_gate(Some(&result)) {
            VoiceGate::Proceed {
                api_key, summary, ..
            } => {
                assert_eq!(api_key, None);
                assert_eq!(summary, "text only");
            }
            _ => panic!("expected Proceed"),
        }
        assert!(voice_gate(Some(&result)).notice().is_none());
    }

    #[test]
    fn voice_confirm_and_applied_notices() {
        assert_eq!(
            voice_confirm_title("bob", "text only"),
            "Set bob's voice to text only?"
        );
        assert_eq!(
            voice_applied_notice("text only", true, None),
            "voice saved: text only"
        );
        assert_eq!(
            voice_applied_notice("text only", false, Some("denied")),
            "failed: denied"
        );
        assert_eq!(voice_failed("boom"), "voice failed: boom");
    }

    // -- decision model -----------------------------------------------------

    fn decision_update() -> DecisionModelConfigUpdate {
        DecisionModelConfigUpdate {
            provider: "openrouter".to_string(),
            stated_provider: None,
            model: None,
            base_url: None,
            key_env: "JEV_API_KEY".to_string(),
            api_key: None,
            judge: crate::tui::decision_model_flow::ConsumerUpdate { enabled: true },
            router: crate::tui::decision_model_flow::ConsumerUpdate { enabled: false },
        }
    }

    #[test]
    fn decision_model_gate_notices() {
        assert_eq!(
            decision_model_gate(None, |_| false).notice().as_deref(),
            Some("decision model unchanged")
        );
        let rejected = DecisionModelFlowResult::Rejected("bad key".to_string());
        assert_eq!(
            decision_model_gate(Some(&rejected), |_| false)
                .notice()
                .as_deref(),
            Some("decision model unchanged — rejected: bad key")
        );
        let update = DecisionModelFlowResult::Update {
            update: decision_update(),
            summary: "judge only".to_string(),
        };
        let already = decision_model_gate(Some(&update), |_| true);
        assert_eq!(already, DecisionModelGate::AlreadySet);
        assert_eq!(
            already.notice().as_deref(),
            Some("decision model unchanged — already set")
        );
        let proceed = decision_model_gate(Some(&update), |_| false);
        assert!(matches!(proceed, DecisionModelGate::Proceed { .. }));
        assert!(proceed.notice().is_none());
    }

    #[test]
    fn decision_model_confirm_and_applied_notices() {
        assert_eq!(
            decision_model_confirm_title("bob", "judge only"),
            "Set bob's decision model to judge only?"
        );
        assert_eq!(
            decision_model_applied_notice("judge only", true, None),
            "decision model saved: judge only"
        );
        assert_eq!(
            decision_model_applied_notice("judge only", false, Some("denied")),
            "failed: denied"
        );
        assert_eq!(decision_model_failed("boom"), "decision model failed: boom");
    }

    // -- brain --------------------------------------------------------------

    #[test]
    fn brain_notices() {
        assert_eq!(
            brain_failed_notice("no route"),
            "brain setup failed: no route"
        );
        assert_eq!(
            REFRESH_BRAIN_WARN,
            "tui: could not refresh the chat harness chain"
        );
    }

    // -- import -------------------------------------------------------------

    #[test]
    fn import_source_prompt_prefills_only_when_the_default_exists() {
        let present = import_source_prompt(Some("/home/u/.openclaw/workspace"));
        assert_eq!(present.title, "Import from OpenClaw");
        assert_eq!(
            present.initial.as_deref(),
            Some("/home/u/.openclaw/workspace")
        );
        assert!(!present.masked);
        assert!(!present.allow_empty);

        let absent = import_source_prompt(None);
        assert_eq!(absent.initial, None);
    }

    #[test]
    fn import_suggested_name_never_offers_workspace() {
        assert_eq!(import_suggested_name("/home/u/.openclaw/workspace"), None);
        assert_eq!(
            import_suggested_name("/home/u/.openclaw/atlas"),
            Some("atlas".to_string())
        );
        // Trailing slashes still resolve to the folder name.
        assert_eq!(
            import_suggested_name("/home/u/.openclaw/atlas/"),
            Some("atlas".to_string())
        );
        // A basename that is not a valid persona name is not offered.
        assert_eq!(import_suggested_name("/home/u/Atlas"), None);
        assert_eq!(import_suggested_name("/home/u/-atlas"), None);
    }

    #[test]
    fn import_name_prompt_states_the_rule_that_applies() {
        let suggested = import_name_prompt(Some("atlas"));
        assert_eq!(suggested.hint.as_deref(), Some("blank keeps 'atlas'"));
        assert_eq!(suggested.initial.as_deref(), Some("atlas"));
        assert!(suggested.allow_empty);

        let none = import_name_prompt(None);
        assert_eq!(
            none.hint.as_deref(),
            Some("lowercase letters, digits, '-' or '_', starting with a letter or digit")
        );
        assert_eq!(none.initial, None);
    }

    #[test]
    fn import_target_keeps_the_suggestion_on_blank() {
        assert_eq!(import_target("", Some("atlas")), "atlas");
        assert_eq!(import_target("bob", Some("atlas")), "bob");
        assert_eq!(import_target("", None), "");
    }

    #[test]
    fn import_failure_notice_prefers_the_importer_first_line() {
        assert_eq!(
            import_failure_notice("source has no SOUL.md\nsecond line", "atlas"),
            "source has no SOUL.md"
        );
        assert_eq!(
            import_failure_notice("   \n", "atlas"),
            "import of atlas failed"
        );
        assert_eq!(
            import_source_missing("/nope"),
            "import failed: no such directory: /nope"
        );
        assert_eq!(import_error_notice("denied"), "import failed: denied");
    }

    #[test]
    fn import_success_notices() {
        assert_eq!(
            import_success_notice("atlas"),
            "imported atlas from OpenClaw"
        );
        assert_eq!(
            import_configure_notice("atlas"),
            "imported atlas from OpenClaw — finish its settings below"
        );
        assert_eq!(IMPORT_CANCELLED, "import cancelled");
    }

    #[test]
    fn overwrite_confirm_is_danger_with_the_archive_consequence() {
        let c = overwrite_confirm("atlas");
        assert_eq!(c.title, "Persona 'atlas' already exists — overwrite it?");
        assert!(c.danger);
        assert_eq!(c.confirm_name, None);
        assert_eq!(
            c.consequence.summary.as_deref(),
            Some("the current directory is archived to personas-archive/ first")
        );
        assert_eq!(c.consequence.detail, None);
        assert!(!c.consequence.long_running && !c.consequence.restarts);
    }

    // -- restore ------------------------------------------------------------

    #[test]
    fn restore_prompt_lists_archives_with_the_archive_name_as_value() {
        let archive = ArchiveRow {
            archive_name: "bob-20261201".to_string(),
            name: "bob".to_string(),
            dir: "/p/personas-archive/bob-20261201".to_string(),
        };
        let prompt = restore_prompt(&[archive]);
        assert_eq!(prompt.title, "Restore an archived persona");
        assert_eq!(
            prompt.description,
            Some(AskDescription::Plain(
                "the archive is copied back under personas/ — nothing is removed from personas-archive/"
                    .to_string()
            ))
        );
        assert_eq!(prompt.options[0].value, "bob-20261201");
        assert_eq!(prompt.options[0].label, "bob");
        assert_eq!(
            prompt.options[0].hint.as_deref(),
            Some("/p/personas-archive/bob-20261201")
        );
    }

    #[test]
    fn restore_name_blank_keeps_the_archived_persona_name() {
        let prompt = restore_name_prompt("bob");
        assert_eq!(prompt.hint.as_deref(), Some("blank keeps 'bob'"));
        assert_eq!(prompt.initial.as_deref(), Some("bob"));
        assert!(prompt.allow_empty);
        assert_eq!(restore_target("", "bob"), "bob");
        assert_eq!(restore_target("robert", "bob"), "robert");
    }

    #[test]
    fn restore_notices() {
        assert_eq!(
            restore_success_notice("bob", "bob-20261201", false),
            "restored bob from bob-20261201"
        );
        assert_eq!(
            restore_success_notice("bob", "bob-20261201", true),
            "restored bob from bob-20261201 — previous bob archived"
        );
        assert_eq!(restore_error_notice("bad dir"), "restore failed: bad dir");
        assert_eq!(RESTORE_NONE, "no archived personas to restore");
        assert_eq!(RESTORE_CANCELLED, "restore cancelled");
        assert_eq!(
            RESTORE_INVALID_NAME,
            "restore failed: use lowercase letters, digits, '-' or '_'"
        );
        assert_eq!(
            IMPORT_INVALID_NAME,
            "import failed: use lowercase letters, digits, '-' or '_', starting with a letter or digit"
        );
    }

    // -- create -------------------------------------------------------------

    #[test]
    fn create_notices() {
        assert_eq!(
            wizard_created_notice("/p/personas", "atlas", true),
            "created /p/personas/atlas · identity.json · config.toml"
        );
        assert_eq!(
            wizard_created_notice("/p/personas", "atlas", false),
            "updated atlas · config.toml"
        );
        assert_eq!(
            persona_created_notice("/p/personas", "atlas"),
            "created /p/personas/atlas — finish setup in Configure"
        );
        assert_eq!(
            create_persona_error("atlas", "disk full"),
            "could not create atlas: disk full"
        );
    }

    // -- identity editor ----------------------------------------------------

    #[test]
    fn identity_prompt_marks_a_missing_file() {
        let prompt = identity_prompt(
            "bob",
            &[
                IdentityFileRow {
                    name: "SOUL.md".to_string(),
                    path: "/p/personas/bob/SOUL.md".to_string(),
                    present: true,
                },
                IdentityFileRow {
                    name: "IDENTITY.md".to_string(),
                    path: "/p/personas/bob/IDENTITY.md".to_string(),
                    present: false,
                },
            ],
        );
        assert_eq!(prompt.title, "Which file for bob?");
        assert_eq!(prompt.options[0].value, "/p/personas/bob/SOUL.md");
        assert_eq!(prompt.options[0].hint, None);
        assert_eq!(
            prompt.options[1].hint.as_deref(),
            Some("does not exist yet")
        );
    }

    #[test]
    fn editor_result_notice_reports_what_happened() {
        assert_eq!(
            editor_result_notice("/p/bob/SOUL.md", false, false, Some("EACCES")),
            "save failed: EACCES"
        );
        assert_eq!(
            editor_result_notice("/p/bob/SOUL.md", true, true, None),
            "SOUL.md saved — restart to load it"
        );
        assert_eq!(
            editor_result_notice("/p/bob/SOUL.md", false, true, None),
            "SOUL.md discarded"
        );
        assert_eq!(
            editor_result_notice("/p/bob/SOUL.md", false, false, None),
            "SOUL.md unchanged"
        );
    }

    // -- removal ------------------------------------------------------------

    #[test]
    fn remove_guard_only_blocks_the_default() {
        assert_eq!(remove_guard_notice("phantom", 2, "bob"), None);
        assert_eq!(
            remove_guard_notice("phantom", 2, "phantom").as_deref(),
            Some("phantom is the default — make another phantom the default before removing it")
        );
        assert_eq!(
            remove_guard_notice("phantom", 1, "phantom").as_deref(),
            Some(
                "phantom is the only phantom on this host and the default — nothing to hand the \
                 host to"
            )
        );
    }

    #[test]
    fn remove_confirm_matches_the_confirm_screen_fixture() {
        let request = remove_confirm("bob", false);
        assert_eq!(request.title, "Remove bob from this host?");
        assert!(request.danger);
        assert_eq!(request.confirm_name.as_deref(), Some("bob"));
        assert_eq!(
            request.consequence.summary.as_deref(),
            Some("bob's directory moves to personas-archive/; its engine auth is cleared")
        );
        assert!(request.consequence.restarts);
        assert!(!request.consequence.long_running);
    }

    #[test]
    fn removal_notice_reports_the_archive_or_the_error() {
        assert_eq!(
            removal_notice(
                "bob",
                &ApplyRemovePersonaResult {
                    ok: true,
                    archive: Some("bob-20261223".to_string()),
                    error: None,
                }
            ),
            "removed bob — archived as bob-20261223"
        );
        assert_eq!(
            removal_notice(
                "bob",
                &ApplyRemovePersonaResult {
                    ok: false,
                    archive: None,
                    error: Some("busy".to_string()),
                }
            ),
            "failed: busy"
        );
    }

    // -- chat banner --------------------------------------------------------

    #[test]
    fn banner_status_names_the_ring_and_the_autostart_state() {
        assert_eq!(chat_banner_status("stable", None), "channel: stable");
        let default_off = BannerPersona {
            is_default: true,
            autostart: false,
            autostart_mode: None,
        };
        assert_eq!(
            chat_banner_status("stable", Some(&default_off)),
            "channel: stable · autostart: off"
        );
        assert!(chat_banner_bad(Some(&default_off)));

        let default_boot = BannerPersona {
            is_default: true,
            autostart: true,
            autostart_mode: Some("boot"),
        };
        assert_eq!(
            chat_banner_status("preview", Some(&default_boot)),
            "channel: preview · autostart: boot"
        );
        assert!(!chat_banner_bad(Some(&default_boot)));

        let default_login_default = BannerPersona {
            is_default: true,
            autostart: true,
            autostart_mode: None,
        };
        assert_eq!(
            chat_banner_status("stable", Some(&default_login_default)),
            "channel: stable · autostart: login"
        );

        let sibling_on = BannerPersona {
            is_default: false,
            autostart: true,
            autostart_mode: None,
        };
        assert_eq!(
            chat_banner_status("stable", Some(&sibling_on)),
            "channel: stable · autostart: on"
        );
        assert!(!chat_banner_bad(Some(&sibling_on)));
        assert!(!chat_banner_bad(None));

        // Only the loud state colours the status text; every other banner
        // keeps the dim bar treatment.
        assert_eq!(
            chat_banner_status_color(Some(&default_off)),
            Some(COLOR_BAD)
        );
        assert_eq!(chat_banner_status_color(Some(&default_boot)), None);
        assert_eq!(chat_banner_status_color(Some(&sibling_on)), None);
        assert_eq!(chat_banner_status_color(None), None);
    }
}

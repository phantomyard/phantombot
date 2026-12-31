//! The side-effecting half of the TUI (`src/tui/actions.ts`), R8.
//!
//! ## Changing a setting is an ACTION, not a write
//!
//! Every action here does three things in order:
//!
//!   1. Declares its consequence before it runs (`describe_*`), so the screen
//!      can state it at the point of choice rather than afterwards.
//!   2. Performs the consequence itself — re-embed, restart, listener rebuild —
//!      rather than printing an instruction.
//!   3. Reports it finishing, with real counts, so success is observed and not
//!      inferred from an absence of errors.
//!
//! Rule: **no screen may leave the system needing a follow-up command.**
//!
//! Every action reuses the function the equivalent subcommand calls
//! (`apply_embedding_config`, `apply_voice_config`, the memory index job,
//! `write_autostart_personas`, `set_persona_secret`). None of them reimplements
//! a write — otherwise the CLI and the TUI drift and the CLI quietly becomes
//! the untested surface.
//!
//! ## Rust translation
//!
//! The TS module throws for an unexpected failure and catches where the screen
//! shows `failed: ${error}`; both become `ok: false, error` here, so a caller
//! never has to choose between a returned message and a panic. The
//! side-effecting calls sit behind [`ActionDeps`] (the real host is
//! [`LiveActionDeps`]), so the ordering, refusal and reporting rules are
//! testable without a vault, a service manager or a clock.

use std::io::Write;
use std::path::Path;

use serde_json::Value;

use crate::config::Config;
use crate::decision_model_cli::SetSecretResult;
use crate::memory::config::Embeddings as MemoryEmbeddings;
use crate::memory::embed_job::{
    run_embed_job, run_embedding_preflight, run_turn_embed_job, ConfigEmbedder, EmbedProgress,
    RunEmbedJobInput, RunTurnEmbedJobInput,
};
use crate::memory::index_cli::{provider_name, reembed_line};
use crate::memory::index_write;
use crate::services::lifecycle::ServiceControlResult;
use crate::state::State;
use crate::tui::decision_model_flow::DecisionModelConfigUpdate;
use crate::tui::memory_flow::EmbeddingConfigUpdate;
use crate::tui::theme::human_count;
use crate::voice::VoiceConfig;

/// What a pending change will do, stated before the user commits to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Consequence {
    /// One line, present tense: "re-embeds 12,904 chunks".
    pub summary: String,
    /// Longer explanation for the confirm panel.
    pub detail: String,
    /// True when the action runs a long job the user can leave and return to.
    pub long_running: bool,
    /// True when the daemon has to restart for the change to take effect.
    pub restarts: bool,
}

impl Consequence {
    fn new(
        summary: impl Into<String>,
        detail: impl Into<String>,
        long_running: bool,
        restarts: bool,
    ) -> Self {
        Consequence {
            summary: summary.into(),
            detail: detail.into(),
            long_running,
            restarts,
        }
    }
}

/// `EmbeddingChange`.
#[derive(Debug, Clone, PartialEq)]
pub struct EmbeddingChange {
    pub next: EmbeddingConfigUpdate,
    /// Current chunk count, for the estimate. `None` when unknown.
    pub indexed_chunks: Option<u64>,
}

/// The generic `{ ok, error? }` answer of the write actions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyOutcome {
    pub ok: bool,
    pub error: Option<String>,
}

impl ApplyOutcome {
    pub fn ok() -> Self {
        ApplyOutcome {
            ok: true,
            error: None,
        }
    }
    pub fn failed(error: impl Into<String>) -> Self {
        ApplyOutcome {
            ok: false,
            error: Some(error.into()),
        }
    }
}

/// `ApplyEmbeddingResult`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyEmbeddingResult {
    pub ok: bool,
    pub reembedded: bool,
    /// Non-empty when the re-embed reported a problem.
    pub error: Option<String>,
}

/// `applyAutostart`'s answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyAutostartResult {
    pub ok: bool,
    pub list: Vec<String>,
    pub error: Option<String>,
}

/// `applyRemovePersona`'s answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyRemovePersonaResult {
    pub ok: bool,
    pub archive: Option<String>,
    pub error: Option<String>,
}

impl ApplyRemovePersonaResult {
    fn failed(error: impl Into<String>) -> Self {
        ApplyRemovePersonaResult {
            ok: false,
            archive: None,
            error: Some(error.into()),
        }
    }
}

/// The Autostart selector's values: "off" | "login" | "boot".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutostartChoice {
    Off,
    Login,
    Boot,
}

// ---------------------------------------------------------------------------
// Embedding space
// ---------------------------------------------------------------------------

/// Does moving from `config`'s current embedding settings to `next` change the
/// SPACE — i.e. invalidate every stored vector?
///
/// The document prefix is part of the fingerprint. The QUERY prefix is not,
/// and this is the one asymmetry the UI must respect: offering a re-embed after
/// a query-prefix change would burn a full index rebuild for no reason at all.
pub fn embedding_space_changes(config: &Config, next: &EmbeddingConfigUpdate) -> bool {
    let before = crate::memory::config::embedding_space_for_config(&config.embeddings);
    match next {
        EmbeddingConfigUpdate::None => before.is_some(),
        EmbeddingConfigUpdate::Gemini { model, dims, .. } => {
            let Some(before) = before else {
                return true;
            };
            if before.provider != "gemini" {
                return true;
            }
            if let Some(model) = model {
                if !model.is_empty() && *model != before.model {
                    return true;
                }
            }
            if let Some(dims) = dims {
                if *dims != 0 && (*dims as i64) != before.dimensions {
                    return true;
                }
            }
            false
        }
        EmbeddingConfigUpdate::OpenAiCompatible(o) => {
            let Some(before) = before else {
                return true;
            };
            if before.provider != "openai-compatible" {
                return true;
            }
            if !o.model.is_empty() && o.model != before.model {
                return true;
            }
            if let Some(dims) = o.dims {
                if dims != 0 && (dims as i64) != before.dimensions {
                    return true;
                }
            }
            if let Some(prefix) = &o.document_prefix {
                if *prefix != before.document_prefix {
                    return true;
                }
            }
            false
        }
    }
}

/// `describeEmbeddingChange`.
pub fn describe_embedding_change(config: &Config, change: &EmbeddingChange) -> Consequence {
    if !embedding_space_changes(config, &change.next) {
        return Consequence::new(
            "writes the setting; no re-embed needed",
            "The embedding space is unchanged, so every stored vector stays \
             visible. (A query-prefix change lands here on purpose: the query \
             prefix is not part of the space fingerprint.)",
            false,
            false,
        );
    }
    if matches!(change.next, EmbeddingConfigUpdate::None) {
        return Consequence::new(
            "turns embeddings off; vectors are kept, not deleted",
            "Recall falls back to OKF field-weighted lexical search. Nothing is \
             erased — choosing the same provider, model and dimensions again \
             makes the existing vectors visible with no re-embed.",
            false,
            false,
        );
    }
    let summary = match change.indexed_chunks.filter(|n| *n > 0) {
        Some(n) => format!("re-embeds {} chunks", human_count(Some(n))),
        None => "re-embeds the whole index".to_string(),
    };
    Consequence::new(
        summary,
        "This changes the embedding space fingerprint, so every existing \
         vector becomes invisible to search — queries are space-scoped. The \
         old vectors are kept until the rebuild finishes and recall stays on \
         lexical in the meantime, so nothing goes dark. This runs here; there \
         is no command to run afterwards.",
        true,
        false,
    )
}

/// `ApplyEmbeddingInput` — the persona is the one whose embeddings are edited
/// (`on_progress`/`out`/`err` are the optional sinks).
pub struct ApplyEmbeddingInput<'a> {
    pub config: &'a Config,
    pub persona: &'a str,
    pub change: &'a EmbeddingChange,
    pub on_progress: Option<&'a mut dyn FnMut(&EmbedProgress)>,
    /// Collects the re-embed job's own output for the results panel.
    pub out: &'a mut dyn Write,
    pub err: &'a mut dyn Write,
}

// ---------------------------------------------------------------------------
// Voice / decision model / autostart / channel / persona descriptions
// ---------------------------------------------------------------------------

/// `describeVoiceChange`.
pub fn describe_voice_change(_voice: &VoiceConfig) -> Consequence {
    Consequence::new(
        "validates the key, then restarts the voice listener",
        "The key is checked with one live call before anything is stored; a \
         key that fails validation never reaches the vault.",
        false,
        true,
    )
}

/// `describeDecisionModelChange`.
pub fn describe_decision_model_change(update: &DecisionModelConfigUpdate) -> Consequence {
    let judge_on = update.judge.enabled;
    let router_on = update.router.enabled;
    let what = if judge_on && router_on {
        "the threat judge and the brain-swap router"
    } else if judge_on {
        "the threat judge"
    } else if router_on {
        "the brain-swap router"
    } else {
        "nothing — the decision model stays disabled"
    };
    let detail = if update.api_key.is_some() {
        format!(
            "The new key was validated with one live call and is stored in the vault as {}; nothing secret touches config.toml.",
            update.key_env
        )
    } else {
        format!(
            "No new credential is stored — the existing {} is reused. An enabled consumer decides; the harness judge / keyword scorer stays as the fallback on any error or timeout, and `phantombot doctor` reports when that fallback is happening.",
            update.key_env
        )
    };
    Consequence::new(
        format!("points {what} at the decision model (TypeSafe Jev), then restarts the daemon"),
        detail,
        false,
        true,
    )
}

/// `describeAutostartChange`.
pub fn describe_autostart_change(persona: &str, on: bool) -> Consequence {
    let summary = if on {
        format!("{persona} starts with the daemon")
    } else {
        format!("{persona} no longer starts at boot")
    };
    Consequence::new(
        summary,
        "autostart_personas is a HOST setting, not a per-phantom one — it lives \
         in the global config.toml. It takes effect when the daemon next builds \
         its listeners, so the service is restarted for you.",
        false,
        true,
    )
}

/// `describeUpdateChannelChange`.
pub fn describe_update_channel_change(to: &str) -> Consequence {
    let detail = format!(
        "update_channel is a HOST setting in the global config.toml. {}",
        if to == "preview" {
            "'preview' installs every Preview release, within an hour of it being published."
        } else {
            "'stable' only moves when a preview build is promoted, so it lags main by days."
        }
    );
    Consequence::new(
        format!("this host follows the {to} release ring"),
        detail,
        false,
        false,
    )
}

/// `describePersonaRemoval`.
pub fn describe_persona_removal(persona: &str, autostarted: bool) -> Consequence {
    let detail = format!(
        "The phantom goes quiet on this host: its persona directory is archived \
         (timestamped, restorable later via persona --import), its per-persona \
         engine credential store (pi-native/personas/{persona}) is removed so a \
         persona re-created under this name starts clean{} and the daemon \
         restarts without it. Its channels and heartbeat timers stop with it.",
        if autostarted {
            ", its autostart entry is dropped,"
        } else {
            ","
        }
    );
    Consequence::new(
        format!("{persona}'s directory moves to personas-archive/; its engine auth is cleared"),
        detail,
        false,
        true,
    )
}

/// `describeDefaultPersonaChange`.
pub fn describe_default_persona_change(from: &str, to: &str) -> Consequence {
    Consequence::new(
        format!("{to} takes over /update and /restart from {from}"),
        "The default persona owns the host-level slash commands. Reassigning it \
         moves control of updating and restarting this box to a different \
         phantom, and changes which persona a bare command targets.",
        false,
        true,
    )
}

// ---------------------------------------------------------------------------
// Side-effect seams
// ---------------------------------------------------------------------------

/// Everything the actions reach outside this module. The real host is
/// [`LiveActionDeps`]; tests script each method.
pub trait ActionDeps {
    /// `process.env.PHANTOMBOT_PERSONA?.trim()` — `None` when unset/blank.
    fn agent_persona(&mut self) -> Option<String>;

    fn apply_embedding_config(
        &mut self,
        config: &Config,
        persona: &str,
        update: &EmbeddingConfigUpdate,
    ) -> Result<(), String>;

    /// `runMemoryIndex({ persona, reembed: true, onProgress, out, err })` —
    /// it loads `loadConfig()` itself, after the write.
    fn run_reembed(
        &mut self,
        persona: &str,
        on_progress: Option<&mut dyn FnMut(&EmbedProgress)>,
        out: &mut dyn Write,
        err: &mut dyn Write,
    ) -> i32;

    fn apply_voice_config(
        &mut self,
        config: &Config,
        persona: &str,
        voice: &VoiceConfig,
        api_key: Option<&str>,
    ) -> Result<(), String>;

    fn apply_decision_model_config(
        &mut self,
        config: &Config,
        persona: &str,
        update: &DecisionModelConfigUpdate,
    ) -> Result<(), String>;

    fn write_autostart_personas(
        &mut self,
        config: &mut Config,
        picked: &[String],
    ) -> Result<Vec<String>, String>;

    fn write_autostart_mode(
        &mut self,
        config: &mut Config,
        persona: &str,
        mode: Option<&str>,
    ) -> Result<(), String>;

    /// `syncHeartbeatInstances` — best-effort, the heal reconciles regardless.
    fn sync_heartbeat_instances(&mut self, personas: &[String]);

    fn write_update_channel(&mut self, config: &mut Config, channel: &str) -> Result<(), String>;

    fn archive_persona(&mut self, personas_dir: &Path, persona: &str) -> Result<String, String>;

    /// Remove the persona's native engine scope (`dirname(nativeAgentDir())`).
    fn remove_native_agent_dir(&mut self, persona: &str) -> Result<(), String>;

    fn load_state(&mut self) -> Result<State, String>;
    fn save_state(&mut self, state: &State) -> Result<(), String>;

    fn set_secret(
        &mut self,
        config: &Config,
        name: &str,
        value: &str,
        persona: &str,
    ) -> SetSecretResult;
    fn unset_secret(&mut self, config: &Config, name: &str, persona: &str) -> SetSecretResult;

    fn restart_service(&mut self) -> ServiceControlResult;
}

fn restart_error(r: &ServiceControlResult) -> String {
    r.stderr
        .clone()
        .unwrap_or_else(|| "restart failed".to_string())
}

// ---------------------------------------------------------------------------
// The actions
// ---------------------------------------------------------------------------

/// Write the embedding settings, then — when the space changed — re-embed.
///
/// The order matters: config first, then the rebuild, because the index job
/// resolves the embedder from the CONFIG. A rebuild before the write would
/// re-embed into the space we are leaving.
pub fn apply_embedding(
    input: ApplyEmbeddingInput<'_>,
    deps: &mut dyn ActionDeps,
) -> ApplyEmbeddingResult {
    let needs_reembed = embedding_space_changes(input.config, &input.change.next);
    if let Err(error) = deps.apply_embedding_config(input.config, input.persona, &input.change.next)
    {
        return ApplyEmbeddingResult {
            ok: false,
            reembedded: false,
            error: Some(error),
        };
    }
    if !needs_reembed || matches!(input.change.next, EmbeddingConfigUpdate::None) {
        return ApplyEmbeddingResult {
            ok: true,
            reembedded: false,
            error: None,
        };
    }
    let code = deps.run_reembed(input.persona, input.on_progress, input.out, input.err);
    if code == 0 {
        ApplyEmbeddingResult {
            ok: true,
            reembedded: true,
            error: None,
        }
    } else {
        ApplyEmbeddingResult {
            ok: false,
            reembedded: true,
            error: Some(format!(
                "re-embed exited {code}; recall is still on lexical"
            )),
        }
    }
}

/// `applyVoice`: the key is validated by `apply_voice_config` (one live call
/// before anything is stored), then the listener is restarted.
pub fn apply_voice(
    config: &Config,
    persona: &str,
    voice: &VoiceConfig,
    api_key: Option<&str>,
    deps: &mut dyn ActionDeps,
) -> ApplyOutcome {
    if let Err(error) = deps.apply_voice_config(config, persona, voice, api_key) {
        return ApplyOutcome::failed(error);
    }
    let r = deps.restart_service();
    if r.ok {
        ApplyOutcome::ok()
    } else {
        ApplyOutcome::failed(restart_error(&r))
    }
}

/// `applyDecisionModel`: the same `apply_decision_model_config` the CLI calls.
/// No listener to bounce here; the daemon picks `[jev]` up on its next start.
pub fn apply_decision_model(
    config: &Config,
    persona: &str,
    update: &DecisionModelConfigUpdate,
    deps: &mut dyn ActionDeps,
) -> ApplyOutcome {
    match deps.apply_decision_model_config(config, persona, update) {
        Ok(()) => ApplyOutcome::ok(),
        Err(error) => ApplyOutcome::failed(error),
    }
}

/// `applyAutostart`: membership in `autostart_personas` decides WHETHER a
/// persona starts; the per-persona `[autostart_modes]` record decides HOW.
pub fn apply_autostart(
    config: &mut Config,
    persona: &str,
    on: bool,
    deps: &mut dyn ActionDeps,
) -> ApplyAutostartResult {
    let current = config.autostart_personas.clone().unwrap_or_default();
    let mut picked = current.clone();
    if on {
        if !picked.iter().any(|n| n == persona) {
            picked.push(persona.to_string());
        }
    } else {
        picked.retain(|n| n != persona);
    }
    let list = match deps.write_autostart_personas(config, &picked) {
        Ok(list) => list,
        Err(error) => {
            return ApplyAutostartResult {
                ok: false,
                list: current,
                error: Some(error),
            }
        }
    };
    // Provision/retire the persona's heartbeat timer instance right away
    // (#486) — best-effort; the next heartbeat heal reconciles regardless.
    let served = crate::maintenance_heal::served_personas(&config.default_persona, &list);
    deps.sync_heartbeat_instances(&served);
    let r = deps.restart_service();
    if r.ok {
        ApplyAutostartResult {
            ok: true,
            list,
            error: None,
        }
    } else {
        ApplyAutostartResult {
            ok: false,
            list,
            error: Some(restart_error(&r)),
        }
    }
}

/// Apply an Autostart selector choice: the list membership of
/// [`apply_autostart`], then the mode record (off/login remove it; boot sets
/// `"boot"`). The caller runs the platform privilege setup FIRST, so a failed
/// Boot writes nothing and the old state stands.
pub fn apply_autostart_choice(
    config: &mut Config,
    persona: &str,
    choice: AutostartChoice,
    deps: &mut dyn ActionDeps,
) -> ApplyAutostartResult {
    let r = apply_autostart(config, persona, choice != AutostartChoice::Off, deps);
    let mode = if choice == AutostartChoice::Boot {
        Some("boot")
    } else {
        None
    };
    if let Err(error) = deps.write_autostart_mode(config, persona, mode) {
        return ApplyAutostartResult {
            ok: false,
            list: r.list,
            error: Some(error),
        };
    }
    r
}

/// `applyUpdateChannel`: point the host's release ring at "stable" or
/// "preview". "stable" is the resolved default, so choosing it DELETES the key
/// rather than writing it. Refused under `PHANTOMBOT_PERSONA`: a persona agent
/// must not change the release ring the whole box follows.
pub fn apply_update_channel(
    config: &mut Config,
    channel: &str,
    deps: &mut dyn ActionDeps,
) -> ApplyOutcome {
    if let Some(agent) = deps.agent_persona() {
        return ApplyOutcome::failed(format!(
            "refusing to set update_channel to '{channel}': running as persona '{agent}' (PHANTOMBOT_PERSONA)."
        ));
    }
    match deps.write_update_channel(config, channel) {
        Ok(()) => ApplyOutcome::ok(),
        Err(error) => ApplyOutcome::failed(error),
    }
}

/// Remove a phantom from this host by ARCHIVING it.
///
/// Refusals, both mirrored from `apply_default_persona`: under
/// `PHANTOMBOT_PERSONA` (a persona agent must not be able to delete its
/// neighbours) and for the default persona. The autostart entry is dropped
/// BEFORE the directory moves, so a concurrent daemon rebuild never reads a
/// boot list naming a directory that is no longer there. The native engine
/// scope (`pi-native/personas/<name>`) is pruned too so a persona re-created
/// under the same name starts clean; that removal is best-effort and logged,
/// never fatal (the directory has already moved into the archive).
pub fn apply_remove_persona(
    config: &mut Config,
    persona: &str,
    deps: &mut dyn ActionDeps,
) -> ApplyRemovePersonaResult {
    if let Some(agent) = deps.agent_persona() {
        return ApplyRemovePersonaResult::failed(format!(
            "refusing to remove persona '{persona}': running as persona '{agent}' (PHANTOMBOT_PERSONA)."
        ));
    }
    if persona == config.default_persona {
        return ApplyRemovePersonaResult::failed(format!(
            "'{persona}' is the default persona — make another phantom the default before removing it."
        ));
    }
    let result = (|| -> Result<ApplyRemovePersonaResult, String> {
        let current = config.autostart_personas.clone().unwrap_or_default();
        if current.iter().any(|n| n == persona) {
            let filtered: Vec<String> = current.iter().filter(|n| *n != persona).cloned().collect();
            let list = deps.write_autostart_personas(config, &filtered)?;
            let served = crate::maintenance_heal::served_personas(&config.default_persona, &list);
            deps.sync_heartbeat_instances(&served);
        }
        // The mode record is the OTHER half of the same host roster, and it can
        // outlive `autostart_personas`, so it is pruned on its own presence
        // rather than inside the branch above.
        if config
            .autostart_modes
            .as_ref()
            .is_some_and(|m| m.contains_key(persona))
        {
            deps.write_autostart_mode(config, persona, None)?;
        }
        let archive = deps.archive_persona(&config.personas_dir, persona)?;
        if let Err(error) = deps.remove_native_agent_dir(persona) {
            crate::log::warn(
                "persona remove: could not remove the native agent dir",
                &[
                    ("persona", Value::String(persona.to_string())),
                    ("error", Value::String(error)),
                ],
            );
        }
        let r = deps.restart_service();
        if r.ok {
            Ok(ApplyRemovePersonaResult {
                ok: true,
                archive: Some(archive),
                error: None,
            })
        } else {
            Ok(ApplyRemovePersonaResult::failed(restart_error(&r)))
        }
    })();
    match result {
        Ok(r) => r,
        Err(error) => ApplyRemovePersonaResult::failed(error),
    }
}

/// Reassign the host-wide default persona.
///
/// WRITES state.json, NOT config.toml: state WINS over the config layer, so a
/// config-only write returns success and changes nothing on any host that has
/// ever created a persona. Refused under `PHANTOMBOT_PERSONA`.
pub fn apply_default_persona(
    config: &mut Config,
    persona: &str,
    deps: &mut dyn ActionDeps,
) -> ApplyOutcome {
    if let Some(agent) = deps.agent_persona() {
        return ApplyOutcome::failed(format!(
            "refusing to switch default_persona to '{persona}': running as persona '{agent}' (PHANTOMBOT_PERSONA)."
        ));
    }
    // Re-load rather than trusting a snapshot: another writer may have touched
    // state while the confirm panel was open, and writing a stale object would
    // clobber its fields.
    let mut state = match deps.load_state() {
        Ok(state) => state,
        Err(error) => return ApplyOutcome::failed(error),
    };
    let current = state
        .default_persona
        .clone()
        .unwrap_or_else(|| config.default_persona.clone());
    if current == persona {
        return ApplyOutcome::ok();
    }
    state.default_persona = Some(persona.to_string());
    if let Err(error) = deps.save_state(&state) {
        return ApplyOutcome::failed(error);
    }
    config.default_persona = persona.to_string();
    let r = deps.restart_service();
    if r.ok {
        ApplyOutcome::ok()
    } else {
        ApplyOutcome::failed(restart_error(&r))
    }
}

/// Store a secret in one persona's vault (write-only from the app's point of
/// view: a value is never echoed back).
pub fn set_secret(
    config: &Config,
    persona: &str,
    name: &str,
    value: &str,
    deps: &mut dyn ActionDeps,
) -> ApplyOutcome {
    let r = deps.set_secret(config, name, value, persona);
    if r.ok {
        ApplyOutcome::ok()
    } else {
        ApplyOutcome::failed(r.error.unwrap_or_default())
    }
}

/// Remove a secret from one persona's vault.
pub fn unset_secret(
    config: &Config,
    persona: &str,
    name: &str,
    deps: &mut dyn ActionDeps,
) -> ApplyOutcome {
    let r = deps.unset_secret(config, name, persona);
    if r.ok {
        ApplyOutcome::ok()
    } else {
        ApplyOutcome::failed(r.error.unwrap_or_default())
    }
}

// ---------------------------------------------------------------------------
// The live host
// ---------------------------------------------------------------------------

/// The production seams: the real vault, config writers, service manager and
/// state file.
pub struct LiveActionDeps;

impl ActionDeps for LiveActionDeps {
    fn agent_persona(&mut self) -> Option<String> {
        let trimmed = crate::js::trim(&std::env::var("PHANTOMBOT_PERSONA").ok()?).to_string();
        (!trimmed.is_empty()).then_some(trimmed)
    }

    fn apply_embedding_config(
        &mut self,
        config: &Config,
        persona: &str,
        update: &EmbeddingConfigUpdate,
    ) -> Result<(), String> {
        let mut deps = crate::embedding_cli::LiveEmbeddingDeps;
        crate::embedding_cli::apply_embedding_config(config, persona, update, &mut deps)
    }

    fn run_reembed(
        &mut self,
        persona: &str,
        on_progress: Option<&mut dyn FnMut(&EmbedProgress)>,
        out: &mut dyn Write,
        err: &mut dyn Write,
    ) -> i32 {
        // `runMemoryIndex` resolves `loadConfig(persona)` itself, AFTER the
        // settings write: the config the screen opened with still holds the
        // provider, model and dims being left behind. The persona's OWN layer
        // is the one to read — a non-default phantom must re-embed with its
        // own embeddings block, never the host/default phantom's.
        match crate::config::load_for_persona(persona) {
            Ok(config) => live_run_reembed(&config, persona, on_progress, out, err),
            Err(e) => {
                let _ = writeln!(err, "{e}");
                1
            }
        }
    }

    fn apply_voice_config(
        &mut self,
        config: &Config,
        persona: &str,
        voice: &VoiceConfig,
        api_key: Option<&str>,
    ) -> Result<(), String> {
        let mut write_secret = vault_write_secret;
        crate::voice_cli::apply_voice_config(config, persona, voice, api_key, &mut write_secret)
    }

    fn apply_decision_model_config(
        &mut self,
        config: &Config,
        persona: &str,
        update: &DecisionModelConfigUpdate,
    ) -> Result<(), String> {
        let mut write_secret = vault_write_secret;
        crate::decision_model_cli::apply_decision_model_config(
            config,
            persona,
            update,
            &mut write_secret,
        )
    }

    fn write_autostart_personas(
        &mut self,
        config: &mut Config,
        picked: &[String],
    ) -> Result<Vec<String>, String> {
        crate::persona_default::write_autostart_personas(config, picked)
    }

    fn write_autostart_mode(
        &mut self,
        config: &mut Config,
        persona: &str,
        mode: Option<&str>,
    ) -> Result<(), String> {
        crate::persona_default::write_autostart_mode(config, persona, mode)
    }

    fn sync_heartbeat_instances(&mut self, personas: &[String]) {
        if cfg!(target_os = "linux") {
            let _ = crate::services::systemd::default_sync_heartbeat_instances(personas);
        } else if cfg!(target_os = "macos") {
            let _ = crate::services::launchd::default_sync_launchd_heartbeat_instances(personas);
        }
    }

    fn write_update_channel(&mut self, config: &mut Config, channel: &str) -> Result<(), String> {
        let path = config.config_path.clone();
        let channel = channel.to_string();
        let value = channel.clone();
        crate::config::persona_config::update_config_toml(&path, move |toml| {
            if channel == "stable" {
                toml.remove("update_channel");
            } else {
                toml.insert(
                    "update_channel".to_string(),
                    toml::Value::String(channel.clone()),
                );
            }
        })
        .map_err(|e| e.to_string())?;
        config.update_channel = Some(value);
        Ok(())
    }

    fn archive_persona(&mut self, personas_dir: &Path, persona: &str) -> Result<String, String> {
        crate::persona::archive::archive_persona(personas_dir, persona)
            .map(|a| a.archive_name)
            .map_err(|e| e.to_string())
    }

    fn remove_native_agent_dir(&mut self, persona: &str) -> Result<(), String> {
        let dir = crate::turn::native_agent_dir::native_agent_dir(
            &crate::paths::xdg_data_home(),
            Some(persona),
        );
        let scope = dir
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| dir.clone());
        if scope.exists() {
            std::fs::remove_dir_all(&scope).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn load_state(&mut self) -> Result<State, String> {
        crate::state::load_state()
    }

    fn save_state(&mut self, state: &State) -> Result<(), String> {
        crate::state::save_state(state).map(|_| ())
    }

    fn set_secret(
        &mut self,
        config: &Config,
        name: &str,
        value: &str,
        persona: &str,
    ) -> SetSecretResult {
        crate::decision_model_cli::set_persona_secret(config, name, value, Some(persona))
    }

    fn unset_secret(&mut self, config: &Config, name: &str, persona: &str) -> SetSecretResult {
        crate::embedding_cli::unset_persona_secret(config, name, persona)
    }

    fn restart_service(&mut self) -> ServiceControlResult {
        crate::services::platform::default_service_control().restart()
    }
}

/// The vault write both the voice and decision-model writers take.
fn vault_write_secret(config: &Config, name: &str, value: &str, persona: &str) -> SetSecretResult {
    crate::decision_model_cli::set_persona_secret(config, name, value, Some(persona))
}

/// `runMemoryIndex({ persona, reembed: true, onProgress, out, err })`: probe
/// the provider once, then rebuild only the derived vectors (notes + turns)
/// and drop obsolete embedding spaces. Mirrors `memory index --reembed` line
/// for line, over the `config` the action already holds.
fn live_run_reembed(
    config: &Config,
    persona: &str,
    on_progress: Option<&mut dyn FnMut(&EmbedProgress)>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let dir = config.personas_dir.join(persona);
    if !dir.is_dir() {
        let _ = writeln!(err, "persona '{persona}' not found at {}", dir.display());
        return 2;
    }
    let ix_path = crate::memory::index_path(persona);
    let ix = match index_write::open(&ix_path) {
        Ok(ix) => ix,
        Err(e) => {
            let _ = writeln!(err, "{e}");
            return 1;
        }
    };
    let embeddings = MemoryEmbeddings::of(config);
    let Some(embedder) = ConfigEmbedder::new(&embeddings) else {
        let _ = writeln!(
            err,
            "(embeddings provider is \"{}\"; configure an embedding provider before --reembed)",
            provider_name(&embeddings)
        );
        return 1;
    };
    let space = embedder.space.clone().or_else(|| embeddings.space());
    let Some(space) = space else {
        let _ = writeln!(
            err,
            "cannot reembed: the configured provider has no known embedding dimensions; validate the provider first"
        );
        return 1;
    };
    let max_chunk_chars = embeddings
        .document_chunk_chars()
        .unwrap_or(crate::memory::config::DEFAULT_GEMINI_MAX_CHUNK_CHARS);
    let preflight = match run_embedding_preflight(&dir, &ix, &embedder, max_chunk_chars) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "{e}");
            return 1;
        }
    };
    if !preflight.ok {
        let path = match &preflight.path {
            Some(p) if !p.is_empty() => format!(" for {p}"),
            _ => String::new(),
        };
        let error = preflight
            .error
            .clone()
            .unwrap_or_else(|| "unknown embedding failure".to_string());
        let _ = writeln!(err, "reembed preflight failed{path}: {error}");
        return 1;
    }
    if let Err(e) = ix.refresh_stale(&dir, false) {
        let _ = writeln!(err, "{e}");
        return 1;
    }
    let _ = writeln!(
        out,
        "rebuilding derived vectors for '{persona}' (source files, raw turns, and FTS are preserved)…"
    );
    let mut on_progress = on_progress;
    let mut forward = |progress: &EmbedProgress| {
        if let Some(f) = on_progress.as_deref_mut() {
            f(progress);
        }
    };
    let notes = match run_embed_job(RunEmbedJobInput {
        persona_dir: &dir,
        index: &ix,
        embedder: &embedder,
        max_chunk_chars,
        force: true,
        space: Some(&space),
        on_progress: Some(&mut forward),
    }) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "{e}");
            return 1;
        }
    };
    let turns = match run_turn_embed_job(RunTurnEmbedJobInput {
        index: &ix,
        embedder: &embedder,
        space: Some(&space),
        on_progress: Some(&mut forward),
    }) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "{e}");
            return 1;
        }
    };
    let failures = notes.failed_chunks + turns.failed;
    if failures == 0 {
        let _ = ix.remove_obsolete_embedding_spaces(&space);
    }
    let _ = writeln!(out, "{}", reembed_line(&notes, &turns, failures).trim_end());
    let mut shown = 0usize;
    for e in notes.errors.iter().take(5) {
        let _ = writeln!(err, "  note {}: {}", e.path, e.error);
        shown += 1;
    }
    for e in turns.errors.iter().take(5usize.saturating_sub(shown)) {
        let _ = writeln!(err, "  turn {}: {}", e.path, e.error);
    }
    if failures > 0 {
        1
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ClaudeHarness, Harnesses, PiHarness};
    use crate::memory::embed_job::EmbedJobResult;
    use crate::tui::decision_model_flow::ConsumerUpdate;
    use crate::tui::memory_flow::OpenAiCompatibleConfigUpdate;
    use crate::voice::VoiceProvider;
    use std::path::PathBuf;

    fn base_config() -> Config {
        Config {
            default_persona: "phantom".into(),
            autostart_personas: Some(vec!["phantom".into(), "kai".into()]),
            autostart_modes: None,
            persona_layer: None,
            harness_idle_timeout_ms: 0,
            harness_hard_timeout_ms: 0,
            harness_soft_timeout_ms: None,
            harness_nudge_cap: None,
            harness_tool_timeout_ms: None,
            harness_thinking_timeout_ms: None,
            harness_startup_timeout_ms: 0,
            personas_dir: PathBuf::from("/tmp/personas"),
            memory_db_path: PathBuf::from("/tmp/memory.sqlite"),
            config_path: PathBuf::from("/tmp/config.toml"),
            harnesses: Harnesses {
                chain: vec!["mystery".into()],
                personas: None,
                own_bins: None,
                instances: None,
                claude: ClaudeHarness {
                    bin: "claude".into(),
                    model: String::new(),
                    fallback_model: String::new(),
                },
                pi: PiHarness {
                    bin: "pi".into(),
                    ..Default::default()
                },
                codex: None,
            },
            channels: serde_json::Value::Null,
            telegram_streaming: None,
            prompt_cache: None,
            tick: None,
            chattiness: None,
            update_channel: None,
            vault_agent_env: None,
            embeddings: serde_json::json!({
                "provider": "gemini",
                "gemini": { "model": "gemini-embedding-001", "dims": 1536 }
            }),
            retrieval: None,
            durable_facts: None,
            voice: serde_json::Value::Null,
            jev: None,
            p2p: None,
        }
    }

    fn config_with_embeddings(embeddings: Value) -> Config {
        Config {
            embeddings,
            ..base_config()
        }
    }

    fn gemini_update(model: Option<&str>, dims: Option<u64>) -> EmbeddingConfigUpdate {
        EmbeddingConfigUpdate::Gemini {
            api_key: None,
            model: model.map(str::to_string),
            dims,
        }
    }

    fn openai_update(
        model: &str,
        dims: Option<u64>,
        doc_prefix: Option<&str>,
    ) -> EmbeddingConfigUpdate {
        EmbeddingConfigUpdate::OpenAiCompatible(OpenAiCompatibleConfigUpdate {
            base_url: "https://api.example/v1".into(),
            model: model.into(),
            api_key: None,
            dims,
            query_prefix: Some("q:".into()),
            document_prefix: doc_prefix.map(str::to_string),
            max_chunk_chars: None,
        })
    }

    // ── embedding space + consequence ────────────────────────────────────

    #[test]
    fn a_space_change_tracks_provider_model_dims_and_document_prefix() {
        let cfg = base_config();
        // Same model/dims (an api-key-only edit) is not a space change.
        assert!(!embedding_space_changes(&cfg, &gemini_update(None, None)));
        assert!(!embedding_space_changes(
            &cfg,
            &gemini_update(Some("gemini-embedding-001"), Some(1536))
        ));
        // A different model or dimension invalidates every vector.
        assert!(embedding_space_changes(
            &cfg,
            &gemini_update(Some("gemini-embedding-002"), None)
        ));
        assert!(embedding_space_changes(
            &cfg,
            &gemini_update(Some("gemini-embedding-001"), Some(768))
        ));
        // Switching provider is a space change.
        assert!(embedding_space_changes(
            &cfg,
            &openai_update("text-embedding-3-small", Some(1536), None)
        ));
        // Turning embeddings off is a space change only when a space exists.
        assert!(embedding_space_changes(&cfg, &EmbeddingConfigUpdate::None));
        let none_cfg = config_with_embeddings(serde_json::json!({ "provider": "none" }));
        assert!(!embedding_space_changes(
            &none_cfg,
            &EmbeddingConfigUpdate::None
        ));
        // Turning them on from none is a change.
        assert!(embedding_space_changes(
            &none_cfg,
            &gemini_update(None, None)
        ));
    }

    #[test]
    fn the_openai_space_compares_the_document_prefix_but_not_the_query_prefix() {
        let cfg = config_with_embeddings(serde_json::json!({
            "provider": "openai-compatible",
            "openaiCompatible": { "model": "m1", "dims": 8, "documentPrefix": "doc:" }
        }));
        // An undefined documentPrefix leaves the space alone.
        assert!(!embedding_space_changes(
            &cfg,
            &openai_update("m1", Some(8), None)
        ));
        assert!(!embedding_space_changes(
            &cfg,
            &openai_update("m1", Some(8), Some("doc:"))
        ));
        // A changed document prefix is a new space.
        assert!(embedding_space_changes(
            &cfg,
            &openai_update("m1", Some(8), Some("v2:"))
        ));
        // Model and dims changes count too; an empty model/dims=0 does not.
        assert!(embedding_space_changes(
            &cfg,
            &openai_update("m2", None, None)
        ));
        assert!(embedding_space_changes(
            &cfg,
            &openai_update("", Some(16), None)
        ));
        assert!(!embedding_space_changes(
            &cfg,
            &openai_update("", Some(0), None)
        ));
    }

    #[test]
    fn describe_embedding_change_states_the_consequence_before_running() {
        let cfg = base_config();
        let unchanged = describe_embedding_change(
            &cfg,
            &EmbeddingChange {
                next: gemini_update(None, None),
                indexed_chunks: Some(12_904),
            },
        );
        assert_eq!(unchanged.summary, "writes the setting; no re-embed needed");
        assert!(!unchanged.long_running && !unchanged.restarts);

        let off = describe_embedding_change(
            &cfg,
            &EmbeddingChange {
                next: EmbeddingConfigUpdate::None,
                indexed_chunks: Some(12_904),
            },
        );
        assert_eq!(
            off.summary,
            "turns embeddings off; vectors are kept, not deleted"
        );
        assert!(!off.long_running);

        let changed = describe_embedding_change(
            &cfg,
            &EmbeddingChange {
                next: gemini_update(None, Some(768)),
                indexed_chunks: Some(12_904),
            },
        );
        assert_eq!(changed.summary, "re-embeds 12,904 chunks");
        assert!(changed.long_running && !changed.restarts);
        assert!(changed.detail.contains("space-scoped"));

        let unknown_count = describe_embedding_change(
            &cfg,
            &EmbeddingChange {
                next: gemini_update(None, Some(768)),
                indexed_chunks: None,
            },
        );
        assert_eq!(unknown_count.summary, "re-embeds the whole index");
        let zero_count = describe_embedding_change(
            &cfg,
            &EmbeddingChange {
                next: gemini_update(None, Some(768)),
                indexed_chunks: Some(0),
            },
        );
        assert_eq!(zero_count.summary, "re-embeds the whole index");
    }

    #[test]
    fn the_other_descriptions_match_typescript() {
        let voice = describe_voice_change(&VoiceConfig {
            key_env: None,
            tts: None,
            stt: None,
            provider: VoiceProvider::None,
            elevenlabs: None,
            openai_compatible: None,
            azure_edge: None,
            stt_timeout_ms: None,
        });
        assert_eq!(
            voice.summary,
            "validates the key, then restarts the voice listener"
        );
        assert!(!voice.long_running && voice.restarts);

        let update = DecisionModelConfigUpdate {
            provider: "typesafe".into(),
            stated_provider: None,
            model: None,
            base_url: None,
            key_env: "TYPESAFE_API_KEY".into(),
            api_key: None,
            judge: ConsumerUpdate { enabled: true },
            router: ConsumerUpdate { enabled: false },
        };
        let dm = describe_decision_model_change(&update);
        assert_eq!(
            dm.summary,
            "points the threat judge at the decision model (TypeSafe Jev), then restarts the daemon"
        );
        assert!(dm
            .detail
            .contains("the existing TYPESAFE_API_KEY is reused"));
        let both = describe_decision_model_change(&DecisionModelConfigUpdate {
            api_key: Some("sk-new".into()),
            judge: ConsumerUpdate { enabled: true },
            router: ConsumerUpdate { enabled: true },
            ..update.clone()
        });
        assert!(both
            .summary
            .contains("the threat judge and the brain-swap router"));
        assert!(both
            .detail
            .contains("stored in the vault as TYPESAFE_API_KEY"));
        let none = describe_decision_model_change(&DecisionModelConfigUpdate {
            judge: ConsumerUpdate { enabled: false },
            router: ConsumerUpdate { enabled: false },
            ..update
        });
        assert!(none
            .summary
            .contains("nothing — the decision model stays disabled"));

        let on = describe_autostart_change("kai", true);
        assert_eq!(on.summary, "kai starts with the daemon");
        assert!(on.restarts);
        let off = describe_autostart_change("kai", false);
        assert_eq!(off.summary, "kai no longer starts at boot");

        let preview = describe_update_channel_change("preview");
        assert_eq!(
            preview.summary,
            "this host follows the preview release ring"
        );
        assert!(preview.detail.contains("every Preview release"));
        assert!(!preview.restarts);
        let stable = describe_update_channel_change("stable");
        assert!(stable
            .detail
            .contains("only moves when a preview build is promoted"));

        let removed = describe_persona_removal("kai", true);
        assert!(removed.summary.contains("moves to personas-archive/"));
        assert!(removed.detail.contains("its autostart entry is dropped,"));
        let not_auto = describe_persona_removal("kai", false);
        assert!(not_auto
            .detail
            .contains("starts clean, and the daemon restarts"));
        assert!(not_auto.detail.contains("pi-native/personas/kai"));

        let swap = describe_default_persona_change("phantom", "kai");
        assert_eq!(
            swap.summary,
            "kai takes over /update and /restart from phantom"
        );
        assert!(swap.restarts);
    }

    // ── a scripted host ──────────────────────────────────────────────────

    struct FakeDeps {
        calls: Vec<String>,
        agent: Option<String>,
        embed_write: Result<(), String>,
        reembed_code: i32,
        voice_result: Result<(), String>,
        decision_result: Result<(), String>,
        autostart_write: Result<Vec<String>, String>,
        mode_write: Result<(), String>,
        sync_personas: Vec<Vec<String>>,
        channel_write: Result<(), String>,
        archive: Result<String, String>,
        native_remove: Result<(), String>,
        state: State,
        state_load_err: Option<String>,
        state_save_err: Option<String>,
        set_secret: Option<SetSecretResult>,
        unset_secret: Option<SetSecretResult>,
        restart: Option<ServiceControlResult>,
    }

    impl FakeDeps {
        fn new() -> Self {
            Self {
                calls: Vec::new(),
                agent: None,
                embed_write: Ok(()),
                reembed_code: 0,
                voice_result: Ok(()),
                decision_result: Ok(()),
                autostart_write: Ok(Vec::new()),
                mode_write: Ok(()),
                sync_personas: Vec::new(),
                channel_write: Ok(()),
                archive: Ok(String::new()),
                native_remove: Ok(()),
                state: State::default(),
                state_load_err: None,
                state_save_err: None,
                set_secret: None,
                unset_secret: None,
                restart: None,
            }
        }
        fn restarts_ok(&mut self) {
            self.restart = Some(ServiceControlResult {
                ok: true,
                stderr: None,
            });
        }
        fn restarts_fail(&mut self, stderr: Option<&str>) {
            self.restart = Some(ServiceControlResult {
                ok: false,
                stderr: stderr.map(str::to_string),
            });
        }
        fn take_restart(&mut self) -> ServiceControlResult {
            self.restart.take().unwrap_or(ServiceControlResult {
                ok: true,
                stderr: None,
            })
        }
    }

    struct NullWrite;
    impl Write for NullWrite {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn secret_result(ok: bool, error: Option<&str>) -> SetSecretResult {
        SetSecretResult {
            ok,
            persona: Some("phantom".into()),
            error: error.map(str::to_string),
        }
    }

    impl ActionDeps for FakeDeps {
        fn agent_persona(&mut self) -> Option<String> {
            self.agent.clone()
        }
        fn apply_embedding_config(
            &mut self,
            _c: &Config,
            persona: &str,
            _u: &EmbeddingConfigUpdate,
        ) -> Result<(), String> {
            self.calls.push(format!("apply_embedding_config:{persona}"));
            self.embed_write.clone()
        }
        fn run_reembed(
            &mut self,
            persona: &str,
            _p: Option<&mut dyn FnMut(&EmbedProgress)>,
            _o: &mut dyn Write,
            _e: &mut dyn Write,
        ) -> i32 {
            self.calls.push(format!("run_reembed:{persona}"));
            self.reembed_code
        }
        fn apply_voice_config(
            &mut self,
            _c: &Config,
            persona: &str,
            _v: &VoiceConfig,
            api_key: Option<&str>,
        ) -> Result<(), String> {
            self.calls
                .push(format!("apply_voice:{persona}:{}", api_key.unwrap_or("-")));
            self.voice_result.clone()
        }
        fn apply_decision_model_config(
            &mut self,
            _c: &Config,
            persona: &str,
            _u: &DecisionModelConfigUpdate,
        ) -> Result<(), String> {
            self.calls.push(format!("apply_decision_model:{persona}"));
            self.decision_result.clone()
        }
        fn write_autostart_personas(
            &mut self,
            config: &mut Config,
            picked: &[String],
        ) -> Result<Vec<String>, String> {
            self.calls
                .push(format!("autostart_personas:{}", picked.join(",")));
            match &self.autostart_write {
                Ok(list) => {
                    config.autostart_personas = Some(list.clone());
                    Ok(list.clone())
                }
                Err(e) => Err(e.clone()),
            }
        }
        fn write_autostart_mode(
            &mut self,
            _config: &mut Config,
            persona: &str,
            mode: Option<&str>,
        ) -> Result<(), String> {
            self.calls
                .push(format!("autostart_mode:{persona}:{}", mode.unwrap_or("-")));
            self.mode_write.clone()
        }
        fn sync_heartbeat_instances(&mut self, personas: &[String]) {
            self.calls.push("sync_heartbeat".into());
            self.sync_personas.push(personas.to_vec());
        }
        fn write_update_channel(
            &mut self,
            config: &mut Config,
            channel: &str,
        ) -> Result<(), String> {
            self.calls.push(format!("update_channel:{channel}"));
            match &self.channel_write {
                Ok(()) => {
                    config.update_channel = Some(channel.to_string());
                    Ok(())
                }
                Err(e) => Err(e.clone()),
            }
        }
        fn archive_persona(&mut self, _dir: &Path, persona: &str) -> Result<String, String> {
            self.calls.push(format!("archive:{persona}"));
            self.archive.clone()
        }
        fn remove_native_agent_dir(&mut self, persona: &str) -> Result<(), String> {
            self.calls
                .push(format!("remove_native_agent_dir:{persona}"));
            self.native_remove.clone()
        }
        fn load_state(&mut self) -> Result<State, String> {
            self.calls.push("load_state".into());
            match &self.state_load_err {
                Some(e) => Err(e.clone()),
                None => Ok(self.state.clone()),
            }
        }
        fn save_state(&mut self, state: &State) -> Result<(), String> {
            self.calls.push(format!(
                "save_state:{}",
                state.default_persona.as_deref().unwrap_or("-")
            ));
            match &self.state_save_err {
                Some(e) => Err(e.clone()),
                None => {
                    self.state = state.clone();
                    Ok(())
                }
            }
        }
        fn set_secret(
            &mut self,
            _c: &Config,
            name: &str,
            value: &str,
            persona: &str,
        ) -> SetSecretResult {
            self.calls
                .push(format!("set_secret:{persona}:{name}:{value}"));
            self.set_secret
                .clone()
                .unwrap_or_else(|| secret_result(true, None))
        }
        fn unset_secret(&mut self, _c: &Config, name: &str, persona: &str) -> SetSecretResult {
            self.calls.push(format!("unset_secret:{persona}:{name}"));
            self.unset_secret
                .clone()
                .unwrap_or_else(|| secret_result(true, None))
        }
        fn restart_service(&mut self) -> ServiceControlResult {
            self.calls.push("restart".into());
            self.take_restart()
        }
    }

    // ── applyEmbedding ───────────────────────────────────────────────────

    #[test]
    fn an_unchanged_space_writes_the_setting_and_skips_the_reembed() {
        let cfg = base_config();
        let change = EmbeddingChange {
            next: gemini_update(None, None),
            indexed_chunks: Some(10),
        };
        let mut deps = FakeDeps::new();
        let mut out = NullWrite;
        let mut err = NullWrite;
        let r = apply_embedding(
            ApplyEmbeddingInput {
                config: &cfg,
                persona: "kai",
                change: &change,
                on_progress: None,
                out: &mut out,
                err: &mut err,
            },
            &mut deps,
        );
        assert_eq!(
            r,
            ApplyEmbeddingResult {
                ok: true,
                reembedded: false,
                error: None
            }
        );
        assert_eq!(deps.calls, ["apply_embedding_config:kai"]);
    }

    #[test]
    fn a_changed_space_reembeds_after_the_write_and_reports_the_exit_code() {
        let cfg = base_config();
        let change = EmbeddingChange {
            next: gemini_update(None, Some(768)),
            indexed_chunks: Some(10),
        };
        let mut deps = FakeDeps::new();
        let mut out = NullWrite;
        let mut err = NullWrite;
        let r = apply_embedding(
            ApplyEmbeddingInput {
                config: &cfg,
                persona: "kai",
                change: &change,
                on_progress: None,
                out: &mut out,
                err: &mut err,
            },
            &mut deps,
        );
        assert_eq!(
            r,
            ApplyEmbeddingResult {
                ok: true,
                reembedded: true,
                error: None
            }
        );
        assert_eq!(
            deps.calls,
            ["apply_embedding_config:kai", "run_reembed:kai"]
        );

        deps.calls.clear();
        deps.reembed_code = 3;
        let r = apply_embedding(
            ApplyEmbeddingInput {
                config: &cfg,
                persona: "kai",
                change: &change,
                on_progress: None,
                out: &mut out,
                err: &mut err,
            },
            &mut deps,
        );
        assert_eq!(
            r,
            ApplyEmbeddingResult {
                ok: false,
                reembedded: true,
                error: Some("re-embed exited 3; recall is still on lexical".into())
            }
        );
    }

    #[test]
    fn turning_embeddings_off_never_reembeds_and_a_write_error_is_reported() {
        let cfg = base_config();
        let change = EmbeddingChange {
            next: EmbeddingConfigUpdate::None,
            indexed_chunks: None,
        };
        let mut deps = FakeDeps::new();
        let mut out = NullWrite;
        let mut err = NullWrite;
        let r = apply_embedding(
            ApplyEmbeddingInput {
                config: &cfg,
                persona: "kai",
                change: &change,
                on_progress: None,
                out: &mut out,
                err: &mut err,
            },
            &mut deps,
        );
        assert!(r.ok && !r.reembedded);
        assert_eq!(deps.calls, ["apply_embedding_config:kai"]);

        deps.calls.clear();
        deps.embed_write = Err("vault refused".into());
        let r = apply_embedding(
            ApplyEmbeddingInput {
                config: &cfg,
                persona: "kai",
                change: &change,
                on_progress: None,
                out: &mut out,
                err: &mut err,
            },
            &mut deps,
        );
        assert_eq!(
            r,
            ApplyEmbeddingResult {
                ok: false,
                reembedded: false,
                error: Some("vault refused".into())
            }
        );
    }

    // ── voice / decision model ───────────────────────────────────────────

    fn voice() -> VoiceConfig {
        VoiceConfig {
            key_env: None,
            tts: None,
            stt: None,
            provider: VoiceProvider::ElevenLabs,
            elevenlabs: None,
            openai_compatible: None,
            azure_edge: None,
            stt_timeout_ms: None,
        }
    }

    #[test]
    fn voice_writes_then_restarts_and_a_failed_validation_never_restarts() {
        let cfg = base_config();
        let mut deps = FakeDeps::new();
        deps.restarts_ok();
        assert_eq!(
            apply_voice(&cfg, "kai", &voice(), Some("key"), &mut deps),
            ApplyOutcome::ok()
        );
        assert_eq!(deps.calls, ["apply_voice:kai:key", "restart"]);

        deps.calls.clear();
        deps.voice_result = Err("key rejected".into());
        assert_eq!(
            apply_voice(&cfg, "kai", &voice(), Some("bad"), &mut deps),
            ApplyOutcome::failed("key rejected")
        );
        assert_eq!(deps.calls, ["apply_voice:kai:bad"], "no restart");

        deps.calls.clear();
        deps.voice_result = Ok(());
        deps.restarts_fail(None);
        assert_eq!(
            apply_voice(&cfg, "kai", &voice(), None, &mut deps),
            ApplyOutcome::failed("restart failed")
        );
        deps.restarts_fail(Some("systemctl said no"));
        assert_eq!(
            apply_voice(&cfg, "kai", &voice(), None, &mut deps),
            ApplyOutcome::failed("systemctl said no")
        );
    }

    fn dm_update() -> DecisionModelConfigUpdate {
        DecisionModelConfigUpdate {
            provider: "typesafe".into(),
            stated_provider: None,
            model: None,
            base_url: None,
            key_env: "TYPESAFE_API_KEY".into(),
            api_key: None,
            judge: ConsumerUpdate { enabled: true },
            router: ConsumerUpdate { enabled: false },
        }
    }

    #[test]
    fn decision_model_writes_through_the_cli_path_and_never_restarts() {
        let cfg = base_config();
        let mut deps = FakeDeps::new();
        assert_eq!(
            apply_decision_model(&cfg, "kai", &dm_update(), &mut deps),
            ApplyOutcome::ok()
        );
        assert_eq!(deps.calls, ["apply_decision_model:kai"]);

        deps.calls.clear();
        deps.decision_result = Err("bad provider".into());
        assert_eq!(
            apply_decision_model(&cfg, "kai", &dm_update(), &mut deps),
            ApplyOutcome::failed("bad provider")
        );
        assert_eq!(deps.calls, ["apply_decision_model:kai"]);
    }

    // ── autostart ────────────────────────────────────────────────────────

    #[test]
    fn autostart_boot_adds_the_persona_and_writes_the_boot_mode_then_restarts() {
        let mut cfg = base_config();
        let mut deps = FakeDeps::new();
        deps.autostart_write = Ok(vec!["phantom".into(), "kai".into(), "robbie".into()]);
        let r = apply_autostart_choice(&mut cfg, "robbie", AutostartChoice::Boot, &mut deps);
        assert!(r.ok);
        assert_eq!(r.list, ["phantom", "kai", "robbie"]);
        assert_eq!(
            deps.calls,
            [
                "autostart_personas:phantom,kai,robbie",
                "sync_heartbeat",
                "restart",
                "autostart_mode:robbie:boot"
            ]
        );
        // Served personas cover the default plus the autostart list.
        assert_eq!(deps.sync_personas, [vec!["phantom", "kai", "robbie"]]);
    }

    #[test]
    fn autostart_login_and_off_remove_the_mode_record() {
        let mut cfg = base_config();
        let mut deps = FakeDeps::new();
        deps.autostart_write = Ok(vec!["phantom".into(), "kai".into()]);
        let r = apply_autostart_choice(&mut cfg, "kai", AutostartChoice::Login, &mut deps);
        assert!(r.ok);
        assert_eq!(
            deps.calls,
            [
                "autostart_personas:phantom,kai",
                "sync_heartbeat",
                "restart",
                "autostart_mode:kai:-"
            ]
        );

        deps.calls.clear();
        deps.autostart_write = Ok(vec!["phantom".into()]);
        let r = apply_autostart_choice(&mut cfg, "kai", AutostartChoice::Off, &mut deps);
        assert!(r.ok);
        assert_eq!(r.list, ["phantom"]);
        assert_eq!(deps.calls[0], "autostart_personas:phantom");
        assert_eq!(deps.calls.last().unwrap(), "autostart_mode:kai:-");
    }

    #[test]
    fn autostart_reports_a_failed_restart_with_the_new_list() {
        let mut cfg = base_config();
        let mut deps = FakeDeps::new();
        deps.autostart_write = Ok(vec!["phantom".into()]);
        deps.restarts_fail(Some("no service"));
        let r = apply_autostart_choice(&mut cfg, "kai", AutostartChoice::Off, &mut deps);
        assert_eq!(
            r,
            ApplyAutostartResult {
                ok: false,
                list: vec!["phantom".into()],
                error: Some("no service".into())
            }
        );
    }

    // ── update channel / personas / secrets ─────────────────────────────

    #[test]
    fn update_channel_is_refused_for_a_persona_agent_and_otherwise_written() {
        let mut cfg = base_config();
        let mut deps = FakeDeps::new();
        deps.agent = Some("kai".into());
        let r = apply_update_channel(&mut cfg, "preview", &mut deps);
        assert_eq!(
            r,
            ApplyOutcome::failed(
                "refusing to set update_channel to 'preview': running as persona 'kai' (PHANTOMBOT_PERSONA)."
            )
        );
        assert!(deps.calls.is_empty());

        deps.agent = None;
        assert_eq!(
            apply_update_channel(&mut cfg, "preview", &mut deps),
            ApplyOutcome::ok()
        );
        assert_eq!(deps.calls, ["update_channel:preview"]);
        assert_eq!(cfg.update_channel.as_deref(), Some("preview"));

        deps.channel_write = Err("read-only".into());
        assert_eq!(
            apply_update_channel(&mut cfg, "stable", &mut deps),
            ApplyOutcome::failed("read-only")
        );
    }

    #[test]
    fn removing_a_persona_refuses_the_default_and_an_agent_context() {
        let mut cfg = base_config();
        let mut deps = FakeDeps::new();
        assert_eq!(
            apply_remove_persona(&mut cfg, "phantom", &mut deps),
            ApplyRemovePersonaResult::failed(
                "'phantom' is the default persona — make another phantom the default before removing it."
            )
        );
        deps.agent = Some("phantom".into());
        assert_eq!(
            apply_remove_persona(&mut cfg, "kai", &mut deps),
            ApplyRemovePersonaResult::failed(
                "refusing to remove persona 'kai': running as persona 'phantom' (PHANTOMBOT_PERSONA)."
            )
        );
        assert!(deps.calls.is_empty(), "a refusal touches nothing");
    }

    #[test]
    fn removing_a_persona_drops_the_roster_archives_prunes_and_restarts_in_order() {
        let mut cfg = base_config();
        cfg.autostart_modes = Some(std::collections::BTreeMap::from([(
            "kai".to_string(),
            "boot".to_string(),
        )]));
        let mut deps = FakeDeps::new();
        deps.autostart_write = Ok(vec!["phantom".into()]);
        deps.archive = Ok("kai-2026-12-23T15-00-00-000Z".into());
        deps.restarts_ok();
        let r = apply_remove_persona(&mut cfg, "kai", &mut deps);
        assert_eq!(
            r,
            ApplyRemovePersonaResult {
                ok: true,
                archive: Some("kai-2026-12-23T15-00-00-000Z".into()),
                error: None
            }
        );
        assert_eq!(
            deps.calls,
            [
                "autostart_personas:phantom",
                "sync_heartbeat",
                "autostart_mode:kai:-",
                "archive:kai",
                "remove_native_agent_dir:kai",
                "restart"
            ]
        );

        // A restart failure after the archive is reported without the archive.
        deps.calls.clear();
        deps.restarts_fail(None);
        let r = apply_remove_persona(&mut cfg, "kai", &mut deps);
        assert_eq!(
            r,
            ApplyRemovePersonaResult {
                ok: false,
                archive: None,
                error: Some("restart failed".into())
            }
        );

        // A failed archive stops before the restart.
        deps.calls.clear();
        deps.archive = Err("persona 'kai' does not exist at /p/kai".into());
        let r = apply_remove_persona(&mut cfg, "kai", &mut deps);
        assert_eq!(
            r,
            ApplyRemovePersonaResult {
                ok: false,
                archive: None,
                error: Some("persona 'kai' does not exist at /p/kai".into())
            }
        );
        assert!(!deps.calls.iter().any(|c| c == "restart"));
    }

    #[test]
    fn the_native_agent_dir_prune_failure_is_logged_and_never_fails_the_removal() {
        let mut cfg = base_config();
        let mut deps = FakeDeps::new();
        deps.autostart_write = Ok(vec!["phantom".into()]);
        deps.archive = Ok("kai-2026-12-23T15-00-00-000Z".into());
        deps.native_remove = Err("permission denied".into());
        deps.restarts_ok();
        let r = apply_remove_persona(&mut cfg, "kai", &mut deps);
        assert!(r.ok);
        assert!(deps.calls.contains(&"restart".to_string()));
    }

    #[test]
    fn removing_a_persona_with_no_roster_entry_only_archives_and_restarts() {
        let mut cfg = base_config();
        cfg.autostart_personas = Some(vec!["phantom".into()]);
        let mut deps = FakeDeps::new();
        deps.archive = Ok("kai-2026-12-23T15-00-00-000Z".into());
        deps.restarts_ok();
        let r = apply_remove_persona(&mut cfg, "kai", &mut deps);
        assert!(r.ok);
        assert_eq!(
            deps.calls,
            ["archive:kai", "remove_native_agent_dir:kai", "restart"]
        );
    }

    #[test]
    fn default_persona_writes_state_not_config_and_restarts() {
        let mut cfg = base_config();
        let mut deps = FakeDeps::new();
        deps.restarts_ok();
        assert_eq!(
            apply_default_persona(&mut cfg, "kai", &mut deps),
            ApplyOutcome::ok()
        );
        assert_eq!(deps.calls, ["load_state", "save_state:kai", "restart"]);
        assert_eq!(cfg.default_persona, "kai");
        assert_eq!(deps.state.default_persona.as_deref(), Some("kai"));
    }

    #[test]
    fn default_persona_is_a_noop_when_state_already_names_it() {
        let mut cfg = base_config();
        let mut deps = FakeDeps::new();
        deps.state.default_persona = Some("kai".into());
        assert_eq!(
            apply_default_persona(&mut cfg, "kai", &mut deps),
            ApplyOutcome::ok()
        );
        assert_eq!(deps.calls, ["load_state"], "no save and no restart");
        assert_eq!(cfg.default_persona, "phantom");
    }

    #[test]
    fn default_persona_falls_back_to_the_config_layer_default_and_refuses_an_agent() {
        let mut cfg = base_config();
        let mut deps = FakeDeps::new();
        assert_eq!(
            apply_default_persona(&mut cfg, "phantom", &mut deps),
            ApplyOutcome::ok()
        );
        assert_eq!(deps.calls, ["load_state"]);

        deps.calls.clear();
        deps.agent = Some("kai".into());
        assert_eq!(
            apply_default_persona(&mut cfg, "robbie", &mut deps),
            ApplyOutcome::failed(
                "refusing to switch default_persona to 'robbie': running as persona 'kai' (PHANTOMBOT_PERSONA)."
            )
        );
        assert!(deps.calls.is_empty());

        deps.agent = None;
        deps.restarts_fail(Some("no service"));
        assert_eq!(
            apply_default_persona(&mut cfg, "kai", &mut deps),
            ApplyOutcome::failed("no service")
        );
        assert_eq!(deps.calls, ["load_state", "save_state:kai", "restart"]);
    }

    #[test]
    fn secrets_go_through_the_vault_and_report_refusals() {
        let cfg = base_config();
        let mut deps = FakeDeps::new();
        assert_eq!(
            set_secret(&cfg, "kai", "API_KEY", "sk-1", &mut deps),
            ApplyOutcome::ok()
        );
        assert_eq!(
            unset_secret(&cfg, "kai", "API_KEY", &mut deps),
            ApplyOutcome::ok()
        );
        assert_eq!(
            deps.calls,
            ["set_secret:kai:API_KEY:sk-1", "unset_secret:kai:API_KEY"]
        );

        deps.set_secret = Some(secret_result(false, Some("vault locked")));
        assert_eq!(
            set_secret(&cfg, "kai", "API_KEY", "sk-1", &mut deps),
            ApplyOutcome::failed("vault locked")
        );
        deps.unset_secret = Some(secret_result(false, Some("boom")));
        assert_eq!(
            unset_secret(&cfg, "kai", "API_KEY", &mut deps),
            ApplyOutcome::failed("boom")
        );
    }

    // ── the live embeddings conversion ───────────────────────────────────

    #[test]
    fn the_loaded_embeddings_block_converts_to_the_memory_config_shape() {
        let cfg = base_config();
        match MemoryEmbeddings::of(&cfg) {
            MemoryEmbeddings::Gemini { model, dims, .. } => {
                assert_eq!(model, "gemini-embedding-001");
                assert_eq!(dims, 1536);
            }
            other => panic!("expected gemini, got {other:?}"),
        }
        let cfg = config_with_embeddings(serde_json::json!({
            "provider": "openai-compatible",
            "openaiCompatible": {
                "baseUrl": "https://api.example/v1",
                "model": "m1",
                "apiKey": "sk-x",
                "dims": 8,
                "queryPrefix": "q:",
                "documentPrefix": "d:",
                "maxChunkChars": 5000
            }
        }));
        match MemoryEmbeddings::of(&cfg) {
            MemoryEmbeddings::OpenAi {
                base_url,
                model,
                api_key,
                dims,
                query_prefix,
                document_prefix,
                max_chunk_chars,
            } => {
                assert_eq!(base_url, "https://api.example/v1");
                assert_eq!(model, "m1");
                assert_eq!(api_key, "sk-x");
                assert_eq!(dims, 8);
                assert_eq!(query_prefix, "q:");
                assert_eq!(document_prefix, "d:");
                assert_eq!(max_chunk_chars, Some(5000));
            }
            other => panic!("expected openai-compatible, got {other:?}"),
        }
        let none = config_with_embeddings(serde_json::json!({ "provider": "none" }));
        assert_eq!(MemoryEmbeddings::of(&none), MemoryEmbeddings::None);
    }

    #[test]
    fn the_reembed_line_renders_like_the_cli_summary() {
        // The live runner prints the same summary line the CLI does; guard the
        // shared helper is the one in use by checking one shape here.
        let notes = EmbedJobResult {
            total_files: 2,
            total_chunks: 4,
            embedded_chunks: 4,
            ..Default::default()
        };
        let turns = crate::memory::embed_job::TurnEmbedJobResult {
            total_turns: 1,
            embedded: 1,
            ..Default::default()
        };
        assert_eq!(
            reembed_line(&notes, &turns, 0).trim_end(),
            "re-embedded 4/4 note chunks across 2 files and 1/1 turns"
        );
        assert_eq!(human_count(Some(12_904)), "12,904");
    }

    #[test]
    fn live_run_reembed_reads_the_personas_own_embeddings_config() {
        use crate::engine_scope::{run_in_engine_scope, EngineScope};

        // Two phantoms on one host: the default one has no embeddings, `kai`
        // has its own block. Re-embedding kai must read KAI's layer — a
        // stray `load(None)` read the host/default config and failed with
        // `embeddings provider is "none"` for a phantom that has one.
        let _env = crate::paths::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cleared: Vec<(String, String)> = std::env::vars()
            .filter(|(name, _)| {
                name.starts_with("PHANTOMBOT_")
                    && (name.contains("EMBED")
                        || name.contains("OPENAI_COMPATIBLE")
                        || name.contains("GEMINI"))
            })
            .collect();
        for (name, _) in &cleared {
            std::env::remove_var(name);
        }
        let dir = tempfile::tempdir().unwrap();
        let at = |d: &str| dir.path().join(d);
        let config_home = at("config");
        let data_home = at("data");
        let state_home = at("state");
        let host_config = config_home.join("phantombot").join("config.toml");
        std::fs::create_dir_all(host_config.parent().unwrap()).unwrap();
        std::fs::write(&host_config, "default_persona = \"phantom\"\n").unwrap();
        let kai_dir = data_home.join("phantombot").join("personas").join("kai");
        std::fs::create_dir_all(&kai_dir).unwrap();
        // The default phantom has no embeddings block: re-embedding it must
        // still fail with the provider message (the negative half of the
        // check above — the loader never reads another layer's config).
        std::fs::create_dir_all(
            data_home
                .join("phantombot")
                .join("personas")
                .join("phantom"),
        )
        .unwrap();
        std::fs::write(
            kai_dir.join("config.toml"),
            "[embeddings]\nprovider = \"openai-compatible\"\n\n\
             [embeddings.openai_compatible]\n\
             base_url = \"http://127.0.0.1:1/v1\"\nmodel = \"m\"\ndims = 8\n",
        )
        .unwrap();
        let scope = EngineScope {
            config_home: config_home.display().to_string(),
            data_home: data_home.display().to_string(),
            state_home: state_home.display().to_string(),
            ..Default::default()
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_in_engine_scope(scope, || {
                let mut out: Vec<u8> = Vec::new();
                let mut err: Vec<u8> = Vec::new();
                let code = LiveActionDeps.run_reembed("kai", None, &mut out, &mut err);
                let stdout = String::from_utf8_lossy(&out);
                let stderr = String::from_utf8_lossy(&err);
                assert_eq!(code, 0, "stderr: {stderr}");
                assert!(
                    stdout.contains("rebuilding derived vectors for 'kai'"),
                    "stdout: {stdout}"
                );
                assert!(
                    !stderr.contains("embeddings provider is \"none\""),
                    "stderr: {stderr}"
                );
                let mut out: Vec<u8> = Vec::new();
                let mut err: Vec<u8> = Vec::new();
                let code = LiveActionDeps.run_reembed("phantom", None, &mut out, &mut err);
                let stderr = String::from_utf8_lossy(&err);
                assert_eq!(code, 1, "stderr: {stderr}");
                assert!(
                    stderr.contains("embeddings provider is \"none\""),
                    "stderr: {stderr}"
                );
            })
        }));
        for (name, value) in cleared {
            std::env::set_var(name, value);
        }
        if let Err(payload) = result {
            std::panic::resume_unwind(payload);
        }
    }
}

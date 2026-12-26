//! The shared slash-command dispatcher (`src/channels/commands.ts`, R5).
//!
//! Also the canonical command table ([`TELEGRAM_BOT_COMMANDS`]) and the
//! `/help` reply derived from it; the TUI advertises its commands from this
//! same list ([`crate::tui::slash`]) so a command added once appears on every
//! surface.
//!
//! [`handle_slash_command`] sits BEFORE the LLM in the message loop: it catches
//! in-band control commands (`/start`, `/stop`, `/reset`, `/status`,
//! `/harness`, `/help`, …) and answers them in the channel layer so they keep
//! working even when the model is hung on a subprocess. It is the ONE place the
//! privilege gate lives: every surface (Telegram, PhantomChat, the ACP bridge,
//! the terminal) dispatches through it, so no surface can ship with the command
//! path open.
//!
//! The dispatcher mutates only what the caller passed in (memory store, harness
//! chain, the active turn's abort signal) and returns the reply text plus an
//! optional [`AfterSend`] action the caller runs strictly AFTER delivering the
//! reply (a restart that ran before the send would race it).

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use serde_json::Value;

use crate::channels::backlog::stop_note_text;
use crate::channels::phantomchat::one_shot::RelayOneShotSend;
use crate::config::harness_reconcile::{pi_engine_for, PiEngine};
use crate::config::persona_config::{set_in, update_config_toml};
use crate::config::pi_models::{list_pi_models, PiModel, PiModelsRunner, ProcessPiModelsRunner};
use crate::config::provider_model_catalog::{
    fetch_provider_models_with, LiveModelCatalogFetcher, ModelCatalogFetcher,
};
use crate::config::{ClaudeHarness, Config, Harnesses, PiHarness};
use crate::format::{format_elapsed_seconds, truncate_line};
use crate::js;
use crate::lifecycle_broadcast::{
    http_transport, impending_restart_message, pending_lifecycle_path, plan_lifecycle_broadcast,
    send_lifecycle_broadcast_bounded, write_pending_lifecycle, BoundedLifecycleBroadcastInput,
    LifecycleAccount, PendingLifecycle, PlanLifecycleBroadcastInput, TransportFactory,
    HEADS_UP_TIMEOUT_MS,
};
use crate::lifecycle_lock::{
    acquire_lifecycle_lock, lifecycle_busy_reply, LifecycleGuard, LifecycleLockResult,
};
use crate::log;
use crate::memory::api::{AppendTurn, Role, TurnStore};
use crate::model_command::{
    apply_model_request, format_model_show, parse_model_request, ModelApplyResult, ModelRequest,
};
use crate::services::lifecycle::ServiceControl;
use crate::services::platform::{default_service_control, self_restart, SelfRestartSeams};
use crate::tui::status::StatusProbeLines;
use crate::turn::chain::native_api_key_name_for;
use crate::turn::chattiness::{
    apply_chattiness_request, normalize_chattiness_request, ChattinessRequest,
};
use crate::turn::coder_swap::{
    apply_coder_swap_request, normalize_coder_swap_request, CoderSwapRequest,
};
use crate::turn::harness::{AbortSignal, Harness};
use crate::turn::orchestrator::DEFAULT_HISTORY_LIMIT;
use crate::update::notify::{
    invoke_restart, run_update_flow, RestartTrigger, RunUpdateFlowInput, UpdateFlowDeps,
    DEFAULT_UPDATE_CHANNEL,
};
use crate::version::VERSION;

/// One advertised slash command: the bare name (no leading slash) and its
/// menu description.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BotCommand {
    pub command: &'static str,
    pub description: &'static str,
}

/// The canonical list of slash commands phantombot actually implements.
///
/// Single source of truth for the `/help` reply text ([`help_text`]) and the
/// Telegram `setMyCommands` registration at channel startup, which OVERWRITES
/// whatever is in the bot's command menu. Keep descriptions short: Telegram
/// renders them inline in the menu and caps them at 256 chars.
pub const TELEGRAM_BOT_COMMANDS: &[BotCommand] = &[
    BotCommand {
        command: "start",
        description: "Show this command list",
    },
    BotCommand {
        command: "stop",
        description: "Abort the current turn and drop anything queued behind it",
    },
    BotCommand {
        command: "reset",
        description: "Start a fresh context window here (history is kept and stays searchable)",
    },
    BotCommand {
        command: "status",
        description: "Show harness, uptime, context usage",
    },
    BotCommand {
        command: "harness",
        description: "List or switch the active harness",
    },
    BotCommand {
        command: "update",
        description: "Install the latest phantombot release (resign — macOS-only: re-sign the current binary in place, no update/restart)",
    },
    BotCommand {
        command: "restart",
        description: "Restart the phantombot service",
    },
    BotCommand {
        command: "coder",
        description: "Force the coding brain on for this chat (off | default to revert)",
    },
    BotCommand {
        command: "chattiness",
        description: "Show/hide progress bubbles here (on | off | <on|off> default)",
    },
    BotCommand {
        command: "model",
        description: "Show or switch the active harness model (list | <slug> | coding|image <slug> | clear)",
    },
    BotCommand {
        command: "help",
        description: "Show this command list",
    },
];

/// The shared `/help` reply text: `available commands:` followed by one
/// `/name — description` line per command.
pub fn help_text() -> String {
    let lines: Vec<String> = TELEGRAM_BOT_COMMANDS
        .iter()
        .map(|c| format!("/{} — {}", c.command, c.description))
        .collect();
    format!("available commands:\n{}", lines.join("\n"))
}

// ---------------------------------------------------------------------------
// The dispatcher (`handleSlashCommand`)
// ---------------------------------------------------------------------------

/// `ActiveTurnHandle`: a running turn's abort signal and progress note. The
/// channel adapter updates `last_progress_note` as chunks arrive so `/status`
/// can say whether a long turn is working or stuck.
#[derive(Clone)]
pub struct ActiveTurnHandle {
    pub signal: AbortSignal,
    /// `Date.now()` ms when the turn started.
    pub start_time: f64,
    pub last_progress_note: Option<String>,
}

impl ActiveTurnHandle {
    pub fn new(signal: AbortSignal, start_time: f64) -> Self {
        ActiveTurnHandle {
            signal,
            start_time,
            last_progress_note: None,
        }
    }
}

/// `gatherStatusProbes` seam: `(config, persona) -> probe lines`.
pub type StatusProbesGather<'a> = dyn FnMut(Option<&Config>, &str) -> StatusProbeLines + 'a;

/// `SlashCommandContext`: everything the dispatcher reads, plus the seams for
/// the side effects whose production wiring belongs to the caller (the
/// channel runner / R7 update host).
pub struct SlashCommandContext<'a> {
    /// For logging only (e.g. Telegram's stringified chat id).
    pub chat_id: String,
    pub persona: String,
    /// Is the sender an authenticated PRINCIPAL (the owner) on this surface?
    /// REQUIRED, never defaulted — slash commands control the process and
    /// destroy state, so a non-principal's `/…` line is plain text.
    pub principal_authenticated: bool,
    /// Channel-neutral conversation key, e.g. `telegram:42`.
    pub conversation: String,
    pub memory: &'a dyn TurnStore,
    /// The harness chain — mutated in place by `/harness` so the channel
    /// adapter (which holds the same list) sees the new primary next turn.
    pub harnesses: &'a mut Vec<Arc<dyn Harness>>,
    /// Wall-clock ms when the channel server started (for `/status` uptime).
    pub started_at: f64,
    /// Currently running turn for this chat, if any. `/stop` aborts it.
    pub active_turn: Option<&'a mut ActiveTurnHandle>,
    /// Full loaded config (`/update`, `/model`, `/chattiness` default).
    pub config: Option<&'a mut Config>,
    /// Every persona this daemon actually started — `/status` reports this
    /// verbatim (see `src/channels/commands.ts`).
    pub running_personas: Option<&'a [String]>,
    /// Authoritative persona -> channel account map for the lifecycle broadcast.
    pub lifecycle_accounts: Option<&'a [LifecycleAccount]>,
    /// ServiceControl override for `/restart` / `/model`; `None` uses the
    /// host's backend (`default_service_control`).
    pub service_control: Option<&'a mut dyn ServiceControl>,
    /// This bot's own @username (validates the `/cmd@BotName` suffix).
    pub bot_username: Option<&'a str>,
    /// Discard this conversation's pending backlog (`/stop`); returns the
    /// number of queued messages dropped.
    pub flush_backlog: Option<&'a mut dyn FnMut() -> u64>,
    /// Transport factory for the lifecycle heads-up (`createTransport`).
    /// Shared + `'static` so the bounded fan-out can run it on a worker thread.
    pub create_telegram_transport: Option<Arc<TransportFactory<'static>>>,
    /// Override for the "personas we warned" marker path (test seam).
    pub pending_lifecycle_path: Option<&'a Path>,
    /// This persona's PhantomChat `npub…`, shown on `/status`.
    pub phantomchat_npub: Option<&'a str>,
    /// Hosted inside another app's embedded engine: process-level commands
    /// (`/update`, `/restart`, `/model`) are refused.
    pub embedded: bool,
    /// `runUpdateFlow`'s backends (R7 notify seam) — `/update` needs them.
    pub update_deps: Option<&'a mut dyn UpdateFlowDeps>,
    /// `gatherStatusProbes(config, persona)` seam (`src/channels/statusProbes.ts`,
    /// not ported yet): production wires the live probes.
    pub status_probes: Option<&'a mut StatusProbesGather<'a>>,
    /// `listPiModels` runner seam (production: [`ProcessPiModelsRunner`]).
    pub pi_models_runner: Option<&'a mut dyn PiModelsRunner>,
    /// The native engine's model list seam (production:
    /// [`LiveModelCatalogFetcher`]).
    pub model_catalog: Option<&'a mut dyn ModelCatalogFetcher>,
    /// `selfRestart` seam (tests): `None` = the real platform restart.
    pub restart: Option<&'a mut dyn FnMut() -> Result<(), String>>,
}

/// What the channel layer sends back to the user. `after_send` runs strictly
/// AFTER the reply has been delivered so a restart cannot race the send.
pub struct SlashCommandResult {
    /// Reply text to send back. Always non-empty for a handled command.
    pub reply: String,
    pub after_send: Option<AfterSend>,
}

impl SlashCommandResult {
    fn reply(reply: impl Into<String>) -> Self {
        SlashCommandResult {
            reply: reply.into(),
            after_send: None,
        }
    }
}

/// The post-reply action a handled command asked for.
#[derive(Debug)]
pub enum AfterSend {
    /// `/restart` — announce to the sibling personas, then bounce the service.
    /// The guard is held until the action has run (a second lifecycle command
    /// landing between reply and restart must be refused, not raced).
    Restart { guard: Option<LifecycleGuard> },
    /// `/model <slug>` / `/model clear` — bounce the service (NOT a lifecycle
    /// command: no lock, no heads-up).
    ModelRestart,
    /// `/update` — announce, then fire the staged restart trigger.
    Update {
        trigger: RestartTrigger,
        guard: Option<LifecycleGuard>,
    },
}

/// Split on ECMAScript `\s+`, dropping empty tokens.
fn split_js_ws(s: &str) -> Vec<&str> {
    s.split(js::is_space).filter(|t| !t.is_empty()).collect()
}

/// JS `Number(s)` for the chat id we carry as a string: decimal / exponent /
/// Infinity forms parse; anything else (e.g. a PhantomChat hex conversation
/// id) is `NaN`, which the marker writes as `null` — the conversation key is
/// the authoritative router.
fn js_number(s: &str) -> f64 {
    let t = js::trim(s);
    if t.is_empty() {
        return 0.0;
    }
    let lower = t.to_ascii_lowercase();
    match lower.as_str() {
        "infinity" | "+infinity" => return f64::INFINITY,
        "-infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    lower.parse::<f64>().unwrap_or(f64::NAN)
}

/// `Number.prototype.toFixed(1)`.
fn to_fixed_1(x: f64) -> String {
    format!("{x:.1}")
}

/// `Number.prototype.toLocaleString()` for a non-negative integer as the Node
/// default locale (en-US) renders it: thousands separated by commas.
fn locale_number(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// `slashCommandTarget`: the `@BotName` target of a slash command head, if
/// any. `/status@kai foo` → `kai`; `/status foo` and `/status@` → `None`.
pub fn slash_command_target(text: &str) -> Option<String> {
    let trimmed = js::trim(text);
    let head = split_js_ws(trimmed).into_iter().next().unwrap_or("");
    let at = head.find('@')?;
    let target = &head[at + 1..];
    (!target.is_empty()).then(|| target.to_string())
}

/// Process-level commands an engine-hosted channel refuses.
const EMBEDDED_REFUSED: [&str; 3] = ["/update", "/restart", "/model"];

/// True when a `/model` argument would change the model (and restart).
fn is_model_mutation(arg: &str) -> bool {
    matches!(
        parse_model_request(arg),
        ModelRequest::Set { .. } | ModelRequest::Clear
    )
}

/// Parse + dispatch a slash command.
///
/// `Ok(None)` = not a command we own: caller falls through to the model (or,
/// for a non-principal, runs the line as plain screened text). `Ok(Some(r))` =
/// handled: send `r.reply`, then run [`run_after_send`] for `r.after_send`.
/// `Err` = the command failed (the caller logs and drops it, never running it
/// as a turn).
pub fn handle_slash_command(
    text: &str,
    ctx: &mut SlashCommandContext<'_>,
) -> Result<Option<SlashCommandResult>, String> {
    let trimmed = js::trim(text);
    if !trimmed.starts_with('/') {
        return Ok(None);
    }

    // Privilege gate — applied to EVERY surface that dispatches here.
    if !ctx.principal_authenticated {
        let head: String = split_js_ws(trimmed)
            .first()
            .map(|h| h.chars().take(32).collect())
            .unwrap_or_default();
        log::info(
            "slash: command from non-principal — treating as plain text",
            &[
                ("chatId", Value::String(ctx.chat_id.clone())),
                ("persona", Value::String(ctx.persona.clone())),
                ("command", Value::String(head)),
            ],
        );
        return Ok(None);
    }

    // `/cmd@BotName` addressed at a DIFFERENT bot isn't ours.
    if let Some(target) = slash_command_target(trimmed) {
        if let Some(bot) = ctx.bot_username {
            if target.to_lowercase() != bot.to_lowercase() {
                return Ok(None);
            }
        }
    }

    let parts = split_js_ws(trimmed);
    let head = parts.first().copied().unwrap_or("");
    let cmd = head.split('@').next().unwrap_or("").to_lowercase();
    let arg = js::trim(&parts.get(1..).unwrap_or(&[]).join(" ")).to_string();

    // `/model` alone, `/model list` and a malformed `/model …` are read-only;
    // only set/clear end in a restart, so only those are refused.
    if ctx.embedded
        && EMBEDDED_REFUSED.contains(&cmd.as_str())
        && (cmd != "/model" || is_model_mutation(&arg))
    {
        return Ok(Some(SlashCommandResult::reply(format!(
            "{cmd} isn't available in the app's built-in phantombot. Change settings in the app instead."
        ))));
    }

    match cmd.as_str() {
        "/stop" => Ok(Some(handle_stop(ctx)?)),
        "/reset" => Ok(Some(handle_reset(ctx)?)),
        "/status" => Ok(Some(handle_status(ctx)?)),
        "/harness" => Ok(Some(handle_harness(&arg, ctx))),
        // `/update resign` re-signs the current binary in place — no download,
        // reinstall or restart, so it takes no lifecycle lock and warns nobody.
        "/update" => {
            if arg.to_lowercase() == "resign" {
                Ok(Some(handle_update_resign(ctx)?))
            } else {
                run_lifecycle(ctx, "/update", handle_update)
            }
        }
        "/restart" => run_lifecycle(ctx, "/restart", |_ctx| Ok(handle_restart())),
        // Bare `/coder` forces on.
        "/coder" => {
            let value = if arg.is_empty() { "on" } else { arg.as_str() };
            Ok(Some(handle_coder_swap(value, ctx)?))
        }
        "/chattiness" => Ok(Some(handle_chattiness(&arg, ctx)?)),
        "/model" => Ok(Some(handle_model(&arg, ctx)?)),
        "/start" | "/help" => Ok(Some(SlashCommandResult::reply(help_text()))),
        _ => Ok(None),
    }
}

/// Lifecycle commands act on the PROCESS: single-flight via the lifecycle
/// lock, and a heads-up to every other persona before the process goes down.
fn run_lifecycle<F>(
    ctx: &mut SlashCommandContext<'_>,
    command: &str,
    run: F,
) -> Result<Option<SlashCommandResult>, String>
where
    F: FnOnce(&mut SlashCommandContext<'_>) -> Result<SlashCommandResult, String>,
{
    let guard = match acquire_lifecycle_lock(command, &ctx.persona) {
        LifecycleLockResult::Acquired(g) => g,
        LifecycleLockResult::Busy(holder) => {
            log::info(
                "commands: lifecycle command already in flight",
                &[
                    ("command", Value::String(command.to_string())),
                    ("persona", Value::String(ctx.persona.clone())),
                    ("holder", Value::String(holder.command.clone())),
                    ("holderPersona", Value::String(holder.persona.clone())),
                ],
            );
            return Ok(Some(SlashCommandResult::reply(lifecycle_busy_reply(
                command, &holder,
            ))));
        }
    };

    let mut result = match run(ctx) {
        Ok(r) => r,
        Err(e) => {
            guard.release();
            return Err(e);
        }
    };

    // No afterSend means nothing is going to bounce — release now and warn
    // nobody.
    let Some(after) = result.after_send.take() else {
        guard.release();
        return Ok(Some(result));
    };

    result.after_send = Some(match after {
        AfterSend::Restart { .. } => AfterSend::Restart { guard: Some(guard) },
        AfterSend::Update { trigger, .. } => AfterSend::Update {
            trigger,
            guard: Some(guard),
        },
        // Only `/update` and `/restart` route through here.
        AfterSend::ModelRestart => {
            guard.release();
            AfterSend::ModelRestart
        }
    });
    Ok(Some(result))
}

/// Run the post-reply action a handled command returned (strictly after the
/// reply was sent). Never throws.
pub fn run_after_send(after: AfterSend, ctx: &mut SlashCommandContext<'_>) {
    match after {
        AfterSend::Restart { guard } => {
            announce_impending_restart(ctx, "/restart");
            if let Err(stderr) = restart_self(ctx) {
                log::error(
                    "commands: /restart failed",
                    &[
                        ("chatId", Value::String(ctx.chat_id.clone())),
                        ("stderr", Value::String(stderr)),
                    ],
                );
            }
            if let Some(g) = guard {
                g.release();
            }
        }
        AfterSend::ModelRestart => {
            if let Err(stderr) = restart_self(ctx) {
                log::error(
                    "commands: /model restart failed",
                    &[
                        ("chatId", Value::String(ctx.chat_id.clone())),
                        ("stderr", Value::String(stderr)),
                    ],
                );
            }
        }
        AfterSend::Update { trigger, guard } => {
            announce_impending_restart(ctx, "/update");
            match ctx.update_deps.as_mut() {
                Some(deps) => invoke_restart(trigger, &mut **deps),
                None => log::error(
                    "commands: /update restart unavailable — no update flow wired",
                    &[("persona", Value::String(ctx.persona.clone()))],
                ),
            }
            if let Some(g) = guard {
                g.release();
            }
        }
    }
}

/// Warn every other persona the shared process is about to go down, and record
/// who to tell we're back. The marker is written BEFORE any send so the
/// post-restart "back online" fan-out survives even if a send hangs.
fn announce_impending_restart(ctx: &mut SlashCommandContext<'_>, command: &str) {
    if ctx.config.is_none() {
        return;
    }
    let (recipients, pending) = {
        let config = ctx.config.as_deref().expect("checked above");
        let recipients = plan_lifecycle_broadcast(&PlanLifecycleBroadcastInput {
            config,
            accounts: ctx.lifecycle_accounts,
            running_personas: ctx.running_personas,
            exclude_persona: Some(ctx.persona.as_str()),
            only: None,
        });
        // /restart adds the origin persona to the notify list (its post-restart
        // "back online" line is its confirmation); /update leaves it off.
        let mut personas: Vec<String> =
            recipients.iter().map(|r| r.persona().to_string()).collect();
        if command == "/restart" {
            personas.push(ctx.persona.clone());
        }
        let mut seen = HashSet::new();
        personas.retain(|p| seen.insert(p.clone()));
        (
            recipients,
            PendingLifecycle {
                command: command.to_string(),
                origin_persona: ctx.persona.clone(),
                personas,
                written_at: js::iso(js::now_ms()),
            },
        )
    };

    let path = ctx
        .pending_lifecycle_path
        .map(|p| p.to_path_buf())
        .unwrap_or_else(pending_lifecycle_path);
    if let Err(e) = write_pending_lifecycle(&pending, &path) {
        log::warn(
            "commands: lifecycle heads-up failed",
            &[
                ("command", Value::String(command.to_string())),
                ("persona", Value::String(ctx.persona.clone())),
                ("error", Value::String(e.to_string())),
            ],
        );
        return;
    }
    if recipients.is_empty() {
        return;
    }
    let message = impending_restart_message(command, &ctx.persona);
    // Bound the fan-out at HEADS_UP_TIMEOUT_MS: a slow channel must not delay
    // the restart the user asked for. The marker above is already written.
    send_lifecycle_broadcast_bounded(BoundedLifecycleBroadcastInput {
        recipients,
        message,
        create_transport: Some(
            ctx.create_telegram_transport
                .clone()
                .unwrap_or_else(|| Arc::new(http_transport)),
        ),
        send_phantomchat: Some(Arc::new(RelayOneShotSend)),
        timeout_ms: HEADS_UP_TIMEOUT_MS,
    });
}

/// `restartSelf`: never in an embedded engine; otherwise the injected seam or
/// the real platform restart through the host's ServiceControl.
fn restart_self(ctx: &mut SlashCommandContext<'_>) -> Result<(), String> {
    if ctx.embedded {
        return Err("restart is not available in the embedded engine".to_string());
    }
    if let Some(restart) = ctx.restart.as_deref_mut() {
        return restart();
    }
    let mut trigger = || std::process::exit(0);
    let seams = SelfRestartSeams {
        proc_platform: None,
        trigger_shutdown: &mut trigger,
        schedule_relaunch: None,
        self_pid: std::process::id(),
    };
    let result = match ctx.service_control.as_mut() {
        Some(control) => self_restart(&mut **control, seams),
        None => {
            let mut control = default_service_control();
            self_restart(&mut *control, seams)
        }
    };
    if result.ok {
        Ok(())
    } else {
        Err(result.stderr.unwrap_or_else(|| "unknown".to_string()))
    }
}

/// `handleStop`: flush the backlog FIRST, abort the active turn, then append the
/// agent-facing note so the next turn knows it was stopped.
fn handle_stop(ctx: &mut SlashCommandContext<'_>) -> Result<SlashCommandResult, String> {
    let dropped = match ctx.flush_backlog.as_mut() {
        Some(flush) => flush(),
        None => 0,
    };
    let had_active = ctx.active_turn.is_some();
    if !had_active && dropped == 0 {
        return Ok(SlashCommandResult::reply("no active turn to stop"));
    }

    let mut elapsed_s = String::from("0.0");
    if let Some(turn) = ctx.active_turn.as_deref_mut() {
        elapsed_s = to_fixed_1((js::now_ms() - turn.start_time) / 1000.0);
        turn.signal.abort_with_reason("stop");
    }

    // Best-effort: a failed history write must not swallow the acknowledgement.
    let note = AppendTurn {
        persona: ctx.persona.clone(),
        conversation: ctx.conversation.clone(),
        role: Role::User,
        text: stop_note_text(dropped),
        source: None,
        origin: None,
        embeddable: Some(false),
    };
    if let Err(e) = ctx.memory.append_turn(&note) {
        log::warn(
            "commands: /stop failed to append the agent-facing note",
            &[
                ("chatId", Value::String(ctx.chat_id.clone())),
                ("conversation", Value::String(ctx.conversation.clone())),
                ("error", Value::String(e.to_string())),
            ],
        );
    }

    log::info(
        "commands: /stop fired",
        &[
            ("chatId", Value::String(ctx.chat_id.clone())),
            ("elapsedS", Value::String(elapsed_s.clone())),
            ("abortedActiveTurn", Value::Bool(had_active)),
            ("droppedQueued", Value::from(dropped)),
        ],
    );

    let active_part = if had_active {
        format!("stopped (was running {elapsed_s}s)")
    } else {
        "stopped".to_string()
    };
    let backlog_part = if dropped > 0 {
        format!(
            " — dropped {dropped} queued message{}",
            if dropped == 1 { "" } else { "s" }
        )
    } else {
        String::new()
    };
    Ok(SlashCommandResult::reply(format!(
        "{active_part}{backlog_part}"
    )))
}

/// `/reset`: clears the LIVE CONTEXT WINDOW (advances the per-conversation
/// watermark) — history stays in the durable store and remains searchable.
fn handle_reset(ctx: &mut SlashCommandContext<'_>) -> Result<SlashCommandResult, String> {
    let mut stopped_note = String::new();
    if let Some(turn) = ctx.active_turn.as_deref_mut() {
        let elapsed_s = to_fixed_1((js::now_ms() - turn.start_time) / 1000.0);
        // The reason is load-bearing: interrupted-turn persistence skips
        // "reset" so nothing lands above the watermark set below.
        turn.signal.abort_with_reason("reset");
        stopped_note = format!(" (and stopped an in-flight turn that was {elapsed_s}s in)");
    }

    let dropped = ctx
        .memory
        .reset_conversation_context(&ctx.persona, &ctx.conversation)
        .map_err(|e| e.to_string())?;
    log::info(
        "commands: /reset",
        &[
            ("chatId", Value::String(ctx.chat_id.clone())),
            ("persona", Value::String(ctx.persona.clone())),
            ("conversation", Value::String(ctx.conversation.clone())),
            ("droppedFromWindow", Value::from(dropped)),
            ("abortedActiveTurn", Value::Bool(!stopped_note.is_empty())),
        ],
    );
    let noun = if dropped == 1 { "turn" } else { "turns" };
    Ok(SlashCommandResult::reply(format!(
        "reset: cleared {dropped} {noun} from this chat's context — history kept, still searchable{stopped_note}"
    )))
}

/// Format the harness chain with availability annotations (`/status` and
/// `/harness` share it).
fn format_harness_chain(harnesses: &[Arc<dyn Harness>]) -> String {
    if harnesses.is_empty() {
        return "(none)".to_string();
    }
    harnesses
        .iter()
        .enumerate()
        .map(|(i, h)| {
            let ok = h.available();
            let marker = if i == 0 { "→" } else { " " };
            let suffix = if ok { "" } else { " (unavailable)" };
            format!("{marker} {}{suffix}", h.id())
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `nominalContextWindow`: rough per-harness context-window sizes for the
/// `/status` percentage.
pub fn nominal_context_window(harness_id: &str) -> u64 {
    if harness_id.starts_with("pi-") {
        return 64_000;
    }
    match harness_id {
        "claude" => 200_000,
        "pi" | "native" => 64_000,
        _ => 128_000,
    }
}

/// `formatPersonaRoster`: who else is running in this process.
fn format_persona_roster(ctx: &SlashCommandContext<'_>) -> String {
    let Some(config) = ctx.config.as_deref() else {
        return String::new();
    };
    let mut roster: Vec<String> = match ctx.running_personas {
        Some(r) if !r.is_empty() => r.to_vec(),
        _ => {
            let mut v = vec![config.default_persona.clone()];
            if let Some(rest) = &config.autostart_personas {
                v.extend(rest.iter().cloned());
            }
            v
        }
    };
    let mut seen = HashSet::new();
    roster.retain(|n| seen.insert(n.clone()));
    if roster.len() < 2 {
        return String::new();
    }
    let rendered: Vec<String> = roster
        .iter()
        .map(|name| {
            let mut marks = String::new();
            if name == &config.default_persona {
                marks.push('*');
            }
            if name == &ctx.persona {
                marks.push_str(" (you)");
            }
            format!("{name}{marks}")
        })
        .collect();
    format!(
        "personas: {}  (* = default: owns /update, /restart)\n",
        rendered.join(", ")
    )
}

/// Everything `/status` reports that stays fixed while a turn is running: the
/// chain, models, probes, roster and the history measure. A channel that runs
/// `/status` out of band (the ACP reader, mid-turn) answers from a baseline the
/// serving thread published before it started the turn, so the wording has one
/// home.
#[derive(Clone, Debug, Default)]
pub struct StatusBaseline {
    pub persona: String,
    pub started_at: f64,
    pub primary: String,
    pub chain: String,
    pub models_line: String,
    pub approx_tokens: u64,
    pub window_tokens: u64,
    pub pct: u64,
    pub npub_line: String,
    pub channel_line: String,
    pub persona_line: String,
    pub probe_lines: String,
}

/// Gather the static half of `/status` from a live context.
pub fn compute_status_baseline(
    ctx: &mut SlashCommandContext<'_>,
) -> Result<StatusBaseline, String> {
    let primary = ctx
        .harnesses
        .first()
        .map(|h| h.id().to_string())
        .unwrap_or_else(|| "(none)".to_string());
    let chain = format_harness_chain(ctx.harnesses);

    let recent = ctx
        .memory
        .recent_turns(&ctx.persona, &ctx.conversation, DEFAULT_HISTORY_LIMIT)
        .map_err(|e| e.to_string())?;
    // JS `t.text.length`: UTF-16 code units.
    let history_chars: usize = recent
        .iter()
        .map(|(_, text)| text.encode_utf16().count())
        .sum();
    let approx_tokens = ((history_chars as f64) / 4.0).round() as u64;
    let window_tokens = nominal_context_window(&primary);
    let pct = (((approx_tokens as f64) / (window_tokens as f64)) * 100.0)
        .round()
        .clamp(0.0, 100.0) as u64;

    let model_parts: Vec<String> = ctx
        .harnesses
        .iter()
        .filter_map(|h| {
            let mi = h.model_info()?;
            let provider = mi
                .provider
                .as_deref()
                .filter(|p| !p.is_empty())
                .map(|p| format!(" ({p})"))
                .unwrap_or_default();
            Some(format!("{}: {}{provider}", h.id(), mi.model))
        })
        .collect();
    let models_line = if model_parts.is_empty() {
        String::new()
    } else {
        format!("models:  {}\n", model_parts.join(" | "))
    };

    let npub_line = match ctx.phantomchat_npub {
        Some(npub) if !npub.is_empty() => format!("phantomchat: {npub}\n"),
        _ => String::new(),
    };

    let probes = match ctx.status_probes.as_mut() {
        Some(gather) => gather(ctx.config.as_deref(), &ctx.persona),
        None => StatusProbeLines::default(),
    };
    let probe_lines = {
        let mut out = String::new();
        let mut push_line = |label: &str, value: Option<&str>| {
            if let Some(v) = value.filter(|v| !v.is_empty()) {
                out.push_str(label);
                out.push_str(v);
                out.push('\n');
            }
        };
        push_line("telegram: ", probes.telegram.as_deref());
        push_line("acp:     ", probes.acp.as_deref());
        push_line("memory:  ", probes.memory.as_deref());
        push_line("voice:   ", probes.voice.as_deref());
        push_line("dreaming: ", probes.dreaming.as_deref());
        out
    };

    let update_channel = ctx
        .config
        .as_deref()
        .and_then(|c| c.update_channel.as_deref())
        .unwrap_or(DEFAULT_UPDATE_CHANNEL);
    let channel_line = format!("channel: {update_channel}\n");
    let persona_line = format_persona_roster(ctx);

    Ok(StatusBaseline {
        persona: ctx.persona.clone(),
        started_at: ctx.started_at,
        primary,
        chain,
        models_line,
        approx_tokens,
        window_tokens,
        pct,
        npub_line,
        channel_line,
        persona_line,
        probe_lines,
    })
}

/// Render `/status` from a baseline plus the live active-turn state.
/// `active` is `(start_time_ms, last_progress_note)` when a turn is running.
pub fn format_status(
    baseline: &StatusBaseline,
    active: Option<(f64, Option<&str>)>,
    now: f64,
) -> String {
    let StatusBaseline {
        persona,
        started_at,
        primary,
        chain,
        models_line,
        approx_tokens,
        window_tokens,
        pct,
        npub_line,
        channel_line,
        persona_line,
        probe_lines,
    } = baseline;
    let uptime_s = ((now - started_at) / 1000.0).floor() as i64;

    let active_line = match active {
        Some((start_time, _)) => format!("yes ({}s)", to_fixed_1((now - start_time) / 1000.0)),
        None => "no".to_string(),
    };
    let running_line = match active {
        Some((_, Some(note))) if !note.is_empty() => {
            format!("\nrunning: {}", truncate_line(note, 120))
        }
        _ => String::new(),
    };

    format!(
        "phantom: {} (pid {}, v{})\n{npub_line}{channel_line}{persona_line}harness: {primary}\nchain:   {chain}\n{models_line}uptime:  {}\ncontext: ~{pct}% (≈{} / {} tokens, last {DEFAULT_HISTORY_LIMIT} turns)\n{probe_lines}active:  {active_line}{running_line}",
        persona,
        std::process::id(),
        VERSION,
        format_elapsed_seconds(uptime_s),
        locale_number(*approx_tokens),
        locale_number(*window_tokens),
    )
}

/// `/status`: harness, uptime, context usage, subsystem probes, active state.
fn handle_status(ctx: &mut SlashCommandContext<'_>) -> Result<SlashCommandResult, String> {
    let baseline = compute_status_baseline(ctx)?;
    let active = ctx
        .active_turn
        .as_deref()
        .map(|t| (t.start_time, t.last_progress_note.as_deref()));
    Ok(SlashCommandResult::reply(format_status(
        &baseline,
        active,
        js::now_ms(),
    )))
}

/// `/harness [id]`: list the chain with availability, or switch primary.
fn handle_harness(arg: &str, ctx: &mut SlashCommandContext<'_>) -> SlashCommandResult {
    if ctx.harnesses.is_empty() {
        return SlashCommandResult::reply("no harnesses configured");
    }
    if arg.is_empty() {
        let chain_lines = format_harness_chain(ctx.harnesses);
        return SlashCommandResult::reply(format!(
            "current chain (→ = primary):\n{chain_lines}\n\nuse /harness <id> to switch primary"
        ));
    }

    let wanted = arg.to_lowercase();
    let idx = ctx.harnesses.iter().position(|h| h.id() == wanted);
    let Some(idx) = idx else {
        let ids = ctx
            .harnesses
            .iter()
            .map(|h| h.id().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        return SlashCommandResult::reply(format!("unknown harness '{wanted}' — available: {ids}"));
    };
    if idx == 0 {
        return SlashCommandResult::reply(format!("{wanted} is already primary"));
    }
    if !ctx.harnesses[idx].available() {
        return SlashCommandResult::reply(format!(
            "{wanted} is configured but its binary isn't available — refusing to switch"
        ));
    }
    // Splice → unshift mutates in place so the channel adapter sees the new
    // ordering on the next turn.
    let picked = ctx.harnesses.remove(idx);
    ctx.harnesses.insert(0, picked);
    log::info(
        "commands: /harness switched",
        &[
            ("chatId", Value::String(ctx.chat_id.clone())),
            ("primary", Value::String(wanted.clone())),
        ],
    );
    SlashCommandResult::reply(format!("switched to {wanted}"))
}

/// `/model` reply text when the argument is malformed.
const MODEL_USAGE: &str = "usage: /model [list [filter] | <slug> | primary <slug> | coding <slug> | image <slug> | clear]\n  /model            — show the primary harness's current model\n  /model list       — list models the primary harness can run (pi only)\n  /model <slug>     — switch the primary model (restarts phantombot)\n  /model coding <slug> / image <slug> — pi capability-routing delegates\n  /model clear      — revert codex to its CLI default";

/// `/model [list [filter] | <slug> | primary|coding|image <slug> | clear]`.
fn handle_model(
    arg: &str,
    ctx: &mut SlashCommandContext<'_>,
) -> Result<SlashCommandResult, String> {
    let req = parse_model_request(arg);
    if matches!(req, ModelRequest::Usage) {
        return Ok(SlashCommandResult::reply(MODEL_USAGE));
    }

    let Some(primary) = ctx.harnesses.first().cloned() else {
        return Ok(SlashCommandResult::reply("no harnesses configured"));
    };

    match &req {
        ModelRequest::Show => {
            return Ok(SlashCommandResult::reply(format_model_show(
                primary.id(),
                primary.model_info().as_ref(),
            )));
        }
        ModelRequest::List { filter } => {
            return Ok(handle_model_list(filter.as_deref(), &*primary, ctx));
        }
        _ => {}
    }

    // set / clear — needs config for the write.
    let Some(write) = req.as_write() else {
        return Ok(SlashCommandResult::reply(MODEL_USAGE));
    };
    let Some(config) = ctx.config.as_deref_mut() else {
        return Ok(SlashCommandResult::reply(
            "can't change models: channel didn't pass config to the dispatcher",
        ));
    };
    let result = apply_model_request(&write, primary.id(), config, Some(&ctx.persona));
    match result {
        ModelApplyResult::Err { error } => Ok(SlashCommandResult::reply(error)),
        ModelApplyResult::Ok { summary } => {
            log::info(
                "commands: /model applied",
                &[
                    ("chatId", Value::String(ctx.chat_id.clone())),
                    ("persona", Value::String(ctx.persona.clone())),
                    ("harness", Value::String(primary.id().to_string())),
                ],
            );
            Ok(SlashCommandResult {
                reply: format!("{summary} — restarting…"),
                after_send: Some(AfterSend::ModelRestart),
            })
        }
    }
}

/// A bare empty `Harnesses` (the TS `{ pi: {} }` fallback for `/model list`
/// when the context carries no config).
fn empty_harnesses() -> Harnesses {
    Harnesses {
        chain: Vec::new(),
        personas: None,
        own_bins: None,
        instances: None,
        claude: ClaudeHarness {
            bin: String::new(),
            model: String::new(),
            fallback_model: String::new(),
        },
        pi: PiHarness::default(),
        codex: None,
    }
}

/// The native engine's models: its provider's own live catalogue, asked with
/// the persona's key. (TypeScript asks the embedded pi, which is gone here.)
fn native_models(
    config: Option<&Config>,
    id: &str,
    persona: &str,
    fetcher: &mut dyn ModelCatalogFetcher,
) -> Vec<PiModel> {
    let Some(config) = config else {
        return Vec::new();
    };
    let routing = match config.harnesses.instances.as_ref().and_then(|i| i.get(id)) {
        Some(instance) => instance.routing.as_ref(),
        None => config.harnesses.pi.routing.as_ref(),
    };
    let key = native_api_key_name_for(config, id)
        .and_then(|name| {
            let spawn = crate::vault::spawn_env::harness_spawn_env(Some(persona)).ok()?;
            spawn.all.get(&name).cloned()
        })
        .unwrap_or_default();
    let provider = match routing.and_then(|r| r.provider.as_deref()) {
        Some(provider) => provider,
        None if !key.is_empty() => crate::native::provider::DEFAULT_PROVIDER,
        None => return Vec::new(),
    };
    let base_url = routing.and_then(|r| r.base_url.as_deref());
    fetch_provider_models_with(fetcher, provider, &key, base_url)
}

/// `/model list [filter]` — pi lists models; claude/codex get guidance text.
fn handle_model_list(
    filter: Option<&str>,
    primary: &dyn Harness,
    ctx: &mut SlashCommandContext<'_>,
) -> SlashCommandResult {
    let id = primary.id();
    let engine = match ctx.config.as_deref() {
        Some(cfg) => pi_engine_for(&cfg.harnesses, id),
        None => pi_engine_for(&empty_harnesses(), id),
    };
    let primary_type: String = if engine.is_some() {
        "pi".to_string()
    } else {
        ctx.config
            .as_deref()
            .and_then(|c| c.harnesses.instances.as_ref())
            .and_then(|insts| insts.get(id))
            .map(|i| i.kind.clone())
            .unwrap_or_else(|| id.to_string())
    };

    match primary_type.as_str() {
        "pi" => {
            let native = engine == Some(PiEngine::Native);
            let provider = primary
                .model_info()
                .and_then(|mi| mi.provider)
                .filter(|p| !p.is_empty());
            let mut models: Vec<PiModel> = if native {
                let mut live = LiveModelCatalogFetcher;
                let fetcher: &mut dyn ModelCatalogFetcher = match ctx.model_catalog.as_mut() {
                    Some(fetcher) => &mut **fetcher,
                    None => &mut live,
                };
                native_models(ctx.config.as_deref(), id, &ctx.persona, fetcher)
            } else {
                let harnesses = ctx.config.as_deref().map(|c| &c.harnesses);
                let bin = harnesses
                    .and_then(|h| h.instances.as_ref()?.get(id).map(|i| i.bin.as_str()))
                    .or(harnesses.map(|h| h.pi.bin.as_str()))
                    .unwrap_or("pi");
                match ctx.pi_models_runner.as_mut() {
                    Some(runner) => list_pi_models(&[bin], &mut **runner, None),
                    None => list_pi_models(&[bin], &mut ProcessPiModelsRunner, None),
                }
            };
            if let Some(p) = &provider {
                models.retain(|m| &m.provider == p);
            }
            if let Some(filter) = filter {
                let needle = filter.to_lowercase();
                models.retain(|m| {
                    format!("{}/{}", m.provider, m.model)
                        .to_lowercase()
                        .contains(&needle)
                });
            }
            if models.is_empty() {
                let provider_note = provider
                    .as_ref()
                    .map(|p| format!(" for provider '{p}'"))
                    .unwrap_or_default();
                let source = if native {
                    "the provider's model list"
                } else {
                    "`pi --list-models`"
                };
                return SlashCommandResult::reply(format!(
                    "no models found{provider_note} — is the provider keyed? ({source} returned nothing)"
                ));
            }
            const MAX_ROWS: usize = 25;
            let rows: Vec<String> = models
                .iter()
                .take(MAX_ROWS)
                .map(|m| {
                    format!(
                        "{}/{}{}",
                        m.provider,
                        m.model,
                        if m.supports_images { " 🖼" } else { "" }
                    )
                })
                .collect();
            let truncated = if models.len() > MAX_ROWS {
                format!(
                    "\n… and {} more — use /model list <filter> to narrow",
                    models.len() - MAX_ROWS
                )
            } else {
                String::new()
            };
            let count = models.len();
            let provider_note = provider
                .as_ref()
                .map(|p| format!(", provider: {p}"))
                .unwrap_or_default();
            SlashCommandResult::reply(format!(
                "models ({count}{provider_note}):\n{}{truncated}",
                rows.join("\n")
            ))
        }
        "claude" => SlashCommandResult::reply(
            "claude models are set by alias: opus, sonnet, haiku. use /model <alias> to switch.",
        ),
        "codex" => SlashCommandResult::reply(
            "codex picks its default model when unset — there's no catalog to list. use /model <model-id> to pin one, or /model clear to reset to default.",
        ),
        _ => SlashCommandResult::reply(format!("/model list isn't supported for '{id}'")),
    }
}

/// `/coder [on|off|default]` — per-conversation coding-brain override.
fn handle_coder_swap(
    arg: &str,
    ctx: &mut SlashCommandContext<'_>,
) -> Result<SlashCommandResult, String> {
    let request = normalize_coder_swap_request(&arg.to_lowercase());
    let Some(request) = request else {
        return Ok(SlashCommandResult::reply(
            "usage: /coder on|off|default\n  on      — always use the coding brain in this chat\n  off     — never auto-swap here (stay on the primary)\n  default — let the scorer decide each turn",
        ));
    };

    // The swap subsystem is skipped entirely when there is no DISTINCT coding
    // model (unset, or the same as the primary).
    let routing = ctx
        .config
        .as_deref()
        .and_then(|c| c.harnesses.pi.routing.as_ref());
    let active = routing
        .and_then(|r| r.coding_model.as_deref())
        .is_some_and(|cm| {
            !cm.is_empty() && Some(cm) != routing.and_then(|r| r.primary_model.as_deref())
        });
    if !active {
        return Ok(SlashCommandResult::reply(
            "coding brain: inactive — no coding model configured (or it matches the primary). Set one with /model coding <slug> or the `phantombot harness` wizard.",
        ));
    }

    apply_coder_swap_request(&ctx.persona, &ctx.conversation, request, None)
        .map_err(|e| e.to_string())?;
    log::info(
        "commands: /coder",
        &[
            ("chatId", Value::String(ctx.chat_id.clone())),
            ("persona", Value::String(ctx.persona.clone())),
            ("conversation", Value::String(ctx.conversation.clone())),
        ],
    );

    let reply = match request {
        CoderSwapRequest::On => {
            "coding brain: forced ON for this chat — every turn uses the coding model"
        }
        CoderSwapRequest::Off => {
            "coding brain: forced OFF for this chat — no auto-swap, stays on the primary"
        }
        CoderSwapRequest::Default => "coding brain: reset to auto — the scorer decides each turn",
    };
    Ok(SlashCommandResult::reply(reply))
}

/// `/chattiness [on|off|default | <on|off> default]` — per-chat progress-bubble
/// toggle, or the standing config default.
fn handle_chattiness(
    arg: &str,
    ctx: &mut SlashCommandContext<'_>,
) -> Result<SlashCommandResult, String> {
    let usage = "usage: /chattiness on|off|default\n  on              — show progress bubbles in this chat\n  off             — quiet: just the final reply, no interim bubbles\n  default         — clear this chat's setting; use the standing default\n  <on|off> default — also make on/off the standing default everywhere";

    let tokens: Vec<String> = split_js_ws(&arg.to_lowercase())
        .into_iter()
        .map(str::to_lowercase)
        .collect();
    if tokens.is_empty() {
        return Ok(SlashCommandResult::reply(usage));
    }
    let set_default = tokens.len() > 1 && tokens[tokens.len() - 1] == "default";
    let head = tokens[0].as_str();
    let request = normalize_chattiness_request(head);

    if set_default
        && !matches!(
            request,
            Some(ChattinessRequest::On) | Some(ChattinessRequest::Off)
        )
    {
        return Ok(SlashCommandResult::reply(usage));
    }
    if !set_default && request.is_none() {
        return Ok(SlashCommandResult::reply(usage));
    }

    if set_default {
        let enable = matches!(request, Some(ChattinessRequest::On));
        let Some(config) = ctx.config.as_deref_mut() else {
            return Ok(SlashCommandResult::reply(
                "can't set the default: channel didn't pass config to the dispatcher",
            ));
        };
        update_config_toml(&config.config_path, |c| {
            set_in(c, &["chattiness"], toml::Value::Boolean(enable));
        })
        .map_err(|e| e.to_string())?;
        // Keep the live Config in sync with disk so override-less chats follow
        // the new default immediately.
        config.chattiness = Some(enable);
        apply_chattiness_request(
            &ctx.persona,
            &ctx.conversation,
            ChattinessRequest::Default,
            None,
        )
        .map_err(|e| e.to_string())?;
        log::info(
            "commands: /chattiness set default",
            &[
                ("chatId", Value::String(ctx.chat_id.clone())),
                ("persona", Value::String(ctx.persona.clone())),
                ("conversation", Value::String(ctx.conversation.clone())),
                ("enable", Value::Bool(enable)),
            ],
        );
        return Ok(SlashCommandResult::reply(if enable {
            "chattiness default: ON everywhere — new chats show progress bubbles (this chat follows the default now)"
        } else {
            "chattiness default: OFF everywhere — new chats stay quiet (this chat follows the default now)"
        }));
    }

    let request = request.expect("checked Some above");
    apply_chattiness_request(&ctx.persona, &ctx.conversation, request, None)
        .map_err(|e| e.to_string())?;
    log::info(
        "commands: /chattiness",
        &[
            ("chatId", Value::String(ctx.chat_id.clone())),
            ("persona", Value::String(ctx.persona.clone())),
            ("conversation", Value::String(ctx.conversation.clone())),
        ],
    );
    let reply = match request {
        ChattinessRequest::On => {
            "chattiness: ON for this chat — you'll see progress bubbles while I work"
        }
        ChattinessRequest::Off => {
            "chattiness: OFF for this chat — I'll work quietly and just send the final reply"
        }
        ChattinessRequest::Default => "chattiness: reset to the standing default for this chat",
    };
    Ok(SlashCommandResult::reply(reply))
}

/// `/update`: idempotent self-update; the restart trigger is returned as an
/// [`AfterSend`] so the reply lands first.
fn handle_update(ctx: &mut SlashCommandContext<'_>) -> Result<SlashCommandResult, String> {
    if ctx.config.is_none() {
        return Ok(SlashCommandResult::reply(
            "update unavailable: channel didn't pass config to the dispatcher",
        ));
    }
    log::info(
        "commands: /update invoked",
        &[
            ("chatId", Value::String(ctx.chat_id.clone())),
            ("persona", Value::String(ctx.persona.clone())),
            ("currentVersion", Value::String(VERSION.to_string())),
        ],
    );
    let env: BTreeMap<String, String> = std::env::vars().collect();
    let bin_path = std::env::current_exe()
        .ok()
        .map(|p| p.to_string_lossy().into_owned());
    let chat_id = js_number(&ctx.chat_id);
    let Some(deps) = ctx.update_deps.as_mut() else {
        // Err means "the caller logs and drops it" — a silent /update. Reply
        // instead: TS's runUpdateFlow always answers.
        return Ok(SlashCommandResult::reply(
            "update unavailable: the update flow isn't wired on this channel",
        ));
    };
    let config = ctx.config.as_deref().expect("checked above");
    let input = RunUpdateFlowInput {
        config,
        current_version: VERSION,
        chat_id,
        conversation: Some(ctx.conversation.as_str()),
        persona: Some(ctx.persona.as_str()),
        pending_path: None,
        last_notified_path: None,
        proc_platform: None,
        proc_arch: None,
        bin_path: bin_path.as_deref(),
        env: Some(&env),
    };
    let r = run_update_flow(&input, &mut **deps)?;
    Ok(SlashCommandResult {
        reply: r.reply,
        after_send: r.restart.map(|trigger| AfterSend::Update {
            trigger,
            guard: None,
        }),
    })
}

/// `/update resign`: re-sign the current binary in place (macOS-only; a no-op
/// elsewhere). Not a lifecycle command — no lock, no restart.
fn handle_update_resign(ctx: &mut SlashCommandContext<'_>) -> Result<SlashCommandResult, String> {
    let proc_platform = if cfg!(target_os = "macos") {
        "darwin"
    } else {
        std::env::consts::OS
    };
    log::info(
        "commands: /update resign invoked",
        &[
            ("chatId", Value::String(ctx.chat_id.clone())),
            ("persona", Value::String(ctx.persona.clone())),
            ("platform", Value::String(proc_platform.to_string())),
        ],
    );
    let chunks = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
    let out_chunks = std::rc::Rc::clone(&chunks);
    let err_chunks = std::rc::Rc::clone(&chunks);
    let mut out = move |s: &str| out_chunks.borrow_mut().push_str(s);
    let mut err = move |s: &str| err_chunks.borrow_mut().push_str(s);
    let bin_path = std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(str::to_owned))
        .unwrap_or_default();
    let persona = ctx.persona.clone();
    let mut apply = |bp: &str| crate::maintain::apply_fix_signing_for(Some(&persona), bp);
    let code = crate::maintain::run_fix_signing_capture(
        proc_platform,
        &bin_path,
        &mut apply,
        &mut out,
        &mut err,
    )?;
    let text = js::trim(&chunks.borrow()).to_string();
    let reply = if !text.is_empty() {
        text
    } else if code == 0 {
        "resign complete".to_string()
    } else {
        "resign failed".to_string()
    };
    Ok(SlashCommandResult::reply(reply))
}

/// `/restart`: the reply goes out first, then [`AfterSend::Restart`].
fn handle_restart() -> SlashCommandResult {
    SlashCommandResult {
        reply: "restarting…".to_string(),
        after_send: Some(AfterSend::Restart { guard: None }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_is_the_shared_list_in_menu_order() {
        let names: Vec<&str> = TELEGRAM_BOT_COMMANDS.iter().map(|c| c.command).collect();
        assert_eq!(
            names,
            [
                "start",
                "stop",
                "reset",
                "status",
                "harness",
                "update",
                "restart",
                "coder",
                "chattiness",
                "model",
                "help",
            ]
        );
    }

    #[test]
    fn help_text_lists_every_command_in_the_shared_form() {
        let text = help_text();
        let lines: Vec<&str> = text.split('\n').collect();
        assert_eq!(lines[0], "available commands:");
        assert_eq!(lines.len(), TELEGRAM_BOT_COMMANDS.len() + 1);
        assert_eq!(lines[1], "/start — Show this command list");
        assert_eq!(*lines.last().unwrap(), "/help — Show this command list");
        // The em dash between name and description is the shared form.
        for (line, cmd) in lines[1..].iter().zip(TELEGRAM_BOT_COMMANDS) {
            assert_eq!(*line, format!("/{} — {}", cmd.command, cmd.description));
        }
    }
}

#[cfg(test)]
mod dispatcher_tests {
    use super::*;
    use crate::config::persona_config::read_config_toml;
    use crate::config::pi_models::PiModelsOutput;
    use crate::config::{ClaudeHarness as CfgClaudeHarness, HarnessInstance, PiHarness, PiRouting};
    use crate::memory::store;
    use crate::services::lifecycle::ServiceControlResult;
    use crate::turn::harness::{ChunkStream, HarnessModelInfo, HarnessRequest};
    use crate::update::notify::{RunUpdateRequest, UpdateFlowDeps, UpdateRelease};
    use std::path::PathBuf;
    use std::sync::Arc;

    // ---------------------------------------------------------------- helpers

    struct StubHarness {
        id: String,
        available: bool,
        info: Option<HarnessModelInfo>,
    }

    impl Harness for StubHarness {
        fn id(&self) -> &str {
            &self.id
        }
        fn model_info(&self) -> Option<HarnessModelInfo> {
            self.info.clone()
        }
        fn available(&self) -> bool {
            self.available
        }
        fn invoke(&self, _req: HarnessRequest) -> ChunkStream {
            Box::new(std::iter::empty())
        }
    }

    fn model_info(model: &str, provider: Option<&str>) -> HarnessModelInfo {
        HarnessModelInfo {
            model: model.to_string(),
            provider: provider.map(|p| p.to_string()),
            coding_model: None,
            image_model: None,
            fallback_model: None,
        }
    }

    fn stub(id: &str) -> Arc<dyn Harness> {
        Arc::new(StubHarness {
            id: id.to_string(),
            available: true,
            info: None,
        })
    }

    fn stub_avail(id: &str, available: bool) -> Arc<dyn Harness> {
        Arc::new(StubHarness {
            id: id.to_string(),
            available,
            info: None,
        })
    }

    fn stub_model(
        id: &str,
        available: bool,
        model: &str,
        provider: Option<&str>,
    ) -> Arc<dyn Harness> {
        Arc::new(StubHarness {
            id: id.to_string(),
            available,
            info: Some(model_info(model, provider)),
        })
    }

    fn default_chain() -> Vec<Arc<dyn Harness>> {
        vec![stub("claude"), stub("pi")]
    }

    fn temp_memory() -> (tempfile::TempDir, store::SqliteMemoryStore) {
        let dir = tempfile::tempdir().unwrap();
        let m = store::open(&dir.path().join("memory.sqlite")).unwrap();
        (dir, m)
    }

    fn config_at(config_path: PathBuf, personas_dir: PathBuf) -> Config {
        Config {
            default_persona: "phantom".into(),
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
            personas_dir,
            memory_db_path: PathBuf::from(":memory:"),
            config_path,
            harnesses: Harnesses {
                chain: vec!["claude".into()],
                personas: None,
                own_bins: None,
                instances: None,
                claude: CfgClaudeHarness {
                    bin: "claude".into(),
                    model: "opus".into(),
                    fallback_model: "sonnet".into(),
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
            embeddings: serde_json::Value::Null,
            retrieval: None,
            durable_facts: None,
            voice: serde_json::Value::Null,
            jev: None,
            p2p: None,
        }
    }

    fn base_ctx<'a>(
        memory: &'a dyn TurnStore,
        harnesses: &'a mut Vec<Arc<dyn Harness>>,
    ) -> SlashCommandContext<'a> {
        SlashCommandContext {
            chat_id: "42".into(),
            persona: "phantom".into(),
            principal_authenticated: true,
            conversation: "telegram:42".into(),
            memory,
            harnesses,
            started_at: js::now_ms() - 65_000.0,
            active_turn: None,
            config: None,
            running_personas: None,
            lifecycle_accounts: None,
            service_control: None,
            bot_username: None,
            flush_backlog: None,
            create_telegram_transport: None,
            pending_lifecycle_path: None,
            phantomchat_npub: None,
            embedded: false,
            update_deps: None,
            status_probes: None,
            pi_models_runner: None,
            model_catalog: None,
            restart: None,
        }
    }

    fn run(text: &str, ctx: &mut SlashCommandContext<'_>) -> Option<SlashCommandResult> {
        handle_slash_command(text, ctx).unwrap()
    }

    // ------------------------------------------------------------- recognition

    #[test]
    fn non_slash_and_unknown_commands_return_none() {
        let (_d, mem) = temp_memory();
        let mut h = default_chain();
        let mut ctx = base_ctx(&mem, &mut h);
        assert!(run("hello there", &mut ctx).is_none());
        assert!(run("/remember the milk", &mut ctx).is_none());
    }

    #[test]
    fn strips_at_botname_case_insensitive_and_tolerates_whitespace() {
        let (_d, mem) = temp_memory();
        let mut h = default_chain();
        let mut ctx = base_ctx(&mem, &mut h);
        let r = run("/help@PhantomBot", &mut ctx).unwrap();
        assert!(r.reply.contains("/stop"));
        let r = run("/HELP", &mut ctx).unwrap();
        assert!(r.reply.contains("/stop"));
        assert!(run("   /help   ", &mut ctx).is_some());
        // without botUsername known the legacy behaviour strips any @suffix
        assert!(run("/help@whoever", &mut ctx).is_some());
    }

    #[test]
    fn at_suffix_naming_another_bot_falls_through_and_our_own_matches() {
        let (_d, mem) = temp_memory();
        let mut h = default_chain();
        let mut ctx = base_ctx(&mem, &mut h);
        ctx.bot_username = Some("robbie_agh_bot");
        assert!(run("/status@kai_agh_bot", &mut ctx).is_none());
        let r = run("/help@robbie_agh_bot", &mut ctx).unwrap();
        assert!(r.reply.contains("/stop"));
        assert!(run("/help@Robbie_AGH_Bot", &mut ctx).is_some());
    }

    #[test]
    fn slash_command_target_matches_ts() {
        assert_eq!(
            slash_command_target("/status@kai_agh_bot foo").as_deref(),
            Some("kai_agh_bot")
        );
        assert_eq!(slash_command_target("/status foo"), None);
        assert_eq!(slash_command_target("/status@"), None);
        assert_eq!(slash_command_target("/say hi@example.com"), None);
    }

    // ---------------------------------------------------------- privilege gate

    #[test]
    fn a_non_principal_never_reaches_a_command() {
        let (_d, mem) = temp_memory();
        mem.append_turn(&AppendTurn {
            persona: "phantom".into(),
            conversation: "telegram:42".into(),
            role: Role::User,
            text: "keep".into(),
            source: None,
            origin: None,
            embeddable: None,
        })
        .unwrap();
        let mut h = default_chain();
        let mut ctx = base_ctx(&mem, &mut h);
        ctx.principal_authenticated = false;
        for cmd in [
            "/status",
            "/help",
            "/stop",
            "/reset",
            "/harness pi",
            "/coder on",
            "/model",
        ] {
            assert!(run(cmd, &mut ctx).is_none(), "{cmd} must be refused");
        }
        // the chain did not reorder and the history stayed intact
        assert_eq!(
            h.iter().map(|x| x.id().to_string()).collect::<Vec<_>>(),
            vec!["claude", "pi"]
        );
        let rows = mem.recent_turns("phantom", "telegram:42", 10).unwrap();
        assert_eq!(rows.len(), 1);
    }

    // -------------------------------------------------------------------- /stop

    #[test]
    fn stop_aborts_the_active_turn_and_reports_the_elapsed_time() {
        let (_d, mem) = temp_memory();
        let mut h = default_chain();
        let mut turn = ActiveTurnHandle::new(AbortSignal::new(), js::now_ms() - 1500.0);
        {
            let mut ctx = base_ctx(&mem, &mut h);
            ctx.active_turn = Some(&mut turn);
            let r = run("/stop", &mut ctx).unwrap();
            assert!(r.reply.starts_with("stopped (was running "));
            assert!(r.reply.ends_with("s)"));
            assert!(r.after_send.is_none());
        }
        assert!(turn.signal.is_aborted());
        assert_eq!(turn.signal.abort_reason().as_deref(), Some("stop"));
        // the agent-facing note landed in history (control-plane: not embedded)
        let rows = mem.recent_turns("phantom", "telegram:42", 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].1.contains("/stop"));
    }

    #[test]
    fn stop_with_nothing_running_is_a_polite_noop() {
        let (_d, mem) = temp_memory();
        let mut h = default_chain();
        let mut ctx = base_ctx(&mem, &mut h);
        let r = run("/stop", &mut ctx).unwrap();
        assert!(r.reply.contains("no active turn to stop"));
        assert!(mem
            .recent_turns("phantom", "telegram:42", 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn stop_flushes_the_backlog_first_and_reports_the_drop() {
        let (_d, mem) = temp_memory();
        let mut h = default_chain();
        let dropped: u64 = 3;
        let mut flush = || dropped;
        {
            let mut ctx = base_ctx(&mem, &mut h);
            ctx.flush_backlog = Some(&mut flush);
            let r = run("/stop", &mut ctx).unwrap();
            assert!(r.reply.contains("dropped 3 queued messages"));
        }
        let rows = mem.recent_turns("phantom", "telegram:42", 10).unwrap();
        assert!(rows[0].1.contains("3 queued messages"));
    }

    // ------------------------------------------------------------------- /reset

    #[test]
    fn reset_clears_the_window_but_keeps_the_durable_history() {
        let (_d, mem) = temp_memory();
        let add = |role: Role, text: &str, convo: &str| {
            mem.append_turn(&AppendTurn {
                persona: "phantom".into(),
                conversation: convo.into(),
                role,
                text: text.into(),
                source: None,
                origin: None,
                embeddable: None,
            })
            .unwrap();
        };
        add(Role::User, "a", "telegram:42");
        add(Role::Assistant, "b", "telegram:42");
        add(Role::User, "should survive", "telegram:99");

        let mut h = default_chain();
        let mut ctx = base_ctx(&mem, &mut h);
        let r = run("/reset", &mut ctx).unwrap();
        assert!(r.reply.contains("2 turns"));
        assert!(mem
            .recent_turns("phantom", "telegram:42", 10)
            .unwrap()
            .is_empty());
        assert_eq!(
            mem.recent_turns("phantom", "telegram:99", 10)
                .unwrap()
                .len(),
            1
        );
        let survivors = mem
            .turns_after_id("phantom", "telegram:42", 0, None)
            .unwrap();
        assert_eq!(
            survivors
                .iter()
                .map(|t| t.text.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b"]
        );
        // second reset: 0 turns, singular noun for one
        let r = run("/reset", &mut ctx).unwrap();
        assert!(r.reply.contains("0 turns"));
        add(Role::User, "lonely", "telegram:42");
        let r = run("/reset", &mut ctx).unwrap();
        assert!(r.reply.contains("1 turn "));
        assert!(!r.reply.contains("1 turns"));
    }

    #[test]
    fn reset_aborts_an_in_flight_turn_and_says_so() {
        let (_d, mem) = temp_memory();
        let mut h = default_chain();
        let mut turn = ActiveTurnHandle::new(AbortSignal::new(), js::now_ms() - 2500.0);
        {
            let mut ctx = base_ctx(&mem, &mut h);
            ctx.active_turn = Some(&mut turn);
            let r = run("/reset", &mut ctx).unwrap();
            assert!(r.reply.contains("stopped an in-flight turn that was"));
        }
        assert!(turn.signal.is_aborted());
        assert_eq!(turn.signal.abort_reason().as_deref(), Some("reset"));
    }

    // ------------------------------------------------------------------ /status

    #[test]
    fn status_reports_harness_chain_uptime_context_and_active_state() {
        let (_d, mem) = temp_memory();
        mem.append_turn(&AppendTurn {
            persona: "phantom".into(),
            conversation: "telegram:42".into(),
            role: Role::User,
            text: "x".repeat(400),
            source: None,
            origin: None,
            embeddable: None,
        })
        .unwrap();
        let mut h = default_chain();
        let mut ctx = base_ctx(&mem, &mut h);
        let r = run("/status", &mut ctx).unwrap();
        assert!(r.reply.starts_with("phantom: phantom (pid "));
        assert!(r
            .reply
            .contains(&format!("(pid {}, v{}", std::process::id(), VERSION)));
        assert!(r.reply.contains("harness: claude\n"));
        assert!(r.reply.contains("→ claude"));
        assert!(r.reply.contains("pi"));
        assert!(r.reply.contains("uptime:  1m "));
        assert!(r
            .reply
            .contains("context: ~0% (≈100 / 200,000 tokens, last 30 turns)"));
        assert!(r.reply.contains("active:  no"));
        assert!(r.reply.contains("channel: stable\n"));
        assert!(!r.reply.contains("personas:"));
        assert!(!r.reply.contains("phantomchat:"));
        assert!(!r.reply.contains("models:"));
    }

    #[test]
    fn status_shows_models_chain_availability_npub_probes_and_running_note() {
        let (_d, mem) = temp_memory();
        let mut h: Vec<Arc<dyn Harness>> = vec![
            stub_model("pi", true, "deepseek-v3", Some("openrouter")),
            stub_avail("claude", false),
        ];
        let mut turn = ActiveTurnHandle::new(AbortSignal::new(), js::now_ms() - 1000.0);
        turn.last_progress_note = Some("tool_execution_start: BashTool".into());
        let mut probes = |_c: Option<&Config>, _p: &str| StatusProbeLines {
            telegram: Some("@robbie_bot OK".into()),
            acp: None,
            memory: Some("okf active (local)".into()),
            voice: Some("".into()),
            dreaming: None,
            jev: None,
        };
        let mut ctx = base_ctx(&mem, &mut h);
        ctx.phantomchat_npub = Some("npub1example");
        ctx.status_probes = Some(&mut probes);
        ctx.active_turn = Some(&mut turn);
        let r = run("/status", &mut ctx).unwrap();
        assert!(r.reply.contains("phantomchat: npub1example\n"));
        assert!(r.reply.contains("models:  pi: deepseek-v3 (openrouter)\n"));
        assert!(r.reply.contains("→ pi"));
        assert!(r.reply.contains("claude (unavailable)"));
        assert!(r.reply.contains("telegram: @robbie_bot OK\n"));
        assert!(r.reply.contains("memory:  okf active (local)\n"));
        assert!(!r.reply.contains("voice:"));
        assert!(r.reply.contains("active:  yes ("));
        assert!(r.reply.contains("running: tool_execution_start: BashTool"));
        assert!(!r.reply.contains("dreaming:"));
    }

    #[test]
    fn status_truncates_long_progress_notes_and_formats_uptime_buckets() {
        let (_d, mem) = temp_memory();
        let mut h = default_chain();
        let mut turn = ActiveTurnHandle::new(AbortSignal::new(), js::now_ms());
        turn.last_progress_note = Some("a".repeat(500));
        {
            let mut ctx = base_ctx(&mem, &mut h);
            ctx.active_turn = Some(&mut turn);
            let r = run("/status", &mut ctx).unwrap();
            assert!(r.reply.contains("running:"));
            assert!(r.reply.contains('…'));
            assert!(r.reply.len() < 500);
        }
        let cases: [(f64, &str); 4] = [
            (5_000.0, "uptime:  5s"),
            (65_000.0, "uptime:  1m 5s"),
            (3_600_000.0 + 120_000.0, "uptime:  1h 2m"),
            (
                3.0 * 24.0 * 3_600_000.0 + 4.0 * 3_600_000.0,
                "uptime:  3d 4h",
            ),
        ];
        for (ago, needle) in cases {
            let mut ctx = base_ctx(&mem, &mut h);
            ctx.started_at = js::now_ms() - ago;
            let r = run("/status", &mut ctx).unwrap();
            assert!(r.reply.contains(needle), "{needle} not in {}", r.reply);
        }
    }

    #[test]
    fn status_shows_the_ring_and_persona_roster() {
        let (_d, mem) = temp_memory();
        let mut h = default_chain();
        let mut cfg = config_at(PathBuf::from("/tmp/c.toml"), PathBuf::from("/tmp/personas"));
        cfg.default_persona = "robbie".into();
        cfg.autostart_personas = Some(vec!["lena".into(), "kai".into()]);
        cfg.update_channel = Some("preview".into());
        let mut ctx = base_ctx(&mem, &mut h);
        ctx.persona = "lena".into();
        ctx.config = Some(&mut cfg);
        let r = run("/status", &mut ctx).unwrap();
        assert!(r.reply.contains("channel: preview\n"));
        assert!(r.reply.contains(
            "personas: robbie*, lena (you), kai  (* = default: owns /update, /restart)\n"
        ));
    }

    #[test]
    fn status_reports_the_personas_the_daemon_really_started_and_omits_a_single_one() {
        let (_d, mem) = temp_memory();
        let mut h = default_chain();
        let mut cfg = config_at(PathBuf::from("/tmp/c.toml"), PathBuf::from("/tmp/personas"));
        cfg.default_persona = "robbie".into();
        cfg.autostart_personas = Some(vec![]);
        let running = vec![
            "robbie".to_string(),
            "lena".to_string(),
            "legacy-bot".to_string(),
        ];
        let mut ctx = base_ctx(&mem, &mut h);
        ctx.persona = "lena".into();
        ctx.config = Some(&mut cfg);
        ctx.running_personas = Some(&running);
        let r = run("/status", &mut ctx).unwrap();
        assert!(r
            .reply
            .contains("personas: robbie*, lena (you), legacy-bot"));

        let mut ctx = base_ctx(&mem, &mut h);
        ctx.persona = "robbie".into();
        ctx.config = Some(&mut cfg);
        let r = run("/status", &mut ctx).unwrap();
        assert!(!r.reply.contains("personas:"));
    }

    // ----------------------------------------------------------------- /harness

    #[test]
    fn harness_lists_switches_and_refuses() {
        let (_d, mem) = temp_memory();
        let mut h = default_chain();
        let mut ctx = base_ctx(&mem, &mut h);
        let r = run("/harness", &mut ctx).unwrap();
        assert!(r.reply.contains("→ claude"));
        assert!(r.reply.contains("/harness <id>"));
        let r = run("/harness doesnotexist", &mut ctx).unwrap();
        assert!(r
            .reply
            .contains("unknown harness 'doesnotexist' — available: claude, pi"));
        let r = run("/harness claude", &mut ctx).unwrap();
        assert!(r.reply.contains("already primary"));
        let r = run("/harness pi", &mut ctx).unwrap();
        assert!(r.reply.contains("switched to pi"));
        assert_eq!(ctx.harnesses[0].id(), "pi");
        drop(ctx);
        assert_eq!(
            h.iter().map(|x| x.id().to_string()).collect::<Vec<_>>(),
            vec!["pi", "claude"]
        );
    }

    #[test]
    fn harness_refuses_an_unavailable_pick_and_reports_an_empty_chain() {
        let (_d, mem) = temp_memory();
        let mut h = vec![stub_avail("claude", true), stub_avail("pi", false)];
        let mut ctx = base_ctx(&mem, &mut h);
        let r = run("/harness", &mut ctx).unwrap();
        assert!(r.reply.contains("pi (unavailable)"));
        let r = run("/harness pi", &mut ctx).unwrap();
        assert!(r.reply.contains("isn't available"));
        assert_eq!(ctx.harnesses[1].id(), "pi");
        drop(ctx);

        let mut empty: Vec<Arc<dyn Harness>> = Vec::new();
        let mut ctx = base_ctx(&mem, &mut empty);
        let r = run("/harness", &mut ctx).unwrap();
        assert_eq!(r.reply, "no harnesses configured");
    }

    // -------------------------------------------------------------------- /help

    #[test]
    fn help_lists_every_command_we_own() {
        let (_d, mem) = temp_memory();
        let mut h = default_chain();
        let mut ctx = base_ctx(&mem, &mut h);
        let r = run("/help", &mut ctx).unwrap();
        for c in [
            "/stop", "/reset", "/status", "/harness", "/update", "/restart", "/help",
        ] {
            assert!(r.reply.contains(c), "missing {c}");
        }
    }

    // --------------------------------------------------- embedded engine refusal

    #[test]
    fn embedded_refuses_the_process_level_commands() {
        let (_d, mem) = temp_memory();
        let mut h = default_chain();
        let mut ctx = base_ctx(&mem, &mut h);
        ctx.embedded = true;
        for (cmd, expect) in [
            (
                "/update",
                "/update isn't available in the app's built-in phantombot.",
            ),
            (
                "/restart",
                "/restart isn't available in the app's built-in phantombot.",
            ),
            (
                "/model deepseek-v3",
                "/model isn't available in the app's built-in phantombot.",
            ),
            (
                "/model clear",
                "/model isn't available in the app's built-in phantombot.",
            ),
        ] {
            let r = run(cmd, &mut ctx).unwrap();
            assert!(r.reply.contains(expect), "{cmd}: {}", r.reply);
            assert!(r.after_send.is_none());
        }
        // read-only `/model` forms are not refused
        let r = run("/model", &mut ctx).unwrap();
        assert!(!r.reply.contains("isn't available"));
    }

    // ------------------------------------------------------------------ /update

    struct NoTargetDeps;

    impl UpdateFlowDeps for NoTargetDeps {
        fn external_manager_reply(
            &mut self,
            _bin_path: Option<&str>,
            _env: Option<&BTreeMap<String, String>>,
        ) -> Option<String> {
            None
        }
        fn detect_target(&mut self, _platform: &str, _arch: &str) -> Option<String> {
            None
        }
        fn find_latest_release(
            &mut self,
            _target: &str,
            _channel: &str,
        ) -> Result<UpdateRelease, String> {
            Err("unused".into())
        }
        fn run_update(&mut self, _request: &RunUpdateRequest<'_>) -> i32 {
            99
        }
        fn self_restart(&mut self, _platform: &str) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn update_without_config_fails_loud_and_writes_no_marker() {
        // `/update` is a lifecycle command: it takes the process-global lock
        // before the config check, so serialize against the other
        // lifecycle-command tests or a concurrent holder turns the reply into
        // "already in progress".
        let _serial = crate::lifecycle_lock::TEST_SERIAL
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::lifecycle_lock::reset_lifecycle_lock();
        let (_d, mem) = temp_memory();
        let mut h = default_chain();
        let mut ctx = base_ctx(&mem, &mut h);
        let r = run("/update", &mut ctx).unwrap();
        assert!(r
            .reply
            .contains("update unavailable: channel didn't pass config to the dispatcher"));
        assert!(r.after_send.is_none());
        // no lock was taken
        assert!(crate::lifecycle_lock::lifecycle_lock_holder().is_none());
    }

    #[test]
    fn update_short_circuits_on_an_unsupported_platform_and_releases_the_lock() {
        let _serial = crate::lifecycle_lock::TEST_SERIAL
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::lifecycle_lock::reset_lifecycle_lock();

        let dir = tempfile::tempdir().unwrap();
        let mem_dir = tempfile::tempdir().unwrap();
        let mem = store::open(&mem_dir.path().join("memory.sqlite")).unwrap();
        let mut cfg = config_at(dir.path().join("config.toml"), dir.path().join("personas"));
        let mut h = default_chain();
        let mut deps = NoTargetDeps;
        let mut ctx = base_ctx(&mem, &mut h);
        ctx.config = Some(&mut cfg);
        ctx.update_deps = Some(&mut deps);
        let r = run("/update", &mut ctx).unwrap();
        assert!(r.reply.contains("can't self-update on this host"));
        assert!(r.reply.contains("platform="));
        assert!(r.after_send.is_none());
        assert!(crate::lifecycle_lock::lifecycle_lock_holder().is_none());
        drop(mem_dir);
    }

    #[test]
    fn update_resign_is_not_a_lifecycle_command_and_reports_the_platform_guard() {
        let _serial = crate::lifecycle_lock::TEST_SERIAL
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::lifecycle_lock::reset_lifecycle_lock();

        let (_d, mem) = temp_memory();
        let mut h = default_chain();
        let mut ctx = base_ctx(&mem, &mut h);
        let r = run("/update resign", &mut ctx).unwrap();
        assert!(!r.reply.contains("update unavailable"));
        assert!(r.after_send.is_none());
        assert!(crate::lifecycle_lock::lifecycle_lock_holder().is_none());
        if cfg!(target_os = "macos") {
            // the real signing routine's binary guard fires on a test binary
            assert!(
                r.reply.to_lowercase().contains("phantombot")
                    || r.reply.to_lowercase().contains("macos-only")
            );
        } else {
            assert!(r.reply.to_lowercase().contains("macos-only"));
            assert!(r.reply.to_lowercase().contains("nothing to do"));
        }
        let r = run("/update RESIGN", &mut ctx).unwrap();
        if !cfg!(target_os = "macos") {
            assert!(r.reply.to_lowercase().contains("nothing to do"));
        }
    }

    // ----------------------------------------------------------------- /restart

    struct StubControl {
        restarted: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl ServiceControl for StubControl {
        fn is_active(&mut self) -> bool {
            true
        }
        fn start(&mut self) -> ServiceControlResult {
            ServiceControlResult {
                ok: true,
                stderr: None,
            }
        }
        fn stop(&mut self) -> ServiceControlResult {
            ServiceControlResult {
                ok: true,
                stderr: None,
            }
        }
        fn restart(&mut self) -> ServiceControlResult {
            self.restarted
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            ServiceControlResult {
                ok: true,
                stderr: None,
            }
        }
        fn rerender_unit_if_stale(&mut self) -> crate::services::lifecycle::RerenderResult {
            Default::default()
        }
    }

    #[test]
    fn restart_replies_then_bounces_the_service_and_holds_the_lock_until_then() {
        let _serial = crate::lifecycle_lock::TEST_SERIAL
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::lifecycle_lock::reset_lifecycle_lock();

        let (_d, mem) = temp_memory();
        let mut h = default_chain();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut control = StubControl {
            restarted: Arc::clone(&calls),
        };
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config_at(dir.path().join("c.toml"), dir.path().join("personas"));
        // a single-persona config: no broadcast recipients, marker still written
        cfg.default_persona = "lena".into();
        let marker = dir.path().join(".pending-lifecycle.json");
        let mut ctx = base_ctx(&mem, &mut h);
        ctx.persona = "lena".into();
        ctx.config = Some(&mut cfg);
        ctx.service_control = Some(&mut control);
        ctx.pending_lifecycle_path = Some(&marker);
        let r = run("/restart", &mut ctx).unwrap();
        assert!(r.reply.contains("restarting"));
        let after = r.after_send.unwrap();
        // the lock is held between the reply and the restart
        let holder = crate::lifecycle_lock::lifecycle_lock_holder().unwrap();
        assert_eq!(holder.persona, "lena");
        assert_eq!(holder.command, "/restart");

        // a second lifecycle command in the window is refused, not raced
        let r2 = run("/restart", &mut ctx).unwrap();
        assert!(r2.reply.contains("already in progress"));
        assert!(r2.reply.contains("lena"));
        assert!(r2.after_send.is_none());

        run_after_send(after, &mut ctx);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(crate::lifecycle_lock::lifecycle_lock_holder().is_none());
        let record = crate::lifecycle_broadcast::read_pending_lifecycle(&marker).unwrap();
        assert_eq!(record.command, "/restart");
        assert_eq!(record.origin_persona, "lena");
        // single-persona /restart still records the origin for the post-restart line
        assert_eq!(record.personas, vec!["lena".to_string()]);
    }

    /// No seam set: the heads-up goes to the sibling's real relay, before the
    /// restart.
    #[test]
    fn restart_warns_a_phantomchat_sibling_over_its_own_relay() {
        let _serial = crate::lifecycle_lock::TEST_SERIAL
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::lifecycle_lock::reset_lifecycle_lock();

        let (_d, mem) = temp_memory();
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join(".pending-lifecycle.json");
        let mut cfg = config_at(dir.path().join("c.toml"), dir.path().join("personas"));
        let relay = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        relay.set_nonblocking(true).unwrap();
        let (kai, owner) = (nostr::Keys::generate(), nostr::Keys::generate());
        let accounts = [LifecycleAccount::Phantomchat {
            persona: "kai".into(),
            secret_key: kai.secret_key().to_secret_bytes().to_vec(),
            relays: vec![format!("ws://{}", relay.local_addr().unwrap())],
            recipient_hexes: vec![owner.public_key().to_hex()],
        }];
        let running = vec!["lena".to_string(), "kai".to_string()];
        let dialled = std::cell::Cell::new(false);
        let mut restart = || {
            dialled.set(relay.accept().is_ok());
            Ok(())
        };
        let mut h = default_chain();
        let mut ctx = base_ctx(&mem, &mut h);
        ctx.persona = "lena".into();
        ctx.config = Some(&mut cfg);
        ctx.running_personas = Some(&running);
        ctx.lifecycle_accounts = Some(&accounts);
        ctx.pending_lifecycle_path = Some(&marker);
        ctx.restart = Some(&mut restart);
        let r = run("/restart", &mut ctx).unwrap();
        run_after_send(r.after_send.unwrap(), &mut ctx);
        assert!(dialled.get());
    }

    #[test]
    fn restart_uses_the_injected_restart_seam_when_set() {
        let _serial = crate::lifecycle_lock::TEST_SERIAL
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::lifecycle_lock::reset_lifecycle_lock();

        let (_d, mem) = temp_memory();
        let mut h = default_chain();
        let mut restarted = 0u32;
        {
            let mut restart = || {
                restarted += 1;
                Ok(())
            };
            let mut ctx = base_ctx(&mem, &mut h);
            ctx.restart = Some(&mut restart);
            let r = run("/restart", &mut ctx).unwrap();
            run_after_send(r.after_send.unwrap(), &mut ctx);
        }
        assert_eq!(restarted, 1);
    }

    #[test]
    fn a_lifecycle_command_that_bounces_nothing_releases_the_lock() {
        let _serial = crate::lifecycle_lock::TEST_SERIAL
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::lifecycle_lock::reset_lifecycle_lock();

        let dir = tempfile::tempdir().unwrap();
        let mem_dir = tempfile::tempdir().unwrap();
        let mem = store::open(&mem_dir.path().join("memory.sqlite")).unwrap();
        let mut cfg = config_at(dir.path().join("c.toml"), dir.path().join("personas"));
        let mut h = default_chain();
        let mut deps = NoTargetDeps;
        let mut ctx = base_ctx(&mem, &mut h);
        ctx.config = Some(&mut cfg);
        ctx.update_deps = Some(&mut deps);
        let r = run("/update", &mut ctx).unwrap();
        assert!(r.reply.contains("can't self-update"));
        assert!(crate::lifecycle_lock::lifecycle_lock_holder().is_none());
    }

    #[test]
    fn lifecycle_commands_warn_the_other_personas_and_record_them() {
        let _serial = crate::lifecycle_lock::TEST_SERIAL
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::lifecycle_lock::reset_lifecycle_lock();

        let dir = tempfile::tempdir().unwrap();
        let mem_dir = tempfile::tempdir().unwrap();
        let mem = store::open(&mem_dir.path().join("memory.sqlite")).unwrap();
        let marker = dir.path().join(".pending-lifecycle.json");
        let mut cfg = config_at(dir.path().join("c.toml"), dir.path().join("personas"));
        cfg.default_persona = "robbie".into();
        cfg.autostart_personas = Some(vec!["lena".into(), "kai".into()]);
        cfg.channels = serde_json::json!({
            "telegram": {"token": "tok-robbie", "allowedUserIds": [1]},
            "telegramPersonas": {
                "lena": {"token": "tok-lena", "allowedUserIds": [1]},
                "kai": {"token": "tok-kai", "allowedUserIds": [1]}
            }
        });
        let running = vec!["robbie".to_string(), "lena".to_string(), "kai".to_string()];
        type SentLog = Arc<std::sync::Mutex<Vec<(String, Vec<String>)>>>;
        let sent: SentLog = Arc::new(std::sync::Mutex::new(Vec::new()));
        struct FakeTransport {
            token: String,
            log: SentLog,
        }
        impl crate::lifecycle_broadcast::TelegramTransport for FakeTransport {
            fn send_message(&self, chat_id: &str, text: &str) -> Result<(), String> {
                self.log.lock().unwrap().push((
                    self.token.clone(),
                    vec![chat_id.to_string(), text.to_string()],
                ));
                Ok(())
            }
        }
        let log_for_factory = Arc::clone(&sent);
        let factory = move |token: &str| -> Result<
            Box<dyn crate::lifecycle_broadcast::TelegramTransport>,
            String,
        > {
            Ok(Box::new(FakeTransport {
                token: token.to_string(),
                log: Arc::clone(&log_for_factory),
            }))
        };

        let mut h = default_chain();
        let mut restarted = 0u32;
        {
            let mut restart = || {
                restarted += 1;
                Ok(())
            };
            let mut ctx = base_ctx(&mem, &mut h);
            ctx.persona = "lena".into();
            ctx.config = Some(&mut cfg);
            ctx.running_personas = Some(&running);
            ctx.pending_lifecycle_path = Some(&marker);
            ctx.create_telegram_transport = Some(Arc::new(factory));
            ctx.restart = Some(&mut restart);
            let r = run("/restart", &mut ctx).unwrap();
            assert!(
                sent.lock().unwrap().is_empty(),
                "nothing sent before the restart"
            );
            run_after_send(r.after_send.unwrap(), &mut ctx);
        }
        assert_eq!(restarted, 1);
        let mut tokens: Vec<String> = sent
            .lock()
            .unwrap()
            .iter()
            .map(|(t, _)| t.clone())
            .collect();
        tokens.sort();
        assert_eq!(
            tokens,
            vec!["tok-kai".to_string(), "tok-robbie".to_string()]
        );
        let record = crate::lifecycle_broadcast::read_pending_lifecycle(&marker).unwrap();
        assert_eq!(record.command, "/restart");
        assert_eq!(record.origin_persona, "lena");
        let mut personas = record.personas.clone();
        personas.sort();
        assert_eq!(
            personas,
            vec!["kai".to_string(), "lena".to_string(), "robbie".to_string()]
        );
        // the heads-up names the origin persona
        let text = sent.lock().unwrap()[0].1[1].clone();
        assert!(text.contains("lena"));
    }

    #[test]
    fn restart_does_not_warn_or_use_the_service_control_when_embedded() {
        let _serial = crate::lifecycle_lock::TEST_SERIAL
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::lifecycle_lock::reset_lifecycle_lock();

        let (_d, mem) = temp_memory();
        let mut h = default_chain();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut control = StubControl {
            restarted: Arc::clone(&calls),
        };
        let mut ctx = base_ctx(&mem, &mut h);
        ctx.embedded = true;
        ctx.service_control = Some(&mut control);
        let r = run("/restart", &mut ctx).unwrap();
        assert!(r
            .reply
            .contains("isn't available in the app's built-in phantombot"));
        assert!(r.after_send.is_none());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    // ------------------------------------------------------------- /chattiness

    #[test]
    fn chattiness_usage_toggles_clears_and_writes_the_standing_default() {
        let dir = tempfile::tempdir().unwrap();
        in_own_state(&dir, || {
            let (_d, mem) = temp_memory();
            let mut h = default_chain();

            // bare /chattiness shows usage
            let mut ctx = base_ctx(&mem, &mut h);
            let r = run("/chattiness", &mut ctx).unwrap();
            assert!(r.reply.contains("usage: /chattiness on|off|default"));

            let r = run("/chattiness off", &mut ctx).unwrap();
            assert!(r.reply.contains("OFF for this chat"));
            assert_eq!(
                crate::turn::chattiness::get_chattiness_override("phantom", "telegram:42").unwrap(),
                Some(crate::turn::chattiness::ChattinessMode::Off)
            );
            let r = run("/chattiness on", &mut ctx).unwrap();
            assert!(r.reply.contains("ON for this chat"));
            let r = run("/chattiness default", &mut ctx).unwrap();
            assert!(r.reply.contains("standing default"));
            assert_eq!(
                crate::turn::chattiness::get_chattiness_override("phantom", "telegram:42").unwrap(),
                None
            );

            // <on|off> default writes config.toml + clears this chat's override
            let mut cfg = config_at(dir.path().join("config.toml"), dir.path().join("personas"));
            let mut ctx2 = base_ctx(&mem, &mut h);
            ctx2.config = Some(&mut cfg);
            let _ = run("/chattiness on", &mut ctx2).unwrap();
            let r = run("/chattiness off default", &mut ctx2).unwrap();
            assert!(r.reply.contains("OFF everywhere"));
            let toml = read_config_toml(&dir.path().join("config.toml")).unwrap();
            assert_eq!(toml.get("chattiness"), Some(&toml::Value::Boolean(false)));
            assert_eq!(
                crate::turn::chattiness::get_chattiness_override("phantom", "telegram:42").unwrap(),
                None
            );

            let r = run("/chattiness maybe default", &mut ctx2).unwrap();
            assert!(r.reply.contains("usage:"));

            // bare `/chattiness on default` writes true
            let r = run("/chattiness on default", &mut ctx2).unwrap();
            assert!(r.reply.contains("ON everywhere"));
            let toml = read_config_toml(&dir.path().join("config.toml")).unwrap();
            assert_eq!(toml.get("chattiness"), Some(&toml::Value::Boolean(true)));

            // without config, `<on|off> default` fails loud
            let mut ctx3 = base_ctx(&mem, &mut h);
            let r = run("/chattiness off default", &mut ctx3).unwrap();
            assert!(r.reply.contains("didn't pass config"));
        });
    }

    #[test]
    fn chattiness_set_default_updates_the_live_config_for_override_less_chats() {
        let dir = tempfile::tempdir().unwrap();
        in_own_state(&dir, || {
            let (_d, mem) = temp_memory();
            let mut h = default_chain();
            let mut cfg = config_at(dir.path().join("config.toml"), dir.path().join("personas"));
            cfg.chattiness = Some(true);
            {
                let mut ctx = base_ctx(&mem, &mut h);
                ctx.config = Some(&mut cfg);
                let r = run("/chattiness off default", &mut ctx).unwrap();
                assert!(r.reply.contains("OFF everywhere"));
            }
            // the live Config object was mutated in place
            assert_eq!(cfg.chattiness, Some(false));
            assert!(!crate::turn::chattiness::resolve_narration_enabled(
                "phantom",
                "telegram:99",
                cfg.chattiness.unwrap()
            )
            .unwrap());
        });
    }

    // ------------------------------------------------------------------- /coder

    #[test]
    fn coder_reports_inactive_without_a_coding_model_and_switches_otherwise() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("coder-state.json");
        std::env::set_var("PHANTOMBOT_CODER_SWAP_STATE", &state);
        let (_d, mem) = temp_memory();
        let mut h = default_chain();

        // no config → inactive
        let mut ctx = base_ctx(&mem, &mut h);
        let r = run("/coder on", &mut ctx).unwrap();
        assert!(r.reply.contains("coding brain: inactive"));
        let r = run("/coder wat", &mut ctx).unwrap();
        assert!(r.reply.contains("usage: /coder on|off|default"));

        // with a distinct coding model configured
        let mut cfg = config_at(dir.path().join("config.toml"), dir.path().join("personas"));
        cfg.harnesses.pi.routing = Some(PiRouting {
            primary_model: Some("gpt-5".into()),
            coding_model: Some("qwen-coder".into()),
            ..Default::default()
        });
        {
            let mut ctx2 = base_ctx(&mem, &mut h);
            ctx2.config = Some(&mut cfg);
            let r = run("/coder on", &mut ctx2).unwrap();
            assert!(r.reply.contains("forced ON for this chat"));
            let r = run("/coder off", &mut ctx2).unwrap();
            assert!(r.reply.contains("forced OFF for this chat"));
            let r = run("/coder default", &mut ctx2).unwrap();
            assert!(r.reply.contains("reset to auto"));
        }

        // the same model as the primary counts as inactive
        cfg.harnesses.pi.routing = Some(PiRouting {
            primary_model: Some("same".into()),
            coding_model: Some("same".into()),
            ..Default::default()
        });
        {
            let mut ctx2 = base_ctx(&mem, &mut h);
            ctx2.config = Some(&mut cfg);
            let r = run("/coder", &mut ctx2).unwrap();
            assert!(r.reply.contains("coding brain: inactive"));
        }
        std::env::remove_var("PHANTOMBOT_CODER_SWAP_STATE");
    }

    // ------------------------------------------------------------------- /model

    #[test]
    fn model_shows_usage_lists_and_guidance() {
        let (_d, mem) = temp_memory();
        let mut h: Vec<Arc<dyn Harness>> =
            vec![stub_model("pi", true, "deepseek-v3", Some("openrouter"))];
        let mut ctx = base_ctx(&mem, &mut h);
        let r = run("/model", &mut ctx).unwrap();
        assert!(r.reply.contains("pi primary: deepseek-v3"));
        assert!(r.reply.contains("openrouter"));
        let r = run("/model coding", &mut ctx).unwrap();
        assert!(r.reply.contains("usage: /model"));
        let r = run("/model opus", &mut ctx).unwrap();
        assert!(r.reply.contains("didn't pass config"));

        // claude alias guidance
        let mut h2: Vec<Arc<dyn Harness>> = vec![stub("claude")];
        let mut ctx2 = base_ctx(&mem, &mut h2);
        let r = run("/model list", &mut ctx2).unwrap();
        assert!(r.reply.contains("opus, sonnet, haiku"));

        // a named instance's declared harness type wins over the id
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config_at(dir.path().join("c.toml"), dir.path().join("personas"));
        let mut instances = BTreeMap::new();
        instances.insert(
            "pi-codex".to_string(),
            HarnessInstance {
                kind: "codex".into(),
                bin: "codex".into(),
                routing: None,
                max_old_space_mb: None,
            },
        );
        cfg.harnesses.instances = Some(instances);
        let mut h3: Vec<Arc<dyn Harness>> = vec![stub("pi-codex")];
        let mut ctx3 = base_ctx(&mem, &mut h3);
        ctx3.config = Some(&mut cfg);
        let r = run("/model list", &mut ctx3).unwrap();
        assert!(r.reply.contains("codex picks its default model"));
    }

    #[test]
    fn model_list_runs_pi_through_the_runner_seam_and_filters() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config_at(dir.path().join("c.toml"), dir.path().join("personas"));
        cfg.harnesses.pi.bin = "pi".into();
        let mut h: Vec<Arc<dyn Harness>> = vec![stub_model("pi", true, "m", Some("openrouter"))];

        struct FakeRunner {
            seen: Vec<Vec<String>>,
        }
        impl PiModelsRunner for FakeRunner {
            fn run(
                &mut self,
                bin: &[&str],
                _extra_env: Option<&BTreeMap<String, String>>,
            ) -> Result<PiModelsOutput, String> {
                self.seen.push(bin.iter().map(|s| s.to_string()).collect());
                Ok(PiModelsOutput {
                    exit_code: 0,
                    stdout: "provider model context max-out thinking images\nopenrouter deepseek-v3 128000 8192 yes no\nopenai gpt-5 128000 8192 yes yes\n".into(),
                })
            }
        }
        let mut runner = FakeRunner { seen: Vec::new() };
        let m = mem(&dir);
        let mut ctx = base_ctx(&m, &mut h);
        ctx.config = Some(&mut cfg);
        ctx.pi_models_runner = Some(&mut runner);
        let r = run("/model list", &mut ctx).unwrap();
        assert_eq!(
            r.reply,
            "models (1, provider: openrouter):\nopenrouter/deepseek-v3"
        );
        drop(ctx);
        assert_eq!(runner.seen, vec![vec!["pi".to_string()]]);
    }

    #[test]
    fn a_native_brains_model_list_is_its_providers_own_with_the_personas_key() {
        type Call = (String, Option<String>);
        struct Fake(Vec<Call>);
        impl ModelCatalogFetcher for Fake {
            fn fetch_json(
                &mut self,
                url: &str,
                headers: &[(String, String)],
            ) -> Result<Value, String> {
                let auth = headers.iter().find(|(k, _)| k == "Authorization");
                self.0.push((url.into(), auth.map(|(_, v)| v.clone())));
                Ok(serde_json::json!({ "data": [{ "id": "big" }, { "id": "small" }] }))
            }
        }
        let dir = tempfile::tempdir().unwrap();
        in_own_state(&dir, || {
            let personas = dir.path().join("data").join("phantombot").join("personas");
            let mut cfg = config_at(dir.path().join("c.toml"), personas.clone());
            cfg.harnesses.pi.routing = Some(crate::config::PiRouting {
                provider: Some("openai-compatible".into()),
                base_url: Some("http://models.test/v1".into()),
                ..Default::default()
            });
            std::fs::create_dir_all(personas.join("lena")).unwrap();
            let vault = crate::vault::resolve::open_or_create(&personas.join("lena")).unwrap();
            vault.set("PHANTOMBOT_PI_API_KEY", "lenas-key").unwrap();
            let m = mem(&dir);
            let mut h: Vec<Arc<dyn Harness>> =
                vec![stub_model("native", true, "big", Some("openai-compatible"))];
            let mut fake = Fake(Vec::new());
            let mut ctx = base_ctx(&m, &mut h);
            ctx.persona = "lena".into();
            ctx.config = Some(&mut cfg);
            ctx.model_catalog = Some(&mut fake);
            let r = run("/model list small", &mut ctx).unwrap();
            assert_eq!(
                r.reply,
                "models (1, provider: openai-compatible):\nopenai-compatible/small"
            );
            drop(ctx);
            assert_eq!(
                fake.0,
                vec![(
                    "http://models.test/v1/models".to_string(),
                    Some("Bearer lenas-key".to_string())
                )]
            );
        });
    }

    /// Tests run side by side: state files must not come from the process env.
    fn in_own_state<T>(dir: &tempfile::TempDir, run: impl FnOnce() -> T) -> T {
        let at = |name: &str| dir.path().join(name).display().to_string();
        let scope = crate::engine_scope::EngineScope {
            config_home: at("config"),
            data_home: at("data"),
            state_home: at("state"),
            log_sink: None,
            persona: None,
        };
        crate::engine_scope::run_in_engine_scope(scope, run)
    }

    fn mem(dir: &tempfile::TempDir) -> store::SqliteMemoryStore {
        store::open(&dir.path().join("memory.sqlite")).unwrap()
    }

    #[test]
    fn model_set_writes_config_and_schedules_a_restart_and_rejects_bad_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config_at(dir.path().join("config.toml"), dir.path().join("personas"));
        let mut h: Vec<Arc<dyn Harness>> = vec![stub_model("native", true, "old-model", None)];
        let _mem_dir = tempfile::tempdir().unwrap();
        let m = mem(&_mem_dir);
        let mut ctx = base_ctx(&m, &mut h);
        ctx.config = Some(&mut cfg);
        let r = run("/model deepseek-v3", &mut ctx).unwrap();
        assert!(r.reply.contains("native primary model → deepseek-v3"));
        assert!(r.reply.contains("restarting"));
        assert!(matches!(r.after_send, Some(AfterSend::ModelRestart)));
        let toml = read_config_toml(&dir.path().join("config.toml")).unwrap();
        let got = toml
            .get("harnesses")
            .and_then(|h| h.get("pi"))
            .and_then(|p| p.get("routing"))
            .and_then(|r| r.get("primary_model"));
        assert_eq!(got, Some(&toml::Value::String("deepseek-v3".into())));
        drop(ctx);
        std::env::remove_var("PHANTOMBOT_PRIMARY_MODEL");

        // claude rejects a typo'd alias without writing anything
        let dir2 = tempfile::tempdir().unwrap();
        let mut cfg2 = config_at(
            dir2.path().join("config.toml"),
            dir2.path().join("personas"),
        );
        let mut h2: Vec<Arc<dyn Harness>> = vec![stub("claude")];
        let mut ctx2 = base_ctx(&m, &mut h2);
        ctx2.config = Some(&mut cfg2);
        let r = run("/model opys", &mut ctx2).unwrap();
        assert!(r.reply.contains("unknown claude alias"));
        assert!(r.after_send.is_none());
        let toml2 = read_config_toml(&dir2.path().join("config.toml")).unwrap();
        assert!(toml2.get("harnesses").is_none());
    }

    #[test]
    fn model_set_in_a_non_default_personas_chat_writes_that_personas_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config_at(dir.path().join("config.toml"), dir.path().join("personas"));
        let mut h: Vec<Arc<dyn Harness>> = vec![stub_model("native", true, "old-model", None)];
        let _mem_dir = tempfile::tempdir().unwrap();
        let m = mem(&_mem_dir);
        let mut ctx = base_ctx(&m, &mut h);
        ctx.persona = "lena".into();
        ctx.config = Some(&mut cfg);
        let r = run("/model deepseek-v3", &mut ctx).unwrap();
        assert!(r.reply.contains("native primary model → deepseek-v3"));
        let persona_toml =
            read_config_toml(&dir.path().join("personas").join("lena").join("config.toml"))
                .unwrap();
        let got = persona_toml
            .get("harnesses")
            .and_then(|h| h.get("pi"))
            .and_then(|p| p.get("routing"))
            .and_then(|r| r.get("primary_model"));
        assert_eq!(got, Some(&toml::Value::String("deepseek-v3".into())));
        let host_toml = read_config_toml(&dir.path().join("config.toml")).unwrap();
        assert!(host_toml.is_empty());
        std::env::remove_var("PHANTOMBOT_PRIMARY_MODEL_LENA");
    }

    // ------------------------------------------------------------- model window

    #[test]
    fn nominal_context_window_matches_ts() {
        assert_eq!(nominal_context_window("claude"), 200_000);
        assert_eq!(nominal_context_window("pi"), 64_000);
        assert_eq!(nominal_context_window("unknown"), 128_000);
        assert_eq!(nominal_context_window("pi-codex"), 64_000);
    }
}

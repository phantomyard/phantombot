//! `task add` — R2, behind `PHANTOMYARD_CONTRACT_ROUTE=tasks` (#861).
//!
//! Only the refusal gates are taken here: a `--trusted` or `--group` request
//! from a caller that may not make one fails BEFORE anything is written, so
//! Rust can answer it exactly (src/cli/task.ts#trustedAddRefusal /
//! #groupAddRefusal) without owning the rest of `runTaskAdd`. Everything that
//! would create a row is still TypeScript's until R9.
//!
//! Order matches `runTaskAdd`: persona resolution (rows only ever go to a
//! persona that exists), then the store is opened, then the `--silent`
//! warning, then the empty `--command` check, then the two refusals. A
//! refusal that lets the caller through is NOT answered here — the command
//! goes to TypeScript, so nothing may have been printed when we return `None`.

use crate::memory::config;
use crate::tasks::store;
use crate::vault::{err, parse, resolve};

const COMMAND_TASK_ENV_VAR: &str = "PHANTOMBOT_COMMAND_TASK";

const SILENT_WARNING: &str = "warning: --silent is deprecated and now a no-op. \
Scheduled task fires are silent by default; call \
`phantombot notify` from inside the task prompt if you \
want the user notified.\n";

/// Why `--trusted` is refused for this caller, or `None` when allowed.
fn trusted_add_refusal(command: Option<&str>) -> Option<String> {
    if command.is_some() {
        return Some(
            "--trusted applies to agent tasks only; a command task already runs on the host."
                .into(),
        );
    }
    if std::env::var_os("PHANTOMBOT_SECURITY_SESSION").is_some() {
        return Some("--trusted refused: this is a sandboxed turn.".into());
    }
    if std::env::var_os(COMMAND_TASK_ENV_VAR).is_some() {
        return Some("--trusted refused: a command task cannot create trusted tasks.".into());
    }
    if in_untrusted_turn() {
        return Some(
            "--trusted refused: only a trusted turn or the owner's own shell can create a trusted task."
                .into(),
        );
    }
    None
}

/// Why `--group` is refused for this caller, or `None` when allowed.
fn group_add_refusal(command: Option<&str>) -> Option<String> {
    if command.is_some() {
        return Some(
            "--group applies to agent tasks only; a command task's fire posts nothing into a group."
                .into(),
        );
    }
    if std::env::var_os("PHANTOMBOT_SECURITY_SESSION").is_some() {
        return Some("--group refused: this is a sandboxed turn.".into());
    }
    if std::env::var_os(COMMAND_TASK_ENV_VAR).is_some() {
        return Some("--group refused: a command task cannot bind a group delivery.".into());
    }
    if in_untrusted_turn() {
        return Some(
            "--group refused: only a trusted turn or the owner's own shell can bind a task to a group."
                .into(),
        );
    }
    None
}

/// `inTurn && env.PHANTOMBOT_TRUSTED !== "1"`.
fn in_untrusted_turn() -> bool {
    let non_empty = |name: &str| {
        std::env::var(name)
            .map(|v| !crate::js::trim(&v).is_empty())
            .unwrap_or(false)
    };
    let in_turn = non_empty("PHANTOMBOT_TURN_ID") || non_empty("PHANTOMBOT_CONVERSATION");
    let trusted = std::env::var("PHANTOMBOT_TRUSTED").map(|v| v == "1").unwrap_or(false);
    in_turn && !trusted
}

/// `task add <prompt> <description> [schedule] [flags]`: `Some(exit)` when a
/// refusal or pre-write validation error is certain, `None` for TypeScript.
pub fn run(rest: &[String]) -> Option<i32> {
    let a = parse(
        rest,
        3,
        &[
            "schedule",
            "in",
            "at",
            "every",
            "until",
            "count",
            "for",
            "command",
            "secret",
            "group",
            "persona",
        ],
        &["count"],
        &["silent", "trusted", "replace", "force-long-running"],
    )?;
    // prompt + description are required positionals; citty prints usage for
    // anything else, which stays TypeScript's.
    if a.positionals.len() < 2 {
        return None;
    }

    // --- resolveTaskPersona(config, input.persona, err, { requireDir: true })
    let host = resolve::host()?;
    let cfg = config::resolve(&host)?;
    let persona = match a.value("persona") {
        Some(p) => {
            let dir = host.personas_dir.join(p);
            if !resolve::plain_name(p) {
                return None;
            }
            if !dir.is_dir() {
                if dir.exists() {
                    return None; // existsSync true for a file: TS decides
                }
                err(&format!("no persona '{p}' at {}\n", dir.display()));
                return Some(2);
            }
            p.to_string()
        }
        None => host
            .env_persona
            .clone()
            .unwrap_or_else(|| host.default_persona.clone()),
    };
    let dir = host.personas_dir.join(&persona);
    if !dir.is_dir() {
        if dir.exists() || !resolve::plain_name(&persona) {
            return None;
        }
        err(&format!(
            "default persona '{persona}' does not exist at {} — pass --persona or run 'phantombot persona switch'\n",
            dir.display()
        ));
        return Some(2);
    }

    // --- the store is opened before any refusal (runTaskAdd).
    let _store = store::open_write(&cfg.memory_db)?;

    // --- every terminal answer this module owns, in runTaskAdd's order.
    let command = a.value("command");
    let mut buf = String::new();
    if a.has("silent") {
        buf.push_str(SILENT_WARNING);
    }
    if command.map(|c| crate::js::trim(c).is_empty()).unwrap_or(false) {
        buf.push_str("--command cannot be empty.\n");
        err(&buf);
        return Some(2);
    }
    if a.has("trusted") {
        if let Some(refusal) = trusted_add_refusal(command) {
            buf.push_str(&refusal);
            buf.push('\n');
            err(&buf);
            return Some(2);
        }
    }
    if a.value("group").is_some() {
        if let Some(refusal) = group_add_refusal(command) {
            buf.push_str(&refusal);
            buf.push('\n');
            err(&buf);
            return Some(2);
        }
    }
    // Nothing certain here: a permitted or unvalidated add is TypeScript's.
    // Nothing has been printed, so returning None leaves its output clean.
    None
}

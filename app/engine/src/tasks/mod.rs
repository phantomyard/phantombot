//! `phantombot task list|show|log` (src/cli/task.ts), ported read-only
//! (#852 tasks, T1; invariant 104), with the command tree, help, usage
//! errors and parser in Rust since R7 (`crate::cli`), and R2's writes
//! (`cancel`, `add`) behind `PHANTOMYARD_CONTRACT_ROUTE=tasks` (#861).
//!
//! The tasks and task_runs tables live in memory.sqlite. Reads happen when the
//! file carries exactly the schema version this build knows ([`crate::memdb`])
//! and is already in WAL mode, so opening it the way TypeScript does would
//! change nothing.
//!
//! Taken: `task list` with `--all` and `--persona <name>`, `task show <id>`,
//! `task log <id>`. Everything else goes to the TypeScript engine: other forms
//! and `--help`; a config TypeScript would warn about; a missing database or
//! one TypeScript would migrate; `--persona` naming no persona dir (its error
//! text is TypeScript's); and any row Rust cannot print byte for byte the
//! same ([`store`]): a time that is not the engine's own ISO form, a claim or
//! secrets cell that is not plain JSON, a number past 2^53, a tie in the sort
//! order SQLite may break differently, and every local time `formatLocal`
//! would print in a zone Rust does not name with certainty
//! ([`crate::localtime`]).

mod add;
pub(crate) mod dispatch;
pub(crate) mod format;
pub(crate) mod run_tick;
mod selftest;
mod store;
pub(crate) mod tick;
pub(crate) mod tick_entry;
pub(crate) mod wake;

use std::cell::RefCell;

use crate::cli::{self, ArgDef, ArgKind, CommandDef, Parent, Parsed, RawStr};
use crate::memory::config;
use crate::vault::{err, out, resolve};
use crate::version;

const HAND_OVER: i32 = i32::MIN;

thread_local! {
    /// The raw argv of the `task` invocation being dispatched, kept for the
    /// R2 write handlers (`add`, `cancel`), which parse with the
    /// mri-compatible parser.
    static RAW_ARGS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

pub fn run(args: &[String]) -> Option<i32> {
    // R2's writes still parse their flags with the mri-compatible parser, so
    // the handlers read the args back from here; help, usage errors and the
    // rest of the tree go through the citty-compatible cli module.
    RAW_ARGS.with(|r| *r.borrow_mut() = args.to_vec());
    let code = cli::run_command(
        &TASK,
        args,
        Some(Parent {
            name: "phantombot",
            version: Some(version::VERSION),
        }),
    );
    if code == HAND_OVER {
        None
    } else {
        Some(code)
    }
}

/// The R2 writes without the `PHANTOMYARD_CONTRACT_ROUTE=tasks` gate
/// (`cancel`, `add`): what the `pbot_task` tool runner calls through
/// [`crate::pbot_runner`]. The CLI front door keeps its gate until R9.
/// `sub` is the subcommand, `rest` its arguments (without the subcommand).
pub(crate) fn native_write(sub: &str, rest: &[String]) -> Option<i32> {
    match sub {
        "cancel" => cancel(rest),
        "add" => add::run(rest),
        _ => None,
    }
}

fn open() -> Option<(resolve::Host, store::Store)> {
    let host = resolve::host()?;
    let cfg = config::resolve(&host)?;
    let st = store::open(&cfg.memory_db)?;
    Some((host, st))
}

fn open_write() -> Option<(resolve::Host, store::Store)> {
    let host = resolve::host()?;
    let cfg = config::resolve(&host)?;
    let st = store::open_write(&cfg.memory_db)?;
    Some((host, st))
}

/// A task id as `Number(args.id)` reads it when it is plain decimal digits
/// (leading zeros read the same); anything else is TypeScript's to coerce.
fn parse_id(s: &str) -> Option<i64> {
    if s.is_empty() || s.len() > 15 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// `task cancel <id>`: `TaskStore.cancel` — `active = 0`, 0 on a hit and 1
/// when no row matched (already inactive counts as a hit).
fn cancel(rest: &[String]) -> Option<i32> {
    // forwardToSandboxSession: a sandboxed turn's cancel is forwarded to its
    // broker, never run here.
    if std::env::var_os("PHANTOMBOT_SECURITY_SESSION").is_some() {
        return None;
    }
    let [id] = rest else { return None };
    let id = parse_id(id)?;
    let (_host, st) = open_write()?;
    if st.cancel(id)? {
        out(&format!("task {id} cancelled\n"));
        Some(0)
    } else {
        err(&format!("task {id} not found (or already inactive)\n"));
        Some(1)
    }
}

fn list_run(p: &Parsed) -> i32 {
    let persona = match p.str_value("persona") {
        RawStr::Other => return HAND_OVER,
        RawStr::Absent => None,
        RawStr::Str(s) => {
            // A numeric-looking name is left to TypeScript, as before.
            let t = crate::js::trim(s);
            if !t.is_empty() && t.parse::<f64>().is_ok() {
                return HAND_OVER;
            }
            Some(s.to_string())
        }
    };
    let include_inactive = p.truthy("all");
    let (host, st) = match open() {
        Some(v) => v,
        None => return HAND_OVER,
    };
    let persona = match persona {
        // An explicit persona must exist; the error text is TypeScript's.
        Some(p) => {
            if !resolve::plain_name(&p) || !host.personas_dir.join(&p).is_dir() {
                return HAND_OVER;
            }
            p
        }
        None => host
            .env_persona
            .clone()
            .unwrap_or_else(|| host.default_persona.clone()),
    };
    if !resolve::plain_name(&persona) {
        return HAND_OVER;
    }
    let tasks = match st.list(&persona, include_inactive) {
        Some(v) => v,
        None => return HAND_OVER,
    };
    if tasks.is_empty() {
        out(&format!("(no tasks for persona '{persona}')\n"));
        return 0;
    }
    let me = match format::hostname() {
        Some(m) => m,
        None => return HAND_OVER,
    };
    let mut text = String::new();
    for t in &tasks {
        match format::one_line(t, &me) {
            Some(line) => {
                text.push_str(&line);
                text.push('\n');
            }
            None => return HAND_OVER,
        }
    }
    out(&text);
    0
}

/// `show <id>` and `log <id>`.
fn one_run(p: &Parsed, with_runs: bool) -> i32 {
    let RawStr::Str(id) = p.str_value("id") else {
        return HAND_OVER;
    };
    // `Number(args.id)`: plain decimal digits only (leading zeros read the
    // same); anything else is TypeScript's to coerce.
    if id.is_empty() || id.len() > 15 || !id.bytes().all(|b| b.is_ascii_digit()) {
        return HAND_OVER;
    }
    let id: i64 = match id.parse().ok() {
        Some(n) => n,
        None => return HAND_OVER,
    };
    let (_host, st) = match open() {
        Some(v) => v,
        None => return HAND_OVER,
    };
    let Some(t) = st.get(id) else {
        return HAND_OVER;
    };
    let Some(t) = t else {
        err(&format!("task {id} not found\n"));
        return 1;
    };
    let mut text = match format::full(&t) {
        Some(s) => s,
        None => return HAND_OVER,
    };
    if with_runs {
        let runs = match st.runs(id) {
            Some(r) => r,
            None => return HAND_OVER,
        };
        text.push('\n');
        if runs.is_empty() {
            text.push_str("(no runs yet)\n");
        } else {
            text.push_str(&format!("--- {} most recent runs ---\n", runs.len()));
            for r in &runs {
                match format::run(r) {
                    Some(line) => {
                        text.push_str(&line);
                        text.push('\n');
                    }
                    None => return HAND_OVER,
                }
            }
        }
    }
    out(&text);
    0
}

fn list_handler(p: &Parsed) -> i32 {
    list_run(p)
}
fn show_handler(p: &Parsed) -> i32 {
    one_run(p, false)
}
fn log_handler(p: &Parsed) -> i32 {
    one_run(p, true)
}
fn raw_rest() -> Vec<String> {
    RAW_ARGS.with(|r| {
        r.borrow()
            .split_first()
            .map(|(_, rest)| rest.to_vec())
            .unwrap_or_default()
    })
}

fn cancel_handler(_p: &Parsed) -> i32 {
    // R2 writes are not live until R9: the front door routes them to Rust
    // only under the contract runner's gate (app/PLAN.md).
    if !crate::contract_route("tasks") {
        return HAND_OVER;
    }
    match cancel(&raw_rest()) {
        Some(code) => code,
        None => HAND_OVER,
    }
}

fn add_handler(_p: &Parsed) -> i32 {
    if !crate::contract_route("tasks") {
        return HAND_OVER;
    }
    match add::run(&raw_rest()) {
        Some(code) => code,
        None => HAND_OVER,
    }
}

fn selftest_handler(_p: &Parsed) -> i32 {
    if !crate::contract_route("tasks") {
        return HAND_OVER;
    }
    match selftest::run(&raw_rest()) {
        Some(code) => code,
        None => HAND_OVER,
    }
}

const ADD_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "prompt",
        kind: ArgKind::Positional,
        required: true,
        description: "Prompt to fire at the scheduled time.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "description",
        kind: ArgKind::Positional,
        required: true,
        description: "Human-readable label shown by `task list`.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "schedule",
        kind: ArgKind::String,
        required: false,
        description: "5-field cron expression (legacy recurring). Prefer --every.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "in",
        kind: ArgKind::String,
        required: false,
        description: "Fire once after this duration (e.g. 10m, 5h, 2d).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "at",
        kind: ArgKind::String,
        required: false,
        description: "Fire once at this absolute time (ISO 8601).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "every",
        kind: ArgKind::String,
        required: false,
        description: "Recurring interval (e.g. 1h, 30m, 2d, 1w).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "until",
        kind: ArgKind::String,
        required: false,
        description: "Optional expiry date for recurring tasks (ISO 8601). Without one, the task runs forever and self-polices at each fire.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "count",
        kind: ArgKind::String,
        required: false,
        description: "Optional max number of runs for recurring tasks.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "for",
        kind: ArgKind::String,
        required: false,
        description: "Optional expiry duration for recurring tasks (e.g. 30d).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "silent",
        kind: ArgKind::Boolean,
        required: false,
        description: "DEPRECATED — no-op. Scheduled task fires are silent by default; use `phantombot notify` inside the task prompt to surface anything to the user.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "command",
        kind: ArgKind::String,
        required: false,
        description: "Run this shell command directly at fire time instead of invoking the harness. Use for cheap pollers/integrations; call `phantombot ask` to wake the agent or `phantombot notify` only when something is new.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "secret",
        kind: ArgKind::String,
        required: false,
        description: "Expose this env var to the command. Repeat for each secret; command tasks do not inherit the full Phantombot env.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "trusted",
        kind: ArgKind::Boolean,
        required: false,
        description: "Run each fire as a TRUSTED turn (no threat judge, no sandbox, full host access). Agent tasks only; accepted from a trusted turn or the owner's shell, refused from pollers and sandboxed turns.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "group",
        kind: ArgKind::String,
        required: false,
        description: "Bind the task to a PhantomChat group (group id or conversation key): each fire posts its final reply into that group. One active task per group; trusted turns only.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "replace",
        kind: ArgKind::Boolean,
        required: false,
        description: "With --group: cancel an active task already bound to the same group.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "force-long-running",
        kind: ArgKind::Boolean,
        required: false,
        description: "Allow recurring durations beyond the 90-day default cap.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "persona",
        kind: ArgKind::String,
        required: false,
        description: "Persona to file this task against. Defaults to PHANTOMBOT_PERSONA, then the host's default persona.",
        default: None,
        alias: None,
    },
];

const LIST_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "all",
        kind: ArgKind::Boolean,
        required: false,
        description: "Include inactive (cancelled / stopped) tasks too.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "persona",
        kind: ArgKind::String,
        required: false,
        description: "Persona whose tasks to list. Defaults to PHANTOMBOT_PERSONA, then the host's default persona.",
        default: None,
        alias: None,
    },
];

const ID_ARGS: &[ArgDef] = &[ArgDef {
    name: "id",
    kind: ArgKind::Positional,
    required: true,
    description: "Task id.",
    default: None,
    alias: None,
}];

const SELFTEST_ARGS: &[ArgDef] = &[ArgDef {
    name: "persona",
    kind: ArgKind::String,
    required: false,
    description: "Persona to run the selftest under. Defaults to PHANTOMBOT_PERSONA, then the host's default persona.",
        default: None,
        alias: None,
    }];

const ADD: CommandDef = CommandDef {
    name: "add",
    description: "Add a task. One-off by default (--in 10m or --at <time>). Recurring with --every (e.g. --every 1h) runs forever unless you add --until, --count, or --for. Add --command to run a local checker directly instead of waking the harness. Examples: phantombot task add \"Check mail\" \"mail check\" --every 1h; phantombot task add \"Poll Jira\" \"jira poll\" --every 1h --command /usr/local/bin/jira-poll --secret JIRA_API_KEY.",
    args: ADD_ARGS,
    subcommands: &[],
    run: Some(add_handler),
};

const LIST: CommandDef = CommandDef {
    name: "list",
    description: "List active tasks for a persona.",
    args: LIST_ARGS,
    subcommands: &[],
    run: Some(list_handler),
};

const SHOW: CommandDef = CommandDef {
    name: "show",
    description: "Show full detail of one task.",
    args: ID_ARGS,
    subcommands: &[],
    run: Some(show_handler),
};

const CANCEL: CommandDef = CommandDef {
    name: "cancel",
    description: "Deactivate a task by id.",
    args: ID_ARGS,
    subcommands: &[],
    run: Some(cancel_handler),
};

const LOG: CommandDef = CommandDef {
    name: "log",
    description: "Show fire history for one task.",
    args: ID_ARGS,
    subcommands: &[],
    run: Some(log_handler),
};

const SELFTEST: CommandDef = CommandDef {
    name: "selftest",
    description: "Create a 60s self-test task that fires and verifies the scheduler is working.",
    args: SELFTEST_ARGS,
    subcommands: &[],
    run: Some(selftest_handler),
};

const TASK: CommandDef = CommandDef {
    name: "task",
    description: "Add, list, inspect or cancel scheduled tasks that survive restarts.",
    args: &[],
    subcommands: &[ADD, LIST, SHOW, CANCEL, LOG, SELFTEST],
    run: None,
};

#[cfg(test)]
mod tests {
    use super::*;

    fn a(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn help_and_usage_errors_are_answered_natively() {
        for args in [
            vec!["--help"],
            vec!["add", "--help"],
            vec!["list", "--help"],
            vec!["show", "--help"],
            vec!["cancel", "-h"],
            vec!["log", "--help"],
            vec!["selftest", "--help"],
        ] {
            assert_eq!(run(&a(&args)), Some(0), "{args:?}");
        }
        for args in [vec!["show"], vec!["bogus"], vec!["add", "p"]] {
            assert_eq!(run(&a(&args)), Some(1), "{args:?}");
        }
    }

    #[test]
    fn other_forms_go_to_the_engine() {
        // The route gate is closed here (no PHANTOMYARD_CONTRACT_ROUTE), so an
        // R2 write like `cancel 1` goes to the engine too.
        for args in [
            vec!["list", "--persona", "007"],
            vec!["show", "1.5"],
            vec!["show", "0x10"],
            vec!["show", "1e3"],
            vec!["show", " 1"],
            vec!["show", "1234567890123456"],
            vec!["add", "p", "d", "--in", "10m"],
            vec!["cancel", "1"],
            vec!["selftest"],
        ] {
            assert!(run(&a(&args)).is_none(), "{args:?}");
        }
    }

    #[test]
    fn cancel_id_takes_plain_digits_only() {
        assert_eq!(parse_id("7"), Some(7));
        assert_eq!(parse_id("0004"), Some(4));
        for bad in [
            "",
            "abc",
            "-1",
            "1.0",
            "0x1",
            "--help",
            " 1",
            "1234567890123456",
        ] {
            assert!(parse_id(bad).is_none(), "{bad:?}");
        }
    }
}

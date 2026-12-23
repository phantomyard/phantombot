//! `phantombot task` (src/cli/task.ts), with the command tree, help, usage
//! errors and parser in `crate::cli`.
//!
//! The tasks and task_runs tables live in memory.sqlite ([`store`]). `list`,
//! `show` and `log` always run here; the writes (`add`, `cancel`, `selftest`)
//! run here only behind `PHANTOMYARD_CONTRACT_ROUTE=tasks` until R9 (#861),
//! and hand over otherwise. A command that cannot go on leaves its reason in
//! [`resolve::take_failure`], which the front door prints.

pub(crate) mod add;
pub(crate) mod dispatch;
pub(crate) mod format;
pub(crate) mod run_tick;
mod selftest;
pub(crate) mod store;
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

/// `task cancel` without the `PHANTOMYARD_CONTRACT_ROUTE=tasks` gate: what the
/// `pbot_task` tool runner calls through [`crate::pbot_runner`] (`task add`
/// is [`add::create`]). The CLI front door keeps its gate until R9.
pub(crate) fn native_cancel(rest: &[String]) -> Option<i32> {
    let [id] = rest else { return None };
    cancel(parse_id(id))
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

/// `Number(args.id)`: a task id, or how JavaScript prints a number that can
/// name no task (`1.5`, `NaN`).
fn parse_id(s: &str) -> Result<i64, String> {
    let n = crate::log_rotate::js_number_str(s);
    if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 {
        return Ok(n as i64);
    }
    Err(if n.is_finite() {
        crate::memory::json::js_number(n)
    } else {
        n.to_string().replace("inf", "Infinity")
    })
}

/// The `id` positional of `show`, `log` and `cancel`.
fn id_arg(p: &Parsed) -> Result<i64, String> {
    match p.str_value("id") {
        RawStr::Str(s) => parse_id(s),
        _ => Err("NaN".into()),
    }
}

/// `task cancel <id>`: `TaskStore.cancel` — `active = 0`, 0 on a hit and 1
/// when no row matched (already inactive counts as a hit).
fn cancel(id: Result<i64, String>) -> Option<i32> {
    let missing = |id: &str| {
        err(&format!("task {id} not found (or already inactive)\n"));
        Some(1)
    };
    let id = match id {
        Ok(id) => id,
        Err(id) => return missing(&id),
    };
    // A sandboxed turn's cancel goes to its broker, never run here.
    let operation = serde_json::json!({ "kind": "task-cancel", "id": id });
    if let Some(code) = crate::sandbox::sandbox_cli::forward_own_session(&operation) {
        return Some(code);
    }
    let (_host, st) = open_write()?;
    if !st.cancel(id)? {
        return missing(&id.to_string());
    }
    out(&format!("task {id} cancelled\n"));
    Some(0)
}

fn list(p: &Parsed) -> Option<i32> {
    let requested = match p.str_value("persona") {
        RawStr::Other => {
            resolve::fail("--persona takes one name".into());
            return None;
        }
        RawStr::Str(s) if !s.is_empty() => Some(s),
        _ => None,
    };
    let (host, st) = open()?;
    let persona = match requested {
        Some(p) => {
            resolve::check_name(p)?;
            let dir = host.personas_dir.join(p);
            if !dir.is_dir() {
                err(&format!("no persona '{p}' at {}\n", dir.display()));
                return Some(2);
            }
            p.to_string()
        }
        None => host.env_persona.unwrap_or(host.default_persona),
    };
    resolve::check_name(&persona)?;
    let tasks = st.list(&persona, p.truthy("all"))?;
    if tasks.is_empty() {
        out(&format!("(no tasks for persona '{persona}')\n"));
        return Some(0);
    }
    let me = format::hostname().unwrap_or_default();
    for t in &tasks {
        out(&format!("{}\n", format::one_line(t, &me)));
    }
    Some(0)
}

/// `show <id>` and `log <id>`.
fn one(p: &Parsed, with_runs: bool) -> Option<i32> {
    let missing = |id: &str| {
        err(&format!("task {id} not found\n"));
        Some(1)
    };
    let id = match id_arg(p) {
        Ok(id) => id,
        Err(id) => return missing(&id),
    };
    let (_host, st) = open()?;
    let Some(t) = st.get(id)? else {
        return missing(&id.to_string());
    };
    let mut text = format::full(&t);
    if with_runs {
        let runs = st.runs(id)?;
        text.push('\n');
        if runs.is_empty() {
            text.push_str("(no runs yet)\n");
        } else {
            text.push_str(&format!("--- {} most recent runs ---\n", runs.len()));
            for r in &runs {
                text.push_str(&format!("{}\n", format::run(r)));
            }
        }
    }
    out(&text);
    Some(0)
}

fn list_handler(p: &Parsed) -> i32 {
    list(p).unwrap_or(HAND_OVER)
}
fn show_handler(p: &Parsed) -> i32 {
    one(p, false).unwrap_or(HAND_OVER)
}
fn log_handler(p: &Parsed) -> i32 {
    one(p, true).unwrap_or(HAND_OVER)
}

/// A write behind the route gate, given its own args.
fn write(run: impl FnOnce(&[String]) -> Option<i32>) -> i32 {
    if !crate::contract_route("tasks") {
        return HAND_OVER;
    }
    let args = RAW_ARGS.with(|r| r.borrow().clone());
    run(args.get(1..).unwrap_or_default()).unwrap_or(HAND_OVER)
}

fn cancel_handler(p: &Parsed) -> i32 {
    write(|_| cancel(id_arg(p)))
}
fn add_handler(_p: &Parsed) -> i32 {
    write(add::run)
}
fn selftest_handler(_p: &Parsed) -> i32 {
    write(selftest::run)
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
    fn writes_go_to_the_engine_until_the_flip() {
        for args in [
            vec!["add", "p", "d", "--in", "10m"],
            vec!["cancel", "1"],
            vec!["selftest"],
        ] {
            assert!(run(&a(&args)).is_none(), "{args:?}");
        }
    }

    #[test]
    fn ids_read_as_number_reads_them() {
        for (raw, id) in [
            ("7", 7),
            ("0004", 4),
            ("0x10", 16),
            ("1e3", 1000),
            ("1.0", 1),
        ] {
            assert_eq!(parse_id(raw), Ok(id), "{raw:?}");
        }
        for (raw, shown) in [("abc", "NaN"), ("1.5", "1.5"), ("-Infinity", "-Infinity")] {
            assert_eq!(parse_id(raw), Err(shown.into()), "{raw:?}");
        }
    }
}

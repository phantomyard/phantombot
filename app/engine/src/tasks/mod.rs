//! `phantombot task list|show|log` (src/cli/task.ts), ported read-only
//! (#852 tasks, T1; invariant 104), and R2's writes (`cancel`, `add`) behind
//! `PHANTOMYARD_CONTRACT_ROUTE=tasks` (#861).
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
mod store;
pub(crate) mod tick;
pub(crate) mod tick_entry;
pub(crate) mod wake;

use crate::memory::config;
use crate::vault::{err, out, parse, resolve};

pub fn run(args: &[String]) -> Option<i32> {
    let (sub, rest) = args.split_first()?;
    // R2 writes are not live until R9: the front door routes them to Rust only
    // under the contract runner's gate (app/PLAN.md).
    let r2 = crate::contract_route("tasks");
    match sub.as_str() {
        "list" => list(rest),
        "show" => one(rest, false),
        "log" => one(rest, true),
        "cancel" if r2 => cancel(rest),
        "add" if r2 => add::run(rest),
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

fn list(rest: &[String]) -> Option<i32> {
    let a = parse(rest, 0, &["persona"], &[], &["all"])?;
    let (host, st) = open()?;
    let persona = match a.value("persona") {
        // An explicit persona must exist; the error text is TypeScript's.
        Some(p) => {
            if !resolve::plain_name(p) || !host.personas_dir.join(p).is_dir() {
                return None;
            }
            p.to_string()
        }
        None => host
            .env_persona
            .clone()
            .unwrap_or_else(|| host.default_persona.clone()),
    };
    if !resolve::plain_name(&persona) {
        return None;
    }
    let tasks = st.list(&persona, a.has("all"))?;
    if tasks.is_empty() {
        out(&format!("(no tasks for persona '{persona}')\n"));
        return Some(0);
    }
    let me = format::hostname()?;
    let mut text = String::new();
    for t in &tasks {
        text.push_str(&format::one_line(t, &me)?);
        text.push('\n');
    }
    out(&text);
    Some(0)
}

/// `show <id>` and `log <id>`.
fn one(rest: &[String], with_runs: bool) -> Option<i32> {
    let [id] = rest else { return None };
    let id = parse_id(id)?;
    let (_host, st) = open()?;
    let Some(t) = st.get(id)? else {
        err(&format!("task {id} not found\n"));
        return Some(1);
    };
    let mut text = format::full(&t)?;
    if with_runs {
        let runs = st.runs(id)?;
        text.push('\n');
        if runs.is_empty() {
            text.push_str("(no runs yet)\n");
        } else {
            text.push_str(&format!("--- {} most recent runs ---\n", runs.len()));
            for r in &runs {
                text.push_str(&format::run(r)?);
                text.push('\n');
            }
        }
    }
    out(&text);
    Some(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn other_forms_go_to_the_engine() {
        // The route gate is closed here (no PHANTOMYARD_CONTRACT_ROUTE), so an
        // R2 write like `cancel 1` goes to the engine too.
        for args in [
            vec!["list", "x"],
            vec!["list", "--all=true"],
            vec!["list", "--no-all"],
            vec!["list", "--persona"],
            vec!["list", "--persona", "007"],
            vec!["list", "--help"],
            vec!["show"],
            vec!["show", "1", "2"],
            vec!["show", "-1"],
            vec!["show", "1.5"],
            vec!["show", "0x10"],
            vec!["show", "1e3"],
            vec!["show", " 1"],
            vec!["show", "1234567890123456"],
            vec!["show", "--help"],
            vec!["log", "1", "--all"],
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

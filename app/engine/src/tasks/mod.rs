//! `phantombot task list|show|log` (src/cli/task.ts), ported read-only
//! (#852 tasks, T1; invariant 104).
//!
//! The tasks and task_runs tables live in memory.sqlite, written only by the
//! TypeScript engine (`task add|cancel|selftest` and `tick`). Rust reads them
//! when the file carries exactly the schema version this build knows
//! ([`crate::memdb`]) and is already in WAL mode, so opening it the way
//! TypeScript does would change nothing.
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

mod format;
mod store;

use crate::memory::config;
use crate::vault::{err, out, parse, resolve};

pub fn run(args: &[String]) -> Option<i32> {
    let (sub, rest) = args.split_first()?;
    match sub.as_str() {
        "list" => list(rest),
        "show" => one(rest, false),
        "log" => one(rest, true),
        _ => None,
    }
}

fn open() -> Option<(resolve::Host, store::Store)> {
    let host = resolve::host()?;
    let cfg = config::resolve(&host)?;
    let st = store::open(&cfg.memory_db)?;
    Some((host, st))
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
    // `Number(args.id)`: plain decimal digits only (leading zeros read the
    // same); anything else is TypeScript's to coerce.
    if id.is_empty() || id.len() > 15 || !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let id: i64 = id.parse().ok()?;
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
}

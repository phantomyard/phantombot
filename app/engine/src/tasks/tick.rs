#![allow(dead_code)] // wired into `phantombot tick` by the next R4 chunk.

//! `phantombot tick` — the selection phase (src/cli/tick.ts, #861 R4).
//!
//! Two phases, connected by per-task CLAIMS (issue #631):
//!
//!   Phase A — under the process-wide tick lock: expire stale tasks, select
//!   due tasks, defer against live conversations (#391), apply the per-persona
//!   wake concurrency cap, and CLAIM each task it will dispatch (atomic
//!   `claim_for_run`). The lock is then RELEASED — it covers selection only,
//!   never a run.
//!
//!   Phase B — lock-free dispatch: command tasks in-process, serially, before
//!   any agent wake; agent wakes as detached children that own the run end to
//!   end. That half (spawn, `runTaskWake`, the wake child env) lands in the
//!   next R4 chunk; this module carries Phase A plus the pure helpers both
//!   halves share.
//!
//! The claim replaced the lock as the no-double-fire guarantee: a second tick
//! refuses a task with a LIVE claim (pid still probeable-alive), transparently
//! STEALS a stale one (pid dead, or hung past its TTL), and one-off
//! deactivation plus `next_run_at` advancement happen in the runner.

use super::store::{claim_is_stale, Store, Task};
use crate::config::Tick;
use crate::log;
use crate::registry;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Total wall-clock budget for ONE background wake, across its whole harness
/// chain (issue #631). Issue #668: `[tick] wake_timeout_s` from the TASK
/// PERSONA's config layer, defaulting to that persona's harness hard cap — a
/// scheduled turn and an interactive turn share one default.
pub fn wake_budget_ms(hard_timeout_ms: u64, tick: &Tick) -> u64 {
    match tick.wake_timeout_ms {
        Some(ms) if ms > 0 => ms,
        _ => hard_timeout_ms,
    }
}

/// `isCommandTask`: a command-backed task carries a non-blank command.
pub fn is_command_task(t: &Task) -> bool {
    t.command
        .as_deref()
        .is_some_and(|c| !crate::js::trim(c).is_empty())
}

/// The argv that re-invokes THIS binary for a wake child (`tickSelfCommand`):
/// a compiled binary is itself; the Rust engine has no source-run mode, so
/// this is always the current executable.
pub fn tick_self_command() -> (PathBuf, Vec<String>) {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("phantombot"));
    (exe, vec!["tick".to_string()])
}

/// `appendHygieneFooter`: the soft self-policing nudge appended to the prompt
/// of every recurring, forever-running fire (no expiry set). One-offs and
/// tasks with an explicit expiry skip it.
pub fn append_hygiene_footer(t: &Task) -> String {
    if t.one_off {
        return t.prompt.clone();
    }
    let has_expiry = t.expires_at.is_some() || t.max_runs.is_some();
    if has_expiry {
        return t.prompt.clone();
    }
    format!(
        "{}\n\n---\nTask hygiene: this is recurring task #{} (\"{}\"), schedule `{}`, has fired {} time(s) so far, no expiry set.\nAfter completing the work above, briefly ask yourself: is this task still useful? If not, run `phantombot task cancel {}` to retire it. If yes, ignore this footer and continue.",
        t.prompt, t.id, t.description, t.schedule, t.run_count, t.id
    )
}

/// `buildReviewPrompt`: the self-review prompt fired when `next_review_at`
/// has passed. The agent replies starting with KEEP, STOP or MODIFY.
pub fn build_review_prompt(t: &Task) -> String {
    let schedule = if !t.schedule.is_empty() {
        format!("Schedule: {}.\n", t.schedule)
    } else {
        "Type: one-off.\n".to_string()
    };
    format!(
        "Self-review of scheduled task #{}: \"{}\".\n\nYou scheduled this on {}. It has run {} times. {schedule}Original prompt:\n  {}\n\nLooking at recent memory + this task's recent run history, decide:\n- Begin your reply with one of: KEEP / STOP / MODIFY\n- KEEP: leave the task as-is (next review will fire later).\n- STOP: deactivate the task. Briefly say why, then call `phantombot notify --message \"...\"` to tell the user.\n- MODIFY: call `phantombot notify` to propose a change to the user. If they confirm, run `phantombot task cancel {}` then `phantombot task add` with the new shape.\n",
        t.id,
        t.description,
        crate::js::iso(t.created_at as f64),
        t.run_count,
        t.prompt,
        t.id
    )
}

fn is_js_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{FEFF}'
}

fn js_trim_start(s: &str) -> &str {
    s.trim_start_matches(is_js_space)
}

/// `parseReviewDecision`: STOP requires an explicit sentinel; anything else
/// defaults to KEEP. Returns true for STOP.
pub fn parse_review_decision(reply: &str) -> bool {
    js_trim_start(reply).to_uppercase().starts_with("STOP")
}

fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// `s.slice(-n)` in UTF-16 units (a cut surrogate pair becomes U+FFFD).
fn utf16_suffix(s: &str, n: usize) -> String {
    let len = utf16_len(s);
    if len <= n {
        return s.to_string();
    }
    let skip = len - n;
    let mut out = String::new();
    let mut units = 0;
    for c in s.chars() {
        let w = c.len_utf16();
        if units + w > skip {
            if units < skip {
                out.push('\u{FFFD}');
            }
            out.push(c);
        }
        units += w;
    }
    out
}

/// `appendCommandOutput`: keep at most 4000 UTF-16 units, head 1900 + tail
/// 1900 around a truncation marker.
pub fn append_command_output(current: &str, next: &str) -> String {
    let combined = format!("{current}{next}");
    if utf16_len(&combined) <= 4000 {
        return combined;
    }
    format!(
        "{}\n... output truncated ...\n{}",
        super::format::utf16_prefix(&combined, 1900),
        utf16_suffix(&combined, 1900)
    )
}

/// What Phase A claimed, in dispatch order.
#[derive(Debug, Default)]
pub struct Selection {
    /// Command-backed tasks, to run in-process serially first.
    pub commands: Vec<Task>,
    /// Agent wakes, to dispatch as detached children.
    pub wakes: Vec<Task>,
}

/// `groupGoneReason` seam: (agent dir, `deliver_to`) → the reason the loop
/// must stop, or `None` while the group is still reachable.
pub type GroupGoneCheck<'a> = &'a dyn Fn(&Path, &str) -> Option<String>;

pub struct SelectOpts<'a> {
    pub now: super::store::Ms,
    /// Host recorded on the claim (`os.hostname()`), the caller's to supply.
    pub host: &'a str,
    /// Dispatcher pid recorded on the claim before the child adopts its own.
    pub pid: i32,
    /// `[tick] max_concurrent_wakes`, floored at 1.
    pub max_concurrent_wakes: usize,
    /// `config.personasDir`: a task whose persona dir is gone is deactivated
    /// (#632) instead of being re-picked every tick.
    pub personas_dir: &'a Path,
    /// Turn-registry dir for the #391 conversation deferral; `None` uses the
    /// default (tests inject a temp dir).
    pub turns_dir: Option<&'a Path>,
    /// `groupGoneReason` (#632's sibling for group-bound loops): given the
    /// persona's agent dir and the `deliver_to` target, `Some(reason)` when
    /// the group is gone. The channel layer (R5) supplies the real check;
    /// `None` skips it until then.
    pub group_gone: Option<GroupGoneCheck<'a>>,
}

/// Phase A: expire, sweep stale claims, select due tasks and claim them.
/// `None` is a store error (the tick goes to TypeScript, or logs and exits).
pub fn select_and_claim(store: &Store, opts: &SelectOpts) -> Option<Selection> {
    let now = opts.now;

    // Expire any tasks past their expires_at before processing due.
    store.expire_stale_tasks(now)?;

    // Housekeeping first: claims whose runner died (pid dead, or hung past
    // the TTL) are released so the task becomes claimable again.
    for t in store.claimed()? {
        if let Some(c) = &t.claim {
            if claim_is_stale(c, Some(now), opts.host, crate::liveness::is_alive) {
                store.release_claim(t.id)?;
                log::warn(
                    "tick: released stale claim",
                    &[
                        ("id", Value::from(t.id)),
                        ("persona", Value::from(t.persona.clone())),
                        ("claimPid", Value::from(c.pid)),
                        ("claimedAtMs", Value::from(c.claimed_at)),
                    ],
                );
            }
        }
    }

    let due = store.due(now)?;
    if due.is_empty() {
        log::debug("tick: no due tasks", &[]);
        return Some(Selection::default());
    }
    log::info(
        "tick: running due tasks",
        &[("count", Value::from(due.len()))],
    );

    // Issue #631 ordering: command tasks are considered FIRST. A 2-second
    // deterministic poller must never queue behind a 60-minute LLM wake.
    let mut ordered: Vec<Task> = Vec::with_capacity(due.len());
    ordered.extend(due.iter().filter(|t| is_command_task(t)).cloned());
    ordered.extend(due.iter().filter(|t| !is_command_task(t)).cloned());

    // Per-persona wake concurrency cap (#631): count LIVE claims per persona.
    let max_concurrent_wakes = opts.max_concurrent_wakes.max(1);
    let mut live_wakes_by_persona: HashMap<String, usize> = HashMap::new();
    for t in store.claimed()? {
        let Some(c) = &t.claim else { continue };
        if claim_is_stale(c, Some(now), opts.host, crate::liveness::is_alive) {
            continue;
        }
        if is_command_task(&t) {
            continue; // commands are not agent wakes
        }
        *live_wakes_by_persona.entry(t.persona.clone()).or_insert(0) += 1;
    }

    let mut sel = Selection::default();
    for task in ordered {
        // #391 — DEFER while the principal is mid-conversation. No write-back
        // to the row: leaving next_run_at untouched and the task UNCLAIMED
        // means the next tick re-evaluates for free, and the MAX_DEFERRAL_MS
        // starvation ceiling needs no extra state.
        let verdict = registry::should_defer_wake(
            &task.persona,
            task.next_run_at as f64,
            opts.turns_dir,
            now as f64,
        );
        if verdict.defer {
            log::info(
                "tick: deferring task wake",
                &[
                    ("id", Value::from(task.id)),
                    ("description", Value::from(task.description.clone())),
                    ("persona", Value::from(task.persona.clone())),
                    ("isCommandTask", Value::from(is_command_task(&task))),
                    (
                        "reason",
                        Value::from(verdict.reason.unwrap_or_default().to_string()),
                    ),
                    ("overdueMs", Value::from(now - task.next_run_at)),
                ],
            );
            continue;
        }

        let agent_dir = opts.personas_dir.join(&task.persona);
        if !agent_dir.is_dir() {
            // #632 — the persona dir is GONE: deactivate instead of re-picking
            // the row every tick forever.
            let reason = format!(
                "orphaned: persona dir missing at {} — task deactivated by tick",
                agent_dir.display()
            );
            if store.deactivate_with_reason(task.id, &reason, now)? {
                log::warn(
                    "tick: persona dir missing — task deactivated",
                    &[
                        ("id", Value::from(task.id)),
                        ("persona", Value::from(task.persona.clone())),
                        ("agentDir", Value::from(agent_dir.display().to_string())),
                    ],
                );
            }
            continue;
        }

        // A group-bound task dies with its group: no member list, or the
        // admin removed this phantom — stop the loop now.
        if let Some(deliver_to) = &task.deliver_to {
            if let Some(check) = opts.group_gone {
                if let Some(gone) = check(&agent_dir, deliver_to) {
                    if store.deactivate_with_reason(task.id, &gone, now)? {
                        log::warn(
                            "tick: group-bound task deactivated",
                            &[
                                ("id", Value::from(task.id)),
                                ("persona", Value::from(task.persona.clone())),
                                ("delivery", Value::from(deliver_to.clone())),
                                ("reason", Value::from(gone)),
                            ],
                        );
                    }
                    continue;
                }
            }
        }

        if !is_command_task(&task) {
            let in_flight = live_wakes_by_persona
                .get(&task.persona)
                .copied()
                .unwrap_or(0);
            if in_flight >= max_concurrent_wakes {
                log::info(
                    "tick: persona at wake concurrency cap — deferring to next tick",
                    &[
                        ("id", Value::from(task.id)),
                        ("persona", Value::from(task.persona.clone())),
                        ("inFlight", Value::from(in_flight)),
                        ("maxConcurrentWakes", Value::from(max_concurrent_wakes)),
                    ],
                );
                continue;
            }
        }

        // Atomic claim: the loser of a race with another tick gets None here
        // and simply skips — that task was dispatched by the winner.
        let claimed = match store.claim_for_run(task.id, now, opts.host, opts.pid, now)? {
            Some(c) => c,
            None => {
                log::debug(
                    "tick: claim refused — live claim holds it",
                    &[("id", Value::from(task.id))],
                );
                continue;
            }
        };
        if is_command_task(&task) {
            sel.commands.push(claimed);
        } else {
            sel.wakes.push(claimed);
            *live_wakes_by_persona
                .entry(task.persona.clone())
                .or_insert(0) += 1;
        }
    }

    if sel.commands.is_empty() && sel.wakes.is_empty() {
        log::debug("tick: nothing to dispatch after claiming", &[]);
    } else {
        log::info(
            "tick: dispatching claimed tasks",
            &[
                ("commands", Value::from(sel.commands.len())),
                ("wakes", Value::from(sel.wakes.len())),
            ],
        );
    }
    Some(sel)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::format::hostname;
    use crate::tasks::store::open_write;

    const T0: i64 = 1_797_782_700_000;

    fn task(id: i64) -> Task {
        Task {
            id,
            persona: "omar".into(),
            description: "d".into(),
            schedule: "*/10 * * * *".into(),
            prompt: "p".into(),
            created_at: T0,
            last_run_at: None,
            next_run_at: T0,
            run_count: 3,
            next_review_at: T0 + 86_400_000,
            review_count: 0,
            active: true,
            one_off: false,
            expires_at: None,
            max_runs: None,
            command: None,
            command_env_names: vec![],
            claim: None,
            trusted: false,
            deliver_to: None,
            created_by: String::new(),
        }
    }

    #[test]
    fn hygiene_footer_only_for_forever_recurring_tasks() {
        let t = task(7);
        let f = append_hygiene_footer(&t);
        assert!(f.starts_with("p\n\n---\nTask hygiene: this is recurring task #7 (\"d\"), schedule `*/10 * * * *`, has fired 3 time(s) so far, no expiry set.\n"));
        assert!(f.ends_with(
            "run `phantombot task cancel 7` to retire it. If yes, ignore this footer and continue."
        ));

        let mut one_off = task(8);
        one_off.one_off = true;
        assert_eq!(append_hygiene_footer(&one_off), "p");

        let mut with_until = task(9);
        with_until.expires_at = Some(T0);
        assert_eq!(append_hygiene_footer(&with_until), "p");

        let mut with_count = task(10);
        with_count.max_runs = Some(5);
        assert_eq!(append_hygiene_footer(&with_count), "p");
    }

    #[test]
    fn review_prompt_and_decision() {
        let t = task(42);
        let p = build_review_prompt(&t);
        let iso = crate::js::iso(T0 as f64);
        assert!(p.starts_with(&format!(
            "Self-review of scheduled task #42: \"d\".\n\nYou scheduled this on {iso}. It has run 3 times. Schedule: */10 * * * *.\nOriginal prompt:\n  p\n"
        )));
        assert!(p.contains("`phantombot task cancel 42` then `phantombot task add`"));

        let mut one_off = task(43);
        one_off.schedule.clear();
        assert!(build_review_prompt(&one_off).contains("Type: one-off.\n"));

        assert!(parse_review_decision("STOP — no longer useful"));
        assert!(parse_review_decision("  \n\tstop"));
        assert!(!parse_review_decision("KEEP"));
        assert!(!parse_review_decision("I would stop this"));
        assert!(!parse_review_decision("MODIFY"));
    }

    #[test]
    fn command_output_keeps_head_and_tail() {
        assert_eq!(append_command_output("ab", "cd"), "abcd");
        let long = "x".repeat(3000);
        let out = append_command_output(&long, &long);
        assert!(out.contains("\n... output truncated ...\n"));
        assert_eq!(out.matches('x').count(), 3800);
        // Emoji count as two UTF-16 units, as in JS.
        let emo = "😀".repeat(2500);
        let out = append_command_output(&emo, "");
        assert_eq!(out.matches('😀').count(), 1900);
    }

    #[test]
    fn wake_budget_prefers_configured_positive_timeout() {
        let tick = Tick {
            max_concurrent_wakes: None,
            wake_timeout_ms: Some(900_000),
        };
        assert_eq!(wake_budget_ms(3_600_000, &tick), 900_000);
        let zero = Tick {
            max_concurrent_wakes: None,
            wake_timeout_ms: Some(0),
        };
        assert_eq!(wake_budget_ms(3_600_000, &zero), 3_600_000);
        assert_eq!(wake_budget_ms(3_600_000, &Tick::default()), 3_600_000);
    }

    #[test]
    fn select_and_claim_orders_commands_first_and_respects_the_cap() {
        let dir = std::env::temp_dir().join(format!(
            "pbot-tick-sel-{}-{}",
            std::process::id(),
            crate::memory::store::random_uuid()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("personas/omar")).unwrap();
        std::fs::create_dir_all(dir.join("turns")).unwrap();
        let db = dir.join("memory.sqlite");
        {
            let c = rusqlite::Connection::open(&db).unwrap();
            c.execute_batch("PRAGMA journal_mode = WAL").unwrap();
            c.execute_batch(crate::memory::store::SCHEMA_V1).unwrap();
            let now_iso = crate::js::iso(T0 as f64);
            // one command task due, two wake tasks due for the same persona
            c.execute(
                "INSERT INTO tasks (persona, description, schedule, prompt, created_at, next_run_at, next_review_at, command) VALUES ('omar', 'cmd', '* * * * *', 'p', ?, ?, ?, 'echo hi')",
                rusqlite::params![now_iso, now_iso, crate::js::iso((T0 + 86_400_000) as f64)],
            )
            .unwrap();
            for _ in 0..2 {
                c.execute(
                    "INSERT INTO tasks (persona, description, schedule, prompt, created_at, next_run_at, next_review_at) VALUES ('omar', 'wake', '*/10 * * * *', 'p', ?, ?, ?)",
                    rusqlite::params![now_iso, now_iso, crate::js::iso((T0 + 86_400_000) as f64)],
                )
                .unwrap();
            }
        }
        let store = open_write(&db).expect("open store");
        let host = hostname().unwrap();
        let opts = SelectOpts {
            now: T0,
            host: &host,
            pid: std::process::id() as i32,
            max_concurrent_wakes: 1,
            personas_dir: &dir.join("personas"),
            turns_dir: Some(&dir.join("turns")),
            group_gone: None,
        };
        let sel = select_and_claim(&store, &opts).unwrap();
        assert_eq!(sel.commands.len(), 1);
        assert_eq!(sel.commands[0].command.as_deref(), Some("echo hi"));
        // Cap of 1: only one of the two wakes is claimed.
        assert_eq!(sel.wakes.len(), 1);

        // A second selection sees the live claims and claims nothing new.
        let sel2 = select_and_claim(&store, &opts).unwrap();
        assert!(sel2.commands.is_empty());
        assert!(sel2.wakes.is_empty());
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn select_and_claim_deactivates_orphaned_persona_tasks() {
        let dir = std::env::temp_dir().join(format!(
            "pbot-tick-orph-{}-{}",
            std::process::id(),
            crate::memory::store::random_uuid()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("personas")).unwrap();
        let db = dir.join("memory.sqlite");
        {
            let c = rusqlite::Connection::open(&db).unwrap();
            c.execute_batch("PRAGMA journal_mode = WAL").unwrap();
            c.execute_batch(crate::memory::store::SCHEMA_V1).unwrap();
            let now_iso = crate::js::iso(T0 as f64);
            c.execute(
                "INSERT INTO tasks (persona, description, schedule, prompt, created_at, next_run_at, next_review_at) VALUES ('ghost', 'wake', '*/10 * * * *', 'p', ?, ?, ?)",
                rusqlite::params![now_iso, now_iso, crate::js::iso((T0 + 86_400_000) as f64)],
            )
            .unwrap();
        }
        let store = open_write(&db).expect("open store");
        let host = hostname().unwrap();
        let opts = SelectOpts {
            now: T0,
            host: &host,
            pid: std::process::id() as i32,
            max_concurrent_wakes: 1,
            personas_dir: &dir.join("personas"),
            turns_dir: Some(&dir.join("turns")),
            group_gone: None,
        };
        let sel = select_and_claim(&store, &opts).unwrap();
        assert!(sel.commands.is_empty() && sel.wakes.is_empty());
        let row = store.due(T0).unwrap();
        assert!(row.is_empty());
        let all = store.all_active().unwrap();
        assert!(all.is_empty());
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn select_and_claim_defers_when_an_interactive_turn_is_live() {
        let dir = std::env::temp_dir().join(format!(
            "pbot-tick-defer-{}-{}",
            std::process::id(),
            crate::memory::store::random_uuid()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("personas/omar")).unwrap();
        std::fs::create_dir_all(dir.join("turns")).unwrap();
        let db = dir.join("memory.sqlite");
        {
            let c = rusqlite::Connection::open(&db).unwrap();
            c.execute_batch("PRAGMA journal_mode = WAL").unwrap();
            c.execute_batch(crate::memory::store::SCHEMA_V1).unwrap();
            let now_iso = crate::js::iso(T0 as f64);
            c.execute(
                "INSERT INTO tasks (persona, description, schedule, prompt, created_at, next_run_at, next_review_at) VALUES ('omar', 'wake', '*/10 * * * *', 'p', ?, ?, ?)",
                rusqlite::params![now_iso, now_iso, crate::js::iso((T0 + 86_400_000) as f64)],
            )
            .unwrap();
        }
        // A live interactive turn in the registry.
        let h = registry::register(
            "omar",
            "cli:default",
            "channel",
            Some(&dir.join("turns")),
            Some((T0 - 1000) as f64),
        );
        let store = open_write(&db).expect("open store");
        let host = hostname().unwrap();
        let opts = SelectOpts {
            now: T0,
            host: &host,
            pid: std::process::id() as i32,
            max_concurrent_wakes: 1,
            personas_dir: &dir.join("personas"),
            turns_dir: Some(&dir.join("turns")),
            group_gone: None,
        };
        let sel = select_and_claim(&store, &opts).unwrap();
        assert!(sel.commands.is_empty() && sel.wakes.is_empty());
        // The row was left due and unclaimed — the next tick retries.
        assert_eq!(store.due(T0).unwrap().len(), 1);
        h.release_at(None, (T0 - 500) as f64);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

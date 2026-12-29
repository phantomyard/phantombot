//! `task add` — `runTaskAdd` (src/cli/task.ts), R2 / R6 (#861).
//!
//! [`create`] is the action: persona resolution (rows only ever go to a
//! persona that exists), the store, the refusals, the schedule, one task per
//! group delivery, the row, the `[commitment]` journal line and the echo. The
//! `pbot_task` tool calls it with typed arguments and the TURN's env; the CLI
//! ([`run`]) parses its flags into the same input.
//!
//! `None` = the command cannot go on, with its reason left for the front door
//! ([`resolve::take_failure`]). Every such case is settled BEFORE anything is
//! printed, cancelled or inserted.

use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

use crate::cli::{Parsed, RawStr};
use crate::localtime::format_local;
use crate::memory::api::{AppendJournal, JournalSource};
use crate::memory::config;
use crate::memory::journal_ingest::write_journal_entry;
use crate::schedule;
use crate::tasks::store::{self, NewTask, Store, Task};
use crate::vault::{err, out, resolve};

const COMMAND_TASK_ENV_VAR: &str = "PHANTOMBOT_COMMAND_TASK";
const GROUP_CONVERSATION_PREFIX: &str = "phantomchat:group:";

/// Reads one variable of the caller's env.
type Env<'a> = &'a dyn Fn(&str) -> Option<String>;

const SILENT_WARNING: &str = "warning: --silent is deprecated and now a no-op. \
Scheduled task fires are silent by default; call \
`phantombot notify` from inside the task prompt if you \
want the user notified.\n";

/// Why `--trusted` is refused for this caller, or `None` when allowed.
fn trusted_add_refusal(env: Env, command: Option<&str>) -> Option<String> {
    if command.is_some() {
        return Some(
            "--trusted applies to agent tasks only; a command task already runs on the host."
                .into(),
        );
    }
    if env("PHANTOMBOT_SECURITY_SESSION").is_some() {
        return Some("--trusted refused: this is a sandboxed turn.".into());
    }
    if env(COMMAND_TASK_ENV_VAR).is_some() {
        return Some("--trusted refused: a command task cannot create trusted tasks.".into());
    }
    if in_untrusted_turn(env) {
        return Some(
            "--trusted refused: only a trusted turn or the owner's own shell can create a trusted task."
                .into(),
        );
    }
    None
}

/// Why `--group` is refused for this caller, or `None` when allowed.
fn group_add_refusal(env: Env, command: Option<&str>) -> Option<String> {
    if command.is_some() {
        return Some(
            "--group applies to agent tasks only; a command task's fire posts nothing into a group."
                .into(),
        );
    }
    if env("PHANTOMBOT_SECURITY_SESSION").is_some() {
        return Some("--group refused: this is a sandboxed turn.".into());
    }
    if env(COMMAND_TASK_ENV_VAR).is_some() {
        return Some("--group refused: a command task cannot bind a group delivery.".into());
    }
    if in_untrusted_turn(env) {
        return Some(
            "--group refused: only a trusted turn or the owner's own shell can bind a task to a group."
                .into(),
        );
    }
    None
}

/// `inTurn && env.PHANTOMBOT_TRUSTED !== "1"`.
fn in_untrusted_turn(env: Env) -> bool {
    let non_empty = |name: &str| env(name).is_some_and(|v| !crate::js::trim(&v).is_empty());
    let in_turn = non_empty("PHANTOMBOT_TURN_ID") || non_empty("PHANTOMBOT_CONVERSATION");
    in_turn && env("PHANTOMBOT_TRUSTED").as_deref() != Some("1")
}

/// `groupConversation` (groupPost.ts): a conversation key passes through, a
/// bare group id is scoped to a PhantomChat group, anything else is refused.
fn group_conversation(reference: &str) -> Option<String> {
    let r = crate::js::trim(reference);
    if r.is_empty() {
        return None;
    }
    if let Some(id) = r.strip_prefix(GROUP_CONVERSATION_PREFIX) {
        return (!id.is_empty()).then(|| r.to_string());
    }
    if r.chars()
        .any(|c| c == ':' || c == '/' || crate::js::is_space(c))
    {
        return None;
    }
    Some(format!("{GROUP_CONVERSATION_PREFIX}{r}"))
}

/// `/^[A-Z_][A-Z0-9_]*$/i`.
fn is_env_name(name: &str) -> bool {
    let mut b = name.bytes();
    matches!(b.next(), Some(c) if c.is_ascii_alphabetic() || c == b'_')
        && b.all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

/// `normalizeSecrets`: trimmed, non-empty, first occurrence wins.
fn normalize_secrets(values: &[String]) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    for v in values {
        let v = crate::js::trim(v);
        if !v.is_empty() && !seen.iter().any(|s| s == v) {
            seen.push(v.to_string());
        }
    }
    seen
}

/// A JS-truthy string option (`Boolean(input.every)`).
fn truthy(v: &Option<String>) -> Option<&str> {
    v.as_deref().filter(|s| !s.is_empty())
}

/// `RunTaskAddInput`, minus the injected sinks and stores.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AddInput {
    pub prompt: String,
    pub description: String,
    pub schedule: Option<String>,
    pub rel_in: Option<String>,
    pub abs_at: Option<String>,
    pub every: Option<String>,
    pub until: Option<String>,
    pub count: Option<f64>,
    pub rel_for: Option<String>,
    pub silent: bool,
    pub command: Option<String>,
    pub command_secrets: Vec<String>,
    pub force_long_running: bool,
    pub trusted: bool,
    pub group: Option<String>,
    pub replace: bool,
    pub persona: Option<String>,
}

/// What `runTaskAdd` settles before it writes: the echo's times included, so
/// nothing is left that could decline once a row exists.
struct Plan {
    schedule: String,
    one_off: bool,
    next_run_at: i64,
    next_review_at: i64,
    expires_at: Option<i64>,
    max_runs: Option<i64>,
}

/// The last instant with a four-digit year, the form every stored time has.
const LAST_MS: i64 = 253_402_300_799_999;

/// Rust's own refusal: TypeScript would store a year no other reader takes.
fn storable(ms: i64, raw: &str) -> Result<i64, String> {
    if ms > LAST_MS {
        return Err(format!("too far in the future: {raw}"));
    }
    Ok(ms)
}

/// The schedule half of `runTaskAdd`, with `TaskStore.add`'s own cron maths.
/// The error is a refusal's stderr line.
fn plan(input: &AddInput, now: i64) -> Result<Plan, String> {
    let refuse = |m: &str| Err(m.to_string());
    let rel_in = truthy(&input.rel_in);
    let abs_at = truthy(&input.abs_at);
    let every = truthy(&input.every);
    let cron = truthy(&input.schedule);
    if every.is_some() && (rel_in.is_some() || abs_at.is_some()) {
        return refuse("--every cannot be combined with --in or --at.");
    }
    let mut p = Plan {
        schedule: String::new(),
        one_off: rel_in.is_some() || abs_at.is_some() || (every.is_none() && cron.is_none()),
        next_run_at: 0,
        next_review_at: 0,
        expires_at: None,
        max_runs: None,
    };
    if p.one_off {
        if let Some(raw) = rel_in {
            p.next_run_at = storable(now + schedule::parse_duration(raw)?.ms, raw)?;
        } else if let Some(raw) = abs_at {
            p.next_run_at = storable(schedule::parse_at(raw)?, raw)?;
            if p.next_run_at <= now {
                return refuse(&format!("--at time is in the past: {raw}"));
            }
        } else {
            return refuse("one-off task requires --in or --at.");
        }
        p.next_review_at = now + schedule::default_review_interval_ms(schedule::Cadence::Daily);
        return Ok(p);
    }
    if let Some(raw) = every {
        p.schedule = schedule::parse_every(raw)?;
        if let Some(raw) = truthy(&input.until) {
            let at = schedule::parse_at(raw).map_err(|e| format!("--until {e}"))?;
            p.expires_at = Some(storable(at, raw)?);
        }
        // `if (input.count)`: 0 and NaN read as "no count".
        if let Some(n) = input.count.filter(|n| *n != 0.0 && !n.is_nan()) {
            if n < 1.0 {
                return refuse("--count must be >= 1");
            }
            // A fraction stops at the same run as the next whole number.
            p.max_runs = Some(n.ceil().min(9e15) as i64);
        }
        if let Some(raw) = truthy(&input.rel_for) {
            let d = schedule::parse_duration(raw).map_err(|e| format!("--for {e}"))?;
            p.expires_at = Some(storable(now + d.ms, raw)?);
        }
        if let Some(end) = p.expires_at.filter(|_| !input.force_long_running) {
            if end > now + schedule::MAX_RECURRING_DURATION_MS {
                let ends = format_local(end);
                return refuse(&format!(
                    "recurring duration exceeds 90 days (ends {ends}). Use --force-long-running to override."
                ));
            }
        }
    } else {
        p.schedule = cron.unwrap_or_default().to_string();
    }
    // TaskStore.add: validateCron, nextFire, classifyCadence.
    let tz = schedule::operator_time_zone_name();
    let failed = |e: String| format!("task add failed: bad cron: {e}");
    p.next_run_at = schedule::next_fire(&p.schedule, now, &tz).map_err(failed)?;
    let cadence = schedule::classify_cadence(&p.schedule, now, &tz).map_err(failed)?;
    p.next_review_at = now + schedule::default_review_interval_ms(cadence);
    Ok(p)
}

/// `describeExpiry`.
fn describe_expiry(p: &Plan, is_command: bool) -> String {
    let mut parts = Vec::new();
    if let Some(at) = p.expires_at {
        parts.push(format!("until {}", format_local(at)));
    }
    if let Some(n) = p.max_runs {
        parts.push(format!("{n} runs"));
    }
    if !parts.is_empty() {
        parts.join(" or ")
    } else if is_command {
        "none (runs forever — command tasks do not self-review)".into()
    } else {
        "none (runs forever — agent self-polices)".into()
    }
}

/// `runTaskAdd`. `env` is the CALLER's env — for a tool call the turn's, never
/// the host process's: `--trusted` and `--group` are refused on what it says.
pub(crate) fn create(input: &AddInput, env: Env) -> Option<i32> {
    // --- resolveTaskPersona(config, input.persona, err, { requireDir: true })
    let host = resolve::host()?;
    let cfg = config::resolve()?;
    let requested = truthy(&input.persona);
    let persona = requested
        .map(str::to_string)
        .or_else(|| host.env_persona.clone())
        .unwrap_or_else(|| host.default_persona.clone());
    resolve::check_name(&persona)?;
    let dir = host.personas_dir.join(&persona);
    if !dir.is_dir() {
        err(&if requested.is_some() {
            format!("no persona '{persona}' at {}\n", dir.display())
        } else {
            format!(
                "default persona '{persona}' does not exist at {} — pass --persona or run 'phantombot persona switch'\n",
                dir.display()
            )
        });
        return Some(2);
    }
    let st = store::open_write(&cfg.memory_db)?;
    let now = crate::js::now_ms() as i64;
    add_to(
        &st,
        &cfg.memory_db,
        &crate::memory::index_path(&persona),
        &dir,
        &persona,
        input,
        env,
        now,
    )
}

/// `runTaskAdd` once the persona and its store are known.
#[allow(clippy::too_many_arguments)]
fn add_to(
    st: &Store,
    memory_db: &Path,
    index_path: &Path,
    persona_dir: &Path,
    persona: &str,
    input: &AddInput,
    env: Env,
    now: i64,
) -> Option<i32> {
    let warning = if input.silent { SILENT_WARNING } else { "" };
    let refuse = |message: &str| {
        err(&format!("{warning}{message}\n"));
        Some(2)
    };
    let command = input.command.as_deref();
    if command.is_some_and(|c| crate::js::trim(c).is_empty()) {
        return refuse("--command cannot be empty.");
    }
    if input.trusted {
        if let Some(refusal) = trusted_add_refusal(env, command) {
            return refuse(&refusal);
        }
    }
    let mut deliver_to = None;
    if let Some(group) = &input.group {
        if let Some(refusal) = group_add_refusal(env, command) {
            return refuse(&refusal);
        }
        deliver_to = group_conversation(group);
        if deliver_to.is_none() {
            return refuse(&format!("--group: not a PhantomChat group: {group}"));
        }
    }
    let secrets = normalize_secrets(&input.command_secrets);
    if !secrets.is_empty() && command.is_none() {
        return refuse("--secret requires --command.");
    }
    if let Some(bad) = secrets.iter().find(|n| !is_env_name(n)) {
        return refuse(&format!("invalid --secret name: {bad}"));
    }
    let p = match plan(input, now) {
        Ok(p) => p,
        Err(m) => return refuse(&m),
    };
    // The echo, settled before anything is cancelled or written.
    let is_command = command.is_some();
    let fires_local = format_local(p.next_run_at);
    let expiry = describe_expiry(&p, is_command);

    let mut existing: Vec<Task> = Vec::new();
    if let Some(target) = &deliver_to {
        existing = st.active_for_delivery(persona, target)?;
        if let Some(t) = existing.iter().find(|t| t.created_by == "job") {
            return refuse(&format!(
                "task {} runs the job in this session ({}). Finish or stop the job (pbot_job) first.",
                t.id, t.description
            ));
        }
        if !existing.is_empty() && !input.replace {
            let bound: Vec<String> = existing
                .iter()
                .map(|t| format!("task {} ({})", t.id, t.description))
                .collect();
            return refuse(&format!(
                "a task is already bound to {target}: {}. Cancel it, or pass --replace.",
                bound.join(", ")
            ));
        }
    }

    // --- writes from here on: every path below answers natively.
    err(warning);
    if !existing.is_empty() {
        for t in &existing {
            if st.cancel(t.id).is_none() {
                err(&format!(
                    "task add failed: could not cancel task {}\n",
                    t.id
                ));
                return Some(1);
            }
        }
        let ids: Vec<String> = existing.iter().map(|t| format!("task {}", t.id)).collect();
        out(&format!(
            "cancelled {} (same group delivery)\n",
            ids.join(", ")
        ));
    }
    let id = match st.add(&NewTask {
        persona,
        description: &input.description,
        schedule: &p.schedule,
        prompt: &input.prompt,
        now,
        next_run_at: p.next_run_at,
        next_review_at: p.next_review_at,
        one_off: p.one_off,
        expires_at: p.expires_at,
        max_runs: p.max_runs,
        silent: input.silent,
        created_by: "cli",
        command: command.map(crate::js::trim),
        command_secrets: &secrets,
        trusted: input.trusted,
        deliver_to: deliver_to.as_deref(),
    }) {
        Ok(id) => id,
        Err(e) => {
            err(&format!("task add failed: {e}\n"));
            return Some(1);
        }
    };

    // writeCommitmentToDaily: the second record of the promise, best effort.
    let fires_iso = crate::js::iso(p.next_run_at as f64);
    let kind = if p.one_off {
        " (one-off)".to_string()
    } else {
        format!(" (recurring, {})", p.schedule)
    };
    let logged = write_journal_entry(
        memory_db,
        persona_dir,
        &AppendJournal {
            persona: persona.to_string(),
            date: fires_iso.chars().take(10).collect(),
            content: format!("task {id}: {} — fires {fires_iso}{kind}", input.description),
            tags: vec!["commitment".into()],
            source: JournalSource::Task,
            conversation: None,
            created_at: Some(UNIX_EPOCH + Duration::from_millis(now.max(0) as u64)),
        },
        Some(index_path),
        false,
    );
    if !logged {
        err(&format!(
            "warning: task {id} created but commitment log write failed: journal write failed\n"
        ));
    }

    let mut text = format!(
        "task {id} scheduled\n  description: {}\n  fires at:    {fires_local} ({fires_iso})\n",
        input.description
    );
    if p.one_off {
        text.push_str("  type:        one-off\n");
    } else {
        text.push_str(&format!(
            "  schedule:    {}\n  expiry:      {expiry}\n",
            p.schedule
        ));
    }
    if input.trusted {
        text.push_str("  trust:       trusted (no judge, no sandbox)\n");
    }
    if let Some(target) = &deliver_to {
        text.push_str(&format!(
            "  delivery:    {target} (each fire posts its final text there)\n"
        ));
    }
    if !p.one_off && p.expires_at.is_none() && p.max_runs.is_none() && !is_command {
        text.push_str(&format!(
            "  hygiene:     no expiry — every fire will ask if it's still needed.\n               cancel with: phantombot task cancel {id}\n"
        ));
    }
    out(&text);
    Some(0)
}

/// `task add <prompt> <description> [flags]` from the CLI, parsed by
/// [`crate::cli`] (which has already refused a missing positional).
pub fn run(p: &Parsed) -> Option<i32> {
    create(&cli_input(p)?, &|name| {
        std::env::var_os(name).map(|v| v.to_string_lossy().into_owned())
    })
}

/// One value of a string flag: `None` in the answer when it was not given (or
/// given as `--no-<name>`). A flag given twice has no one value: the reason is
/// left for the front door, and the command ends there.
pub(super) fn one_value(p: &Parsed, name: &str) -> Option<Option<String>> {
    match p.str_value(name) {
        RawStr::Str(s) => Some(Some(s.to_string())),
        RawStr::Absent => Some(None),
        RawStr::Other if p.is_false_flag(name) => Some(None),
        RawStr::Other => {
            resolve::fail(format!("--{name} takes one value"));
            None
        }
    }
}

fn cli_input(p: &Parsed) -> Option<AddInput> {
    let text = |name: &str| one_value(p, name);
    Some(AddInput {
        prompt: p.text("prompt").unwrap_or_default(),
        description: p.text("description").unwrap_or_default(),
        schedule: text("schedule")?,
        rel_in: text("in")?,
        abs_at: text("at")?,
        every: text("every")?,
        until: text("until")?,
        count: text("count")?.map(|v| crate::log_rotate::js_number_str(&v)),
        rel_for: text("for")?,
        silent: p.truthy("silent"),
        command: text("command")?,
        // `normalizeCliSecretArg`: one `--secret` per env var.
        command_secrets: if p.is_false_flag("secret") {
            vec![]
        } else {
            p.texts("secret")
        },
        force_long_running: p.truthy("force-long-running"),
        trusted: p.truthy("trusted"),
        group: text("group")?,
        replace: p.truthy("replace"),
        persona: text("persona")?,
    })
}

#[cfg(test)]
#[path = "add_tests.rs"]
mod tests;

//! Jobs: long stretches of unattended work in a PhantomChat session
//! (invariant 108).
//!
//! [`store`] is the record, [`prompt`] what a run and a session turn are told.
//! This module is the one action layer behind the `pbot_job` tool and
//! `phantombot job`, plus the two things only the runtime does: reading a
//! card press ([`press`]) and telling a session turn which job it is in.

pub(crate) mod cli;
pub(crate) mod prompt;
pub(crate) mod store;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::channels::group_state::{self, GroupKind, GroupStateStore};
use crate::localtime::format_local;
use crate::pbot_tools::{need, str_arg};
use crate::schedule;
use store::{action_id, Decision, Job, JobStore, Ms, NewJob, Press};

const GROUP_PREFIX: &str = "phantomchat:group:";
const DEFAULT_EVERY: &str = "10m";
/// The longest one sleep may last: past it, a lost event would go unseen.
const MAX_SLEEP_MS: Ms = 24 * 60 * 60 * 1000;

pub const ACTIONS: &[&str] = &[
    "start", "show", "list", "goal", "step", "note", "ask", "answer", "grant", "lapse", "sleep",
    "wake", "pause", "resume", "done", "stop",
];

/// Where one action runs, resolved once so a test can hand in its own.
pub(crate) struct Place<'a> {
    pub db: PathBuf,
    pub persona_dir: PathBuf,
    pub persona: String,
    /// The caller's env: the TURN's for a tool call.
    pub env: &'a BTreeMap<String, String>,
    pub registry_dir: PathBuf,
    pub now: Ms,
}

impl<'a> Place<'a> {
    pub fn resolve(
        persona: Option<&str>,
        env: &'a BTreeMap<String, String>,
    ) -> Result<Place<'a>, String> {
        let config = crate::config::load(None).map_err(|e| e.to_string())?;
        let persona = crate::ask::resolve_persona(persona, &config);
        let persona_dir = config.personas_dir.join(&persona);
        if !persona_dir.is_dir() {
            return Err(format!("no persona '{persona}'"));
        }
        Ok(Place {
            db: config.memory_db_path,
            persona_dir,
            persona,
            env,
            registry_dir: crate::registry::default_dir(),
            now: crate::js::now_ms() as Ms,
        })
    }

    fn var(&self, name: &str) -> Option<&str> {
        self.env
            .get(name)
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
    }

    /// Why this caller may not change a job, or `None`.
    fn untrusted(&self) -> Option<String> {
        if self.env.contains_key("PHANTOMBOT_COMMAND_TASK") {
            return Some("a command task cannot change a job".into());
        }
        crate::channels::phantomchat::control_link::untrusted_reason(self.env)
            .map(|why| format!("{why}; jobs are for trusted turns only"))
    }

    /// The principal's own words started this turn, or it is his own shell.
    /// A phantom's message, an email or a scheduled wake is neither.
    fn principal_speaks(&self) -> bool {
        match self.var("PHANTOMBOT_TURN_ID") {
            Some(id) => crate::registry::by_principal(&self.registry_dir, id, self.now as f64),
            None => self.var("PHANTOMBOT_CONVERSATION").is_none(),
        }
    }

    /// The session this turn is in, if it is one.
    fn session(&self) -> Result<String, String> {
        let conversation = self
            .var("PHANTOMBOT_CONVERSATION")
            .filter(|c| c.starts_with(GROUP_PREFIX));
        let not_here = "a job can only start in a PhantomChat session. Groups and DMs stay ad hoc: offer to continue in a session.";
        let conversation = conversation.ok_or(not_here)?;
        let _guard = group_state::lock_group_state();
        let state = GroupStateStore::new(&self.persona_dir);
        let session = match state.kind(conversation) {
            Some(kind) => kind == GroupKind::Session,
            // An app that does not say: only the two of us is a session.
            None => state.roster(conversation).is_some_and(|r| r.len() == 2),
        };
        if session {
            Ok(conversation.to_string())
        } else {
            Err(not_here.into())
        }
    }
}

fn list_arg(args: &Value, key: &str) -> Vec<String> {
    let items = args.get(key).and_then(Value::as_array);
    items
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn id_arg(args: &Value, key: &str) -> Result<Option<i64>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => s.trim().parse().map(Some).map_err(|_| ()),
        Some(v) => v.as_i64().map(Some).ok_or(()),
    }
    .map_err(|()| format!("'{key}' must be a whole number"))
}

/// The job an action means: the one named, else this run's or this session's.
fn target(st: &JobStore, p: &Place, args: &Value) -> Result<Job, String> {
    if let Some(id) = id_arg(args, "id")? {
        return st
            .get(id)?
            .filter(|j| j.persona == p.persona)
            .ok_or(format!("job {id} not found"));
    }
    let here = p.var("PHANTOMBOT_CONVERSATION").unwrap_or_default();
    let task = here
        .strip_prefix("tick:")
        .and_then(|t| t.split(':').next())
        .and_then(|t| t.parse::<i64>().ok());
    let found = match task {
        Some(task) => st.for_task(task)?.filter(|j| j.persona == p.persona),
        None => st.live_in(&p.persona, here)?,
    };
    found.ok_or_else(|| "no job here; pass its id (action \"list\" shows them)".to_string())
}

/// Bring a job whose task row was cancelled in line with that.
fn settle_task(st: &JobStore, p: &Place, job: Job) -> Result<Job, String> {
    let tasks = crate::tasks::store::open_write(&p.db).ok_or("task store unavailable")?;
    let alive = job
        .task_id
        .and_then(|t| tasks.get(t).flatten())
        .is_some_and(|t| t.active);
    if job.state.is_running() && !alive {
        st.task_gone(job.id, p.now)?;
        return st.get(job.id)?.ok_or("job not found".into());
    }
    Ok(job)
}

fn buttons(d: &Decision) -> String {
    let mut out = format!(
        "Put these buttons on the card, action ids exactly as given (decision {}):\n",
        d.id
    );
    for (n, option) in d.options.iter().enumerate() {
        out.push_str(&format!(
            "  Button({}, \"{}\")\n",
            serde_json::json!(option),
            action_id(d, n)
        ));
    }
    if d.options.is_empty() {
        out.push_str(&format!("  Form(\"job:{}\", [...])\n", d.token));
    }
    out
}

/// Run one action; the text for the model or the terminal.
pub(crate) fn act(p: &Place, args: &Value) -> Result<String, String> {
    let action = str_arg(args, "action").unwrap_or_default();
    if !ACTIONS.contains(&action.as_str()) {
        return Err(format!("action must be one of: {}", ACTIONS.join(", ")));
    }
    let a = action.as_str();
    if !matches!(a, "show" | "list") {
        if let Some(why) = p.untrusted() {
            return Err(format!("refused: {why}"));
        }
    }
    let only_principal = |what: &str| {
        if p.principal_speaks() {
            return Ok(());
        }
        Err(format!(
            "refused: only your principal can {what}, and this turn was not started by his own message"
        ))
    };
    let st = JobStore::open(&p.db)?;
    if a == "list" {
        let all = args.get("all") == Some(&Value::Bool(true));
        let jobs = st.list(&p.persona, all)?;
        if jobs.is_empty() {
            return Ok(format!("(no jobs for persona '{}')", p.persona));
        }
        let lines = jobs.into_iter().map(|j| {
            let j = settle_task(&st, p, j)?;
            Ok(format!(
                "[{}] {}  {}",
                j.id,
                j.state.as_str(),
                store::short_goal(&j.goal)
            ))
        });
        return Ok(lines.collect::<Result<Vec<_>, String>>()?.join("\n"));
    }
    if a == "start" {
        return start(&st, p, args, &only_principal);
    }
    let job = settle_task(&st, p, target(&st, p, args)?)?;
    let id = job.id;
    match a {
        "show" => prompt::record(&st, &job),
        "goal" => {
            let j = st.set_goal(
                id,
                &need(args, "goal", a)?,
                str_arg(args, "done_when").as_deref(),
                &need(args, "why", a)?,
                p.now,
            )?;
            Ok(format!("job {id}: goal is now: {}", j.goal))
        }
        "step" => match id_arg(args, "step")? {
            None if str_arg(args, "result").is_some() => Err(format!(
                "to close a step pass its id as 'step'; action \"show\" on job {id} lists them"
            )),
            None => {
                let step = st.add_step(id, &need(args, "title", a)?)?;
                Ok(format!("job {id}: step {step} added"))
            }
            Some(step) => {
                let state = if args.get("dropped") == Some(&Value::Bool(true)) {
                    "dropped"
                } else {
                    "done"
                };
                st.close_step(id, step, state, &need(args, "result", a)?, p.now)?;
                Ok(format!("job {id}: step {step} {state}"))
            }
        },
        "note" => {
            st.note(id, &need(args, "text", a)?, p.now)?;
            Ok(format!("job {id}: progress noted"))
        }
        "ask" => {
            let options = list_arg(args, "options");
            if options.len() == 1 || options.len() > 3 {
                return Err("options: give two or three answers, or none for a form".into());
            }
            let d = st.ask(
                id,
                &need(args, "question", a)?,
                &str_arg(args, "about").unwrap_or_default(),
                &options,
                p.now,
            )?;
            Ok(format!(
                "job {id}: question recorded. {}Carry on with the steps that do not depend on it. No answer is not a yes.",
                buttons(&d)
            ))
        }
        "answer" => {
            only_principal("answer a decision")?;
            let decision = id_arg(args, "decision")?.ok_or("action 'answer' needs 'decision'")?;
            describe(st.answer(id, decision, &need(args, "text", a)?, p.now)?)
        }
        "grant" => {
            only_principal("give a decision in advance")?;
            st.grant(id, &need(args, "text", a)?, p.now)?;
            Ok(format!("job {id}: recorded, for this job only"))
        }
        "lapse" => {
            let decision = id_arg(args, "decision")?.ok_or("action 'lapse' needs 'decision'")?;
            st.lapse(id, decision, &need(args, "why", a)?, p.now)?;
            Ok(format!(
                "job {id}: decision {decision} no longer counts; ask again with the new facts if it still matters"
            ))
        }
        "sleep" => {
            let at = match (str_arg(args, "in"), str_arg(args, "at")) {
                (Some(raw), None) => p.now + schedule::parse_duration(&raw)?.ms,
                (None, Some(raw)) => schedule::parse_at(&raw)?,
                _ => return Err("action 'sleep' needs 'in' or 'at'".into()),
            };
            if at <= p.now || at > p.now + MAX_SLEEP_MS {
                return Err("sleep for at most 24 hours, then look again".into());
            }
            st.sleep(id, at, &str_arg(args, "for").unwrap_or_default(), p.now)?;
            Ok(format!("job {id}: next run at {}", format_local(at)))
        }
        "wake" => {
            st.nudge(id, &need(args, "why", a)?, p.now)?;
            Ok(format!("job {id}: runs again within a minute or so"))
        }
        "pause" => {
            st.pause(id, &str_arg(args, "why").unwrap_or_default(), p.now)?;
            Ok(format!(
                "job {id} paused; only your principal can resume it"
            ))
        }
        "resume" => {
            only_principal("resume a job")?;
            st.resume(id, p.now)?;
            Ok(format!("job {id} resumed; it runs within a minute or so"))
        }
        "done" => {
            st.finish(id, &need(args, "proof", a)?, p.now)?;
            Ok(format!("job {id} done. Show the proof on your final card."))
        }
        _ => {
            st.stop(id, &str_arg(args, "why").unwrap_or_default(), p.now)?;
            Ok(format!(
                "job {id} stopped. Say what was left half finished."
            ))
        }
    }
}

fn start(
    st: &JobStore,
    p: &Place,
    args: &Value,
    only_principal: &dyn Fn(&str) -> Result<(), String>,
) -> Result<String, String> {
    let session = p.session()?;
    let goal = need(args, "goal", "start")?;
    let done_when = need(args, "done_when", "start")?;
    let go = str_arg(args, "go").filter(|g| !g.trim().is_empty());
    if go.is_some() {
        only_principal("give the go")?;
    }
    if let Some(old) = st.live_in(&p.persona, &session)? {
        settle_task(st, p, old)?;
    }
    let every = str_arg(args, "every").unwrap_or_else(|| DEFAULT_EVERY.into());
    let (job, decision) = st.create(
        &NewJob {
            persona: &p.persona,
            conversation: &session,
            goal: &goal,
            done_when: &done_when,
            undo: &str_arg(args, "undo").unwrap_or_default(),
            schedule: &schedule::parse_every(&every)?,
            steps: &list_arg(args, "steps"),
            go: go.as_deref(),
        },
        p.now,
    )?;
    Ok(match decision {
        None => format!(
            "job {} started: first run within a few minutes of this chat going quiet, then every {every} unless it sleeps longer. It runs with full access and reports in this session. Show the goal card for information, without a start button.",
            job.id
        ),
        Some(d) => format!(
            "job {} proposed; nothing runs yet. Show ONE short goal card: the goal, what counts as done, what comes back to your principal, and that it runs with full access. {}",
            job.id,
            buttons(&d)
        ),
    })
}

fn describe(press: Press) -> Result<String, String> {
    match press {
        Press::Recorded {
            job,
            question,
            answer,
        } => Ok(format!(
            "Job {job}: recorded as your principal's answer to \"{question}\": {answer}."
        )),
        Press::Already { job, answer } => Err(format!(
            "Job {job}: this was already answered ({answer}). Nothing changed."
        )),
        Press::Lapsed { job } => Err(format!(
            "Job {job}: this card is out of date, so the answer does not count. Read the job before you act."
        )),
        Press::Unknown => Err("this is not a decision of a job in this session".into()),
    }
}

/// A card press that names a job decision, as the turn it wakes is told about
/// it. `None` for every other card. Safe to call again for the same `message`.
pub(crate) fn press(
    db: &Path,
    persona: &str,
    conversation: &str,
    action: &crate::channels::openui::CardAction,
    principal: bool,
    message: &str,
) -> Option<String> {
    if !action.action.starts_with("job:") {
        return None;
    }
    if !principal {
        return Some("[Job: this press is not from your principal, so it decided nothing.]".into());
    }
    let form = action.values.as_ref().map(|values| {
        let fields = values.iter().map(|(k, v)| format!("{k}: {}", v.to_json()));
        fields.collect::<Vec<_>>().join(", ")
    });
    let now = crate::js::now_ms() as Ms;
    let result = JobStore::open(db).and_then(|st| {
        st.press(
            persona,
            conversation,
            &action.action,
            form.as_deref(),
            message,
            now,
        )
    });
    let told = match result.map(describe) {
        Ok(Ok(text) | Err(text)) => text,
        Err(why) => {
            crate::log::warn(
                "job: card press not recorded",
                &[
                    ("persona", Value::from(persona)),
                    ("error", Value::from(why.clone())),
                ],
            );
            format!("the press could NOT be recorded ({why}). Tell your principal.")
        }
    };
    Some(format!("[Job, from the runtime: {told}]"))
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;

//! The jobs tables: one record per long stretch of work in a PhantomChat
//! session (invariant 108).
//!
//! A job is woken by an ordinary row in `tasks`. This record holds what a
//! task cannot: the current goal, the steps, the principal's answers, whether
//! the runs move the work forward, and a history that is only ever added to.

use rusqlite::{params, Connection, OptionalExtension, Row, TransactionBehavior};
use std::path::Path;

pub type Ms = i64;
pub type Result<T> = std::result::Result<T, String>;

/// Working runs without recorded progress before the session is told.
pub const STALL_ALERT_RUNS: i64 = 3;
/// And before the job pauses itself, so a stuck job cannot burn quota all night.
pub const STALL_PAUSE_RUNS: i64 = 6;
/// The longest pause between two attempts of a job whose runs fail.
const MAX_BACKOFF_MS: Ms = 60 * 60 * 1000;
const BACKOFF_STEP_MS: Ms = 5 * 60 * 1000;
/// A task's own weekly self-review would ask the wrong question of a job.
const NO_REVIEW_MS: Ms = 3650 * 24 * 60 * 60 * 1000;
/// Longest text one field keeps, in characters.
const TEXT_MAX: usize = 4000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Waiting for the principal's go.
    Proposed,
    Working,
    /// Asleep until something named in `waiting_for` happens.
    Waiting,
    Paused,
    Done,
    Stopped,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Proposed => "proposed",
            State::Working => "working",
            State::Waiting => "waiting",
            State::Paused => "paused",
            State::Done => "done",
            State::Stopped => "stopped",
        }
    }

    fn parse(s: &str) -> State {
        match s {
            "proposed" => State::Proposed,
            "working" => State::Working,
            "waiting" => State::Waiting,
            "done" => State::Done,
            "stopped" => State::Stopped,
            // A state a newer build wrote: never run what we cannot read.
            _ => State::Paused,
        }
    }

    pub fn is_over(self) -> bool {
        matches!(self, State::Done | State::Stopped)
    }

    pub fn is_running(self) -> bool {
        matches!(self, State::Working | State::Waiting)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Job {
    pub id: i64,
    pub persona: String,
    pub conversation: String,
    pub state: State,
    pub goal: String,
    pub done_when: String,
    pub undo: String,
    pub schedule: String,
    pub task_id: Option<i64>,
    pub waiting_for: String,
    pub wake_at: Option<Ms>,
    pub nudged: bool,
    pub progress: i64,
    pub run_progress: i64,
    pub run_started_at: Option<Ms>,
    pub stalled_runs: i64,
    pub failed_runs: i64,
    /// A line the session still has to be told; kept until it is delivered.
    pub notice: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    pub id: i64,
    pub title: String,
    pub state: String,
    pub result: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Decision {
    pub id: i64,
    pub job_id: i64,
    pub token: String,
    /// `go` (the goal card), `ask`, or `grant` (given in advance).
    pub kind: String,
    pub question: String,
    /// The facts the answer rests on (an amount, a version).
    pub about: String,
    pub options: Vec<String>,
    /// `open`, `answered` or `lapsed`.
    pub state: String,
    pub answer: String,
    pub answered_by: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub at: String,
    pub kind: String,
    pub detail: String,
}

pub struct NewJob<'a> {
    pub persona: &'a str,
    pub conversation: &'a str,
    pub goal: &'a str,
    pub done_when: &'a str,
    pub undo: &'a str,
    pub schedule: &'a str,
    pub steps: &'a [String],
    /// The principal already gave the go: start at once.
    pub go: Option<&'a str>,
}

/// What a card press did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Press {
    /// This press is the recorded answer.
    Recorded {
        job: i64,
        question: String,
        answer: String,
    },
    /// Answered before, by an earlier press or in words.
    Already {
        job: i64,
        answer: String,
    },
    /// The card is out of date: the facts changed or the job is over.
    Lapsed {
        job: i64,
    },
    Unknown,
}

/// How a run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    Ok,
    Failed,
    /// It did its work, but its sign-off did not reach the session.
    Unheard,
    /// The session itself is gone: nobody to tell. The job was paused when its
    /// row was switched off; this only closes the run.
    Gone,
}

pub struct JobStore {
    db: Connection,
}

/// Stored text: no secret values, and one bounded size.
fn clean(s: &str) -> String {
    crate::log::redact(s.trim())
        .chars()
        .take(TEXT_MAX)
        .collect()
}

fn iso(ms: Ms) -> String {
    crate::js::iso(ms as f64)
}

fn job(r: &Row) -> rusqlite::Result<Job> {
    let at = |k: &str| -> rusqlite::Result<Option<Ms>> {
        Ok(r.get::<_, Option<String>>(k)?
            .and_then(|v| crate::js_date::parse(&v)))
    };
    Ok(Job {
        id: r.get("id")?,
        persona: r.get("persona")?,
        conversation: r.get("conversation")?,
        state: State::parse(&r.get::<_, String>("state")?),
        goal: r.get("goal")?,
        done_when: r.get("done_when")?,
        undo: r.get("undo")?,
        schedule: r.get("schedule")?,
        task_id: r.get("task_id")?,
        waiting_for: r.get("waiting_for")?,
        wake_at: at("wake_at")?,
        nudged: r.get::<_, i64>("nudged")? == 1,
        progress: r.get("progress")?,
        run_progress: r.get("run_progress")?,
        run_started_at: at("run_started_at")?,
        stalled_runs: r.get("stalled_runs")?,
        failed_runs: r.get("failed_runs")?,
        notice: r.get("notice")?,
    })
}

fn decision(r: &Row) -> rusqlite::Result<Decision> {
    Ok(Decision {
        id: r.get("id")?,
        job_id: r.get("job_id")?,
        token: r.get("token")?,
        kind: r.get("kind")?,
        question: r.get("question")?,
        about: r.get("about")?,
        options: serde_json::from_str(&r.get::<_, String>("options")?).unwrap_or_default(),
        state: r.get("state")?,
        answer: r.get("answer")?,
        answered_by: r.get("answered_by")?,
    })
}

/// 10, 20, 40, then 60 minutes.
fn backoff(failed: i64) -> Ms {
    (BACKOFF_STEP_MS << failed.clamp(1, 8)).min(MAX_BACKOFF_MS)
}

/// For a run that ended its job and was then lost before the final card.
fn unreported(j: &Job) -> String {
    format!(
        "\"{}\" is {}, but my last run ended before I could report. Ask me for the details.",
        short_goal(&j.goal),
        j.state.as_str()
    )
}

/// The start of a goal for a one-line notice. No "@": it wakes nobody.
pub fn short_goal(goal: &str) -> String {
    let line: String = goal
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('@', "");
    if line.chars().count() <= 80 {
        return line;
    }
    line.chars().take(79).chain(['\u{2026}']).collect()
}

impl JobStore {
    pub fn open(path: &Path) -> Result<JobStore> {
        let db = crate::memory::store::open(path).map_err(|e| format!("job store: {}", e.0))?;
        Ok(JobStore { db: db.db })
    }

    /// One IMMEDIATE transaction: two processes never interleave a change.
    fn write<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let tx = rusqlite::Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let v = f(&tx)?;
        tx.commit().map_err(db_err)?;
        Ok(v)
    }

    pub fn get(&self, id: i64) -> Result<Option<Job>> {
        get(&self.db, id)
    }

    pub fn list(&self, persona: &str, all: bool) -> Result<Vec<Job>> {
        let sql = if all {
            "SELECT * FROM jobs WHERE persona = ? ORDER BY id DESC"
        } else {
            "SELECT * FROM jobs WHERE persona = ? AND state NOT IN ('done','stopped') ORDER BY id DESC"
        };
        let mut st = self.db.prepare(sql).map_err(db_err)?;
        let rows = st.query_map([persona], job).map_err(db_err)?;
        rows.collect::<rusqlite::Result<_>>().map_err(db_err)
    }

    /// The job that is not over in this session, if any.
    pub fn live_in(&self, persona: &str, conversation: &str) -> Result<Option<Job>> {
        live_in(&self.db, persona, conversation)
    }

    pub fn for_task(&self, task_id: i64) -> Result<Option<Job>> {
        self.db
            .query_row(
                "SELECT * FROM jobs WHERE task_id = ? ORDER BY id DESC LIMIT 1",
                [task_id],
                job,
            )
            .optional()
            .map_err(db_err)
    }

    pub fn steps(&self, job_id: i64) -> Result<Vec<Step>> {
        let mut st = self
            .db
            .prepare("SELECT * FROM job_steps WHERE job_id = ? ORDER BY id")
            .map_err(db_err)?;
        let rows = st
            .query_map([job_id], |r| {
                Ok(Step {
                    id: r.get("id")?,
                    title: r.get("title")?,
                    state: r.get("state")?,
                    result: r.get("result")?,
                })
            })
            .map_err(db_err)?;
        rows.collect::<rusqlite::Result<_>>().map_err(db_err)
    }

    pub fn decisions(&self, job_id: i64) -> Result<Vec<Decision>> {
        let mut st = self
            .db
            .prepare("SELECT * FROM job_decisions WHERE job_id = ? ORDER BY id")
            .map_err(db_err)?;
        let rows = st.query_map([job_id], decision).map_err(db_err)?;
        rows.collect::<rusqlite::Result<_>>().map_err(db_err)
    }

    /// The newest `limit` events, oldest first.
    pub fn events(&self, job_id: i64, limit: usize) -> Result<Vec<Event>> {
        let mut st = self
            .db
            .prepare(
                "SELECT at, kind, detail FROM job_events WHERE job_id = ? ORDER BY id DESC LIMIT ?",
            )
            .map_err(db_err)?;
        let rows = st
            .query_map(params![job_id, limit as i64], |r| {
                Ok(Event {
                    at: r.get(0)?,
                    kind: r.get(1)?,
                    detail: r.get(2)?,
                })
            })
            .map_err(db_err)?;
        let mut v: Vec<Event> = rows.collect::<rusqlite::Result<_>>().map_err(db_err)?;
        v.reverse();
        Ok(v)
    }

    /// Start a job, or propose one. Returns the job and, for a proposal, the
    /// go decision whose buttons belong on the goal card.
    pub fn create(&self, n: &NewJob, now: Ms) -> Result<(Job, Option<Decision>)> {
        self.write(|db| {
            if let Some(old) = live_in(db, n.persona, n.conversation)? {
                if old.state != State::Proposed {
                    return Err(format!(
                        "job {} is already {} in this session. Change its goal with action \"goal\", or finish it first.",
                        old.id,
                        old.state.as_str()
                    ));
                }
                end(db, &old, State::Stopped, "replaced by a new proposal", now)?;
            }
            db.execute(
                "INSERT INTO jobs (persona, conversation, state, goal, done_when, undo, schedule, created_at, updated_at)
                 VALUES (?1, ?2, 'proposed', ?3, ?4, ?5, ?6, ?7, ?7)",
                params![
                    n.persona,
                    n.conversation,
                    clean(n.goal),
                    clean(n.done_when),
                    clean(n.undo),
                    n.schedule,
                    iso(now)
                ],
            )
            .map_err(db_err)?;
            let id = db.last_insert_rowid();
            event(db, id, "goal", &format!("{} Done when: {}", clean(n.goal), clean(n.done_when)), now)?;
            for s in n.steps {
                add_step(db, id, s)?;
            }
            let go = match n.go {
                Some(words) => {
                    event(db, id, "go", &format!("given in words: {}", clean(words)), now)?;
                    activate(db, &must(db, id)?, now)?;
                    None
                }
                None => Some(add_decision(
                    db,
                    id,
                    "go",
                    "Is this the right goal?",
                    "",
                    &["Start".into(), "Not now".into()],
                    now,
                )?),
            };
            Ok((must(db, id)?, go))
        })
    }

    /// A new goal within the job; the old one stays in the history.
    pub fn set_goal(
        &self,
        id: i64,
        goal: &str,
        done_when: Option<&str>,
        why: &str,
        now: Ms,
    ) -> Result<Job> {
        self.write(|db| {
            let j = live(db, id)?;
            // The go on the card he has is for the old goal, not this one.
            if j.state == State::Proposed {
                return Err(format!(
                    "job {id} has not started: propose the new goal with action \"start\""
                ));
            }
            let done = done_when.map(clean).unwrap_or_else(|| j.done_when.clone());
            db.execute(
                "UPDATE jobs SET goal = ?, done_when = ? WHERE id = ?",
                params![clean(goal), done, id],
            )
            .map_err(db_err)?;
            event(
                db,
                id,
                "goal",
                &format!(
                    "{} Done when: {done} Why it changed: {}",
                    clean(goal),
                    clean(why)
                ),
                now,
            )?;
            moved(db, id)?;
            must(db, id)
        })
    }

    pub fn add_step(&self, id: i64, title: &str) -> Result<i64> {
        self.write(|db| {
            live(db, id)?;
            add_step(db, id, title)
        })
    }

    /// Finish (`done`) or drop (`dropped`) a step.
    pub fn close_step(&self, id: i64, step: i64, state: &str, result: &str, now: Ms) -> Result<()> {
        self.write(|db| {
            live(db, id)?;
            let n = db
                .execute(
                    "UPDATE job_steps SET state = ?, result = ? WHERE id = ? AND job_id = ? AND state = 'open'",
                    params![state, clean(result), step, id],
                )
                .map_err(db_err)?;
            if n == 0 {
                return Err(format!("job {id} has no open step {step}"));
            }
            event(db, id, "step", &format!("{step} {state}: {}", clean(result)), now)?;
            moved(db, id)
        })
    }

    pub fn note(&self, id: i64, text: &str, now: Ms) -> Result<()> {
        self.write(|db| {
            live(db, id)?;
            event(db, id, "progress", &clean(text), now)?;
            moved(db, id)
        })
    }

    pub fn ask(
        &self,
        id: i64,
        question: &str,
        about: &str,
        options: &[String],
        now: Ms,
    ) -> Result<Decision> {
        self.write(|db| {
            let j = live(db, id)?;
            if j.state == State::Proposed {
                return Err(format!("job {id} has not started yet"));
            }
            let d = add_decision(db, id, "ask", question, about, options, now)?;
            event(db, id, "asked", &d.question, now)?;
            moved(db, id)?;
            Ok(d)
        })
    }

    /// The facts behind a decision changed: an answer to it no longer counts.
    pub fn lapse(&self, id: i64, decision: i64, why: &str, now: Ms) -> Result<()> {
        self.write(|db| {
            live(db, id)?;
            let n = db
                .execute(
                    "UPDATE job_decisions SET state = 'lapsed' WHERE id = ? AND job_id = ? AND kind != 'go' AND state != 'lapsed'",
                    params![decision, id],
                )
                .map_err(db_err)?;
            if n == 0 {
                return Err(format!("job {id} has no such decision {decision}"));
            }
            event(db, id, "lapsed", &format!("decision {decision}: {}", clean(why)), now)
        })
    }

    /// The principal answered in words. The caller has checked who spoke.
    pub fn answer(&self, id: i64, decision: i64, answer: &str, now: Ms) -> Result<Press> {
        self.write(|db| {
            let d = db
                .query_row(
                    "SELECT * FROM job_decisions WHERE id = ? AND job_id = ?",
                    [decision, id],
                    self::decision,
                )
                .optional()
                .map_err(db_err)?
                .ok_or(format!("job {id} has no such decision {decision}"))?;
            if d.kind != "go" || d.state != "open" {
                return settle(db, &d, answer, "words", now);
            }
            // Starting or ending a job is never guessed from free text.
            let said = answer.trim();
            match d.options.iter().find(|o| o.eq_ignore_ascii_case(said)) {
                Some(label) => settle(db, &d, label, "words", now),
                None => Err(format!(
                    "job {id}: nothing recorded. This decision starts the job or drops it, so pass exactly \"{}\", whichever your principal meant; ask him if that is not clear.",
                    d.options.join("\" or \"")
                )),
            }
        })
    }

    /// A decision the principal gives before it is asked, for this job only.
    pub fn grant(&self, id: i64, what: &str, now: Ms) -> Result<()> {
        self.write(|db| {
            live(db, id)?;
            let d = add_decision(db, id, "grant", what, "", &[], now)?;
            settle(db, &d, "yes, given in advance", "words", now).map(|_| ())
        })
    }

    /// A press on a card of this phantom, by the principal, in `conversation`.
    /// `message` identifies the press, so a replay of it is still that press.
    pub fn press(
        &self,
        persona: &str,
        conversation: &str,
        action: &str,
        form: Option<&str>,
        message: &str,
        now: Ms,
    ) -> Result<Press> {
        let Some((token, option)) = parse_action(action) else {
            return Ok(Press::Unknown);
        };
        self.write(|db| {
            let d = db
                .query_row(
                    "SELECT d.* FROM job_decisions d JOIN jobs j ON j.id = d.job_id
                     WHERE d.token = ? AND j.persona = ? AND j.conversation = ?",
                    [token, persona, conversation],
                    decision,
                )
                .optional()
                .map_err(db_err)?;
            let Some(d) = d else {
                return Ok(Press::Unknown);
            };
            let answer = match (option.and_then(|n| d.options.get(n)), form) {
                (Some(label), _) => label.clone(),
                // A form carries the answer itself; it can never start a job.
                (None, Some(values)) if d.kind != "go" => clean(values),
                _ => return Ok(Press::Unknown),
            };
            settle(db, &d, &answer, message, now)
        })
    }

    /// Nothing to do until `at` or until `waiting_for` happens.
    pub fn sleep(&self, id: i64, at: Ms, waiting_for: &str, now: Ms) -> Result<()> {
        self.write(|db| {
            let j = live(db, id)?;
            if !j.state.is_running() {
                return Err(format!("job {id} is {}", j.state.as_str()));
            }
            let state = if waiting_for.trim().is_empty() {
                State::Working
            } else {
                State::Waiting
            };
            db.execute(
                "UPDATE jobs SET state = ?, waiting_for = ?, wake_at = ?, updated_at = ? WHERE id = ?",
                params![state.as_str(), clean(waiting_for), iso(at), iso(now), id],
            )
            .map_err(db_err)?;
            // Outside a run there is no run end to apply it.
            if j.run_started_at.is_none() {
                next_run(db, &j, at)?;
            }
            Ok(())
        })
    }

    /// Something the job may be waiting for happened: run now.
    pub fn nudge(&self, id: i64, why: &str, now: Ms) -> Result<()> {
        self.write(|db| {
            let j = live(db, id)?;
            event(db, id, "woken", &clean(why), now)?;
            nudge(db, &j, now)
        })
    }

    pub fn pause(&self, id: i64, why: &str, now: Ms) -> Result<()> {
        self.write(|db| {
            let j = live(db, id)?;
            if !j.state.is_running() {
                return Err(format!("job {id} is {}", j.state.as_str()));
            }
            pause(db, &j, why, now)
        })
    }

    pub fn resume(&self, id: i64, now: Ms) -> Result<Job> {
        self.write(|db| {
            let j = live(db, id)?;
            if j.state != State::Paused {
                return Err(format!("job {id} is {}, not paused", j.state.as_str()));
            }
            event(db, id, "resumed", "", now)?;
            activate(db, &j, now)?;
            must(db, id)
        })
    }

    /// Done means proven: no open step, no open question, and the proof kept.
    pub fn finish(&self, id: i64, proof: &str, now: Ms) -> Result<()> {
        self.write(|db| {
            let j = live(db, id)?;
            if !j.state.is_running() {
                return Err(format!("job {id} is {}", j.state.as_str()));
            }
            let count = |sql: &str| -> Result<i64> {
                db.query_row(sql, [id], |r| r.get(0)).map_err(db_err)
            };
            let steps = count("SELECT COUNT(*) FROM job_steps WHERE job_id = ? AND state = 'open'")?;
            let asked = count("SELECT COUNT(*) FROM job_decisions WHERE job_id = ? AND state = 'open'")?;
            if steps > 0 || asked > 0 {
                return Err(format!(
                    "job {id} is not done: {steps} open step(s), {asked} unanswered decision(s). Finish or drop each step first; a question that no longer matters can lapse."
                ));
            }
            end(db, &j, State::Done, &format!("proof: {}", clean(proof)), now)
        })
    }

    pub fn stop(&self, id: i64, why: &str, now: Ms) -> Result<()> {
        self.write(|db| end(db, &live(db, id)?, State::Stopped, &clean(why), now))
    }

    /// A run starts: the job as it was, or `None` when there is nothing to run
    /// now. Everything is decided from the state read in this transaction, so
    /// a pause or stop from another process is never overwritten.
    ///
    /// A `run_started_at` that `end_run` never cleared is a run that was cut
    /// off. The session is told once per series of failures, and always when
    /// that run had ended the job. The line stays in `notice` until `told`.
    pub fn begin_run(&self, id: i64, now: Ms) -> Result<Option<Job>> {
        self.write(|db| {
            let j = must(db, id)?;
            let cut_off = j.run_started_at.is_some();
            let goal = short_goal(&j.goal);
            if cut_off {
                event(db, id, "cut-off", "the run ended without signing off", now)?;
                db.execute("UPDATE jobs SET run_started_at = NULL WHERE id = ?", [id])
                    .map_err(db_err)?;
            }
            if !j.state.is_running() {
                if cut_off {
                    set_notice(db, id, &unreported(&j))?;
                }
                return rest_or_retire(db, id, now);
            }
            let failed = j.failed_runs + i64::from(cut_off);
            // What that run asked for still holds: its own sleep, and a break
            // when runs keep dying.
            let asleep = j.wake_at.filter(|at| cut_off && !j.nudged && *at > now);
            let rest = asleep.max((cut_off && failed >= 3).then(|| now + backoff(failed)));
            if cut_off && j.failed_runs == 0 {
                let next = if rest.is_some() {
                    "The next one starts at the time I had planned."
                } else {
                    "The next one picks it up from there."
                };
                let line = format!("A run on \"{goal}\" was cut off before I could report. {next}");
                set_notice(db, id, &line)?;
            }
            if let Some(at) = rest {
                db.execute("UPDATE jobs SET failed_runs = ? WHERE id = ?", params![failed, id])
                    .map_err(db_err)?;
                next_run(db, &j, at)?;
                return Ok(None);
            }
            db.execute(
                "UPDATE jobs SET run_started_at = ?, run_progress = progress, nudged = 0, wake_at = NULL,
                   state = 'working', waiting_for = '', failed_runs = ? WHERE id = ?",
                params![iso(now), failed, id],
            )
            .map_err(db_err)?;
            // As it was: this run is told what the job was waiting for.
            Ok(Some(j))
        })
    }

    /// A run ended, and its sign-off was posted before this: count it, and set
    /// when the next one starts. A line for the session is left in `notice`;
    /// one that is already there and was not delivered stays.
    pub fn end_run(&self, id: i64, ended: Ended, now: Ms) -> Result<()> {
        self.write(|db| {
            let j = must(db, id)?;
            let goal = short_goal(&j.goal);
            db.execute("UPDATE jobs SET run_started_at = NULL WHERE id = ?", [id])
                .map_err(db_err)?;
            if !j.state.is_running() {
                if matches!(ended, Ended::Failed | Ended::Unheard) {
                    set_notice(db, id, &unreported(&j))?;
                }
                return rest_or_retire(db, id, now).map(|_| ());
            }
            if ended == Ended::Gone {
                // Switching the row off paused the job (`row_gone`). Running
                // again means it was resumed since: that newer word stands.
                return next_run(db, &j, now);
            }
            if ended == Ended::Failed {
                let failed = j.failed_runs + 1;
                db.execute("UPDATE jobs SET failed_runs = ? WHERE id = ?", params![failed, id])
                    .map_err(db_err)?;
                event(db, id, "failed", "the run ended with an error", now)?;
                let asleep = j.wake_at.filter(|_| !j.nudged);
                let at = asleep.unwrap_or(now).max(now + backoff(failed));
                next_run(db, &j, at)?;
                if failed == 1 {
                    set_notice(db, id, &format!(
                        "A run on \"{goal}\" failed before I could report. If runs keep failing, I take longer breaks between them."
                    ))?;
                }
                return Ok(());
            }
            let stalled = if j.progress > j.run_progress {
                0
            } else if j.state == State::Waiting {
                j.stalled_runs
            } else {
                j.stalled_runs + 1
            };
            db.execute(
                "UPDATE jobs SET failed_runs = 0, stalled_runs = ? WHERE id = ?",
                params![stalled, id],
            )
            .map_err(db_err)?;
            if stalled >= STALL_PAUSE_RUNS {
                pause(db, &j, "stuck: too many runs without progress", now)?;
                set_notice(db, id, &format!(
                    "I've paused \"{goal}\": {stalled} runs in a row brought no progress. Tell me to continue, or what to change."
                ))?;
                return rest_or_retire(db, id, now).map(|_| ());
            }
            if j.nudged {
                next_run(db, &j, now)?;
            } else if let Some(at) = j.wake_at {
                next_run(db, &j, at)?;
            }
            let stuck = stalled == STALL_ALERT_RUNS && j.stalled_runs < stalled;
            if stuck {
                event(db, id, "stuck", &format!("{stalled} runs without progress"), now)?;
                set_notice(db, id, &format!(
                    "I got stuck on \"{goal}\": {stalled} runs in a row brought no progress. I'm trying another way, and pause if that doesn't help."
                ))?;
            }
            Ok(())
        })
    }

    /// The session has been told `line`. The row of a job that no longer runs
    /// was only kept for that.
    pub fn told(&self, id: i64, line: &str) -> Result<()> {
        self.write(|db| {
            db.execute(
                "UPDATE jobs SET notice = '' WHERE id = ? AND notice = ?",
                params![id, line],
            )
            .map_err(db_err)?;
            let j = must(db, id)?;
            if !j.state.is_running() && j.notice.is_empty() {
                retire_unless_in_run(db, &j)?;
            }
            Ok(())
        })
    }

    /// The task behind a running job was found gone: see [`row_gone`], which
    /// an engine without jobs (after a rollback) does not call.
    pub fn task_gone(&self, id: i64, now: Ms) -> Result<()> {
        self.write(|db| {
            let j = must(db, id)?;
            if j.state.is_running() {
                pause(db, &j, "its schedule was cancelled", now)?;
            }
            Ok(())
        })
    }
}

/// Task row `task_id` was switched off from outside the job (cancelled, its
/// session deleted, this phantom removed from it). The job is paused in the
/// caller's transaction, so it never looks alive while nothing wakes it.
pub fn row_gone(db: &Connection, task_id: i64, why: &str, now: Ms) -> Result<()> {
    let j = db
        .query_row(
            "SELECT * FROM jobs WHERE task_id = ? AND state IN ('working','waiting')",
            [task_id],
            job,
        )
        .optional()
        .map_err(db_err)?;
    match j {
        Some(j) => pause(db, &j, why, now),
        None => Ok(()),
    }
}

fn db_err(e: rusqlite::Error) -> String {
    format!("job store: {e}")
}

fn get(db: &Connection, id: i64) -> Result<Option<Job>> {
    db.query_row("SELECT * FROM jobs WHERE id = ?", [id], job)
        .optional()
        .map_err(db_err)
}

fn must(db: &Connection, id: i64) -> Result<Job> {
    get(db, id)?.ok_or(format!("job {id} not found"))
}

/// The job, refused when it is over: a finished job's record is closed.
fn live(db: &Connection, id: i64) -> Result<Job> {
    let j = must(db, id)?;
    if j.state.is_over() {
        return Err(format!("job {id} is {}", j.state.as_str()));
    }
    Ok(j)
}

fn live_in(db: &Connection, persona: &str, conversation: &str) -> Result<Option<Job>> {
    db.query_row(
        "SELECT * FROM jobs WHERE persona = ? AND conversation = ? AND state NOT IN ('done','stopped')
         ORDER BY id DESC LIMIT 1",
        [persona, conversation],
        job,
    )
    .optional()
    .map_err(db_err)
}

fn event(db: &Connection, id: i64, kind: &str, detail: &str, now: Ms) -> Result<()> {
    db.execute(
        "INSERT INTO job_events (job_id, at, kind, detail) VALUES (?, ?, ?, ?)",
        params![id, iso(now), kind, detail],
    )
    .map_err(db_err)?;
    db.execute(
        "UPDATE jobs SET updated_at = ? WHERE id = ?",
        params![iso(now), id],
    )
    .map_err(db_err)?;
    Ok(())
}

/// The work moved forward: this run is not a stalled one.
fn moved(db: &Connection, id: i64) -> Result<()> {
    db.execute("UPDATE jobs SET progress = progress + 1 WHERE id = ?", [id])
        .map_err(db_err)?;
    Ok(())
}

fn add_step(db: &Connection, id: i64, title: &str) -> Result<i64> {
    db.execute(
        "INSERT INTO job_steps (job_id, title) VALUES (?, ?)",
        params![id, clean(title)],
    )
    .map_err(db_err)?;
    Ok(db.last_insert_rowid())
}

fn add_decision(
    db: &Connection,
    id: i64,
    kind: &str,
    question: &str,
    about: &str,
    options: &[String],
    now: Ms,
) -> Result<Decision> {
    let token: String = crate::memory::store::random_uuid()
        .chars()
        .filter(|c| *c != '-')
        .take(12)
        .collect();
    let options: Vec<String> = options.iter().map(|o| clean(o)).collect();
    db.execute(
        "INSERT INTO job_decisions (job_id, token, kind, question, about, options, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?)",
        params![
            id,
            token,
            kind,
            clean(question),
            clean(about),
            serde_json::json!(options).to_string(),
            iso(now)
        ],
    )
    .map_err(db_err)?;
    db.query_row(
        "SELECT * FROM job_decisions WHERE id = ?",
        [db.last_insert_rowid()],
        decision,
    )
    .map_err(db_err)
}

/// Record one answer. The first one counts; everything after it changes
/// nothing.
fn settle(db: &Connection, d: &Decision, answer: &str, by: &str, now: Ms) -> Result<Press> {
    let j = must(db, d.job_id)?;
    let recorded = |answer: &str| Press::Recorded {
        job: j.id,
        question: d.question.clone(),
        answer: answer.to_string(),
    };
    if d.state == "answered" {
        // The same press read twice (its turn, after its arrival).
        if by != "words" && d.answered_by == by {
            return Ok(recorded(&d.answer));
        }
        return Ok(Press::Already {
            job: j.id,
            answer: d.answer.clone(),
        });
    }
    if d.state != "open" || j.state.is_over() {
        return Ok(Press::Lapsed { job: j.id });
    }
    let answer = clean(answer);
    db.execute(
        "UPDATE job_decisions SET state = 'answered', answer = ?, answered_by = ?, answered_at = ? WHERE id = ?",
        params![answer, by, iso(now), d.id],
    )
    .map_err(db_err)?;
    event(
        db,
        j.id,
        "decided",
        &format!("{} -> {answer}", d.question),
        now,
    )?;
    if d.kind == "go" {
        if d.options.first() == Some(&answer) {
            activate(db, &j, now)?;
        } else {
            end(db, &j, State::Stopped, "not now", now)?;
        }
    } else {
        nudge(db, &j, now)?;
    }
    Ok(recorded(&answer))
}

/// Give the job a live task row, due now: the one it has, or a new one.
fn activate(db: &Connection, j: &Job, now: Ms) -> Result<()> {
    // The row of a job that is over may live until its last run has reported.
    let other: Option<i64> = db
        .query_row(
            "SELECT id FROM tasks WHERE persona = ? AND deliver_to = ? AND active = 1 AND id != ?
               AND id NOT IN (SELECT task_id FROM jobs
                              WHERE task_id IS NOT NULL AND state IN ('done','stopped'))",
            params![j.persona, j.conversation, j.task_id.unwrap_or(-1)],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_err)?;
    if let Some(other) = other {
        return Err(format!(
            "task {other} already reports in this session; cancel it first"
        ));
    }
    let revived = match j.task_id {
        Some(t) => db
            .execute(
                "UPDATE tasks SET active = 1, next_run_at = ? WHERE id = ?",
                params![iso(now), t],
            )
            .map_err(db_err)?,
        None => 0,
    };
    let task_id = if revived > 0 {
        j.task_id
    } else {
        // An engine without jobs (after a rollback) runs this row as a plain
        // loop, so the prompt says what is going on.
        let prompt = format!(
            "Continue job {} (see `phantombot job show {}`). Goal: {}",
            j.id, j.id, j.goal
        );
        db.execute(
            "INSERT INTO tasks (persona, description, schedule, prompt, created_at, next_run_at,
               next_review_at, active, one_off, silent, created_by, trusted, deliver_to)
             VALUES (?, ?, ?, ?, ?, ?, ?, 1, 0, 0, 'job', 1, ?)",
            params![
                j.persona,
                format!("Job {}: {}", j.id, short_goal(&j.goal)),
                j.schedule,
                prompt,
                iso(now),
                iso(now),
                iso(now + NO_REVIEW_MS),
                j.conversation
            ],
        )
        .map_err(db_err)?;
        Some(db.last_insert_rowid())
    };
    db.execute(
        "UPDATE jobs SET state = 'working', task_id = ?, stalled_runs = 0, failed_runs = 0,
           waiting_for = '', wake_at = NULL, nudged = 0, notice = '' WHERE id = ?",
        params![task_id, j.id],
    )
    .map_err(db_err)?;
    Ok(())
}

fn next_run(db: &Connection, j: &Job, at: Ms) -> Result<()> {
    if let Some(t) = j.task_id {
        db.execute(
            "UPDATE tasks SET next_run_at = ? WHERE id = ? AND active = 1",
            params![iso(at), t],
        )
        .map_err(db_err)?;
    }
    Ok(())
}

fn nudge(db: &Connection, j: &Job, now: Ms) -> Result<()> {
    if !j.state.is_running() {
        return Ok(());
    }
    db.execute("UPDATE jobs SET nudged = 1 WHERE id = ?", [j.id])
        .map_err(db_err)?;
    next_run(db, j, now)
}

/// A job that does not run now: its row goes, or comes back later while the
/// session still has to be told something.
fn rest_or_retire(db: &Connection, id: i64, now: Ms) -> Result<Option<Job>> {
    let j = must(db, id)?;
    if j.notice.is_empty() {
        retire_task(db, &j)?;
    } else {
        next_run(db, &j, now + backoff(1))?;
    }
    Ok(None)
}

fn retire_task(db: &Connection, j: &Job) -> Result<()> {
    if let Some(t) = j.task_id {
        db.execute("UPDATE tasks SET active = 0 WHERE id = ?", [t])
            .map_err(db_err)?;
    }
    Ok(())
}

/// A run that is still going, or died, has yet to report, and so has a line
/// that was not delivered: the row stays, so the scheduler comes back for it.
fn retire_unless_in_run(db: &Connection, j: &Job) -> Result<()> {
    if j.run_started_at.is_some() || !j.notice.is_empty() {
        return Ok(());
    }
    retire_task(db, j)
}

/// Keep `line` with the job until `told`. Only a newer line replaces it, or
/// the principal who starts the job again; a run without news never does. It
/// can arrive late, so it must still be true then.
fn set_notice(db: &Connection, id: i64, line: &str) -> Result<()> {
    db.execute("UPDATE jobs SET notice = ? WHERE id = ?", params![line, id])
        .map_err(db_err)?;
    Ok(())
}

fn pause(db: &Connection, j: &Job, why: &str, now: Ms) -> Result<()> {
    db.execute("UPDATE jobs SET state = 'paused' WHERE id = ?", [j.id])
        .map_err(db_err)?;
    retire_unless_in_run(db, j)?;
    event(db, j.id, "paused", &clean(why), now)
}

fn end(db: &Connection, j: &Job, state: State, why: &str, now: Ms) -> Result<()> {
    db.execute(
        "UPDATE jobs SET state = ? WHERE id = ?",
        params![state.as_str(), j.id],
    )
    .map_err(db_err)?;
    db.execute(
        "UPDATE job_decisions SET state = 'lapsed' WHERE job_id = ? AND state = 'open'",
        [j.id],
    )
    .map_err(db_err)?;
    retire_unless_in_run(db, j)?;
    event(db, j.id, state.as_str(), why, now)
}

/// The action id a card button carries for option `n` of a decision.
pub fn action_id(d: &Decision, n: usize) -> String {
    format!("job:{}:{}", d.token, n + 1)
}

/// `job:<token>` or `job:<token>:<n>` as (token, option index).
fn parse_action(action: &str) -> Option<(&str, Option<usize>)> {
    let rest = action.strip_prefix("job:")?;
    match rest.split_once(':') {
        Some((token, n)) => Some((token, Some(n.parse::<usize>().ok()?.checked_sub(1)?))),
        None => Some((rest, None)),
    }
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;

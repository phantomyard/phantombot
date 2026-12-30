//! What a job's run and the turns in its session are told. Always built from
//! the live record, never from a copy made at the start.

use super::store::{short_goal, Decision, Job, JobStore, Result, State, STALL_ALERT_RUNS};

/// How much history one run reads; `pbot_job show` has the same.
const EVENTS: usize = 25;

fn decision_line(d: &Decision) -> String {
    let about = if d.about.is_empty() {
        String::new()
    } else {
        format!(" (about: {})", d.about)
    };
    let state = match d.state.as_str() {
        "answered" => format!("ANSWERED: {}", d.answer),
        "lapsed" => "lapsed, no longer counts".to_string(),
        _ if d.options.is_empty() => "NOT ANSWERED YET (that is not a yes)".to_string(),
        _ => format!(
            "NOT ANSWERED YET (that is not a yes); answers: {}",
            d.options.join(" | ")
        ),
    };
    format!("- decision {}: {}{about} -> {state}", d.id, d.question)
}

/// The whole record as text (`show`, and the body of a run's prompt).
pub fn record(st: &JobStore, job: &Job) -> Result<String> {
    let mut out = format!(
        "Job {} ({})\nGoal: {}\nDone when: {}\n",
        job.id,
        job.state.as_str(),
        job.goal,
        job.done_when
    );
    out.push_str(&format!(
        "Undo: {}\n",
        if job.undo.is_empty() {
            "not stated"
        } else {
            &job.undo
        }
    ));
    if !job.waiting_for.is_empty() {
        out.push_str(&format!("Was waiting for: {}\n", job.waiting_for));
    }
    out.push_str("\nSteps:\n");
    let steps = st.steps(job.id)?;
    if steps.is_empty() {
        out.push_str("(none yet)\n");
    }
    for s in steps {
        let result = if s.result.is_empty() {
            String::new()
        } else {
            format!(" -> {}", s.result)
        };
        out.push_str(&format!(
            "- step {} [{}] {}{result}\n",
            s.id, s.state, s.title
        ));
    }
    let decisions = st.decisions(job.id)?;
    if !decisions.is_empty() {
        out.push_str("\nYour principal's decisions (recorded by the runtime):\n");
        for d in &decisions {
            out.push_str(&decision_line(d));
            out.push('\n');
        }
    }
    out.push_str("\nHistory, newest last:\n");
    for e in st.events(job.id, EVENTS)? {
        out.push_str(&format!("- {} {}: {}\n", e.at, e.kind, e.detail));
    }
    Ok(out)
}

/// The prompt of one run.
pub fn run(st: &JobStore, job: &Job) -> Result<String> {
    let mut out = format!(
        "You are working alone on a job your principal gave you. This is its record as it stands now; it overrides anything you remember about the job.\n\n{}\n",
        record(st, job)?
    );
    if job.stalled_runs >= STALL_ALERT_RUNS {
        out.push_str(&format!(
            "YOU ARE STUCK: {} runs in a row recorded no progress. Do not repeat what you did. Take another approach, hand the step to a teammate, or ask your principal the one question that unblocks it.\n\n",
            job.stalled_runs
        ));
    }
    out.push_str(RULES);
    Ok(out)
}

const RULES: &str = r##"Do the next useful work now, for as long as it moves forward.
- Record as you go with `pbot_job`: `step` (the id above + result closes one; title alone adds a new one), `note` for other real progress. A run that records nothing counts as stuck.
- You learned something that changes the goal within the same aim: `goal` with why, and say so in your sign-off. If the aim, the cost or something hard to undo changes, `ask` first.
- A decision that is your principal's: `ask`, put its buttons on your card, and carry on with steps that do not depend on it. Never act on an unanswered or lapsed decision. Facts changed after an answer (another amount, a new version): `lapse` it and ask again.
- Never put a secret in the record, only its vault name.

End the run in one of these ways:
- More to do: `sleep` with `in` for when to go on (without it you wake at the normal rhythm).
- Nothing to do until something OUTSIDE this job happens (a reply, a delivery): `sleep` with `in` and `for` (what you wait for). Your own next step is not something to wait for.
- Everything proven: `done` with the proof. Open steps or questions refuse it.
Then sign off. Your final reply is posted in the session."##;

/// How a run signs off, instead of the plain group-loop instruction.
pub fn sign_off(conversation: &str) -> String {
    format!(
        r##"# Sign-off

Your final reply is posted in the PhantomChat session `{conversation}`, once, as
the sign-off of this run: a 1-2 line plain-text summary, then one ```openui
card saying what got done, what is next, when or on what you wake again, and
what you need from your principal (or nothing). Do not call
`phantombot notify`; the runtime delivers it.
If you woke and found nothing changed, end with exactly SILENT as your final
text: nothing is posted.

# Teammates

Working alone in the background changes nothing about teamwork. Whenever the
work needs a phantom (a review, a question, a step), put their @name in the
plain text of your sign-off, as many as the work needs. Mid-run, post it with
`pbot_group {{action:"post", message:"...", group:"{conversation}"}}`.
Not in the session yet? Add them first:
`pbot_group {{action:"add", member:"<name>", group:"{conversation}"}}`.
They can mention you and each other; that starts a turn of yours in the
session, which can `wake` this job. No @ for thanks or status.

{}"##,
        crate::channels::prompts::PHANTOMCHAT_CARDS_INSTRUCTION
    )
}

/// The line a turn in the session reads about its job.
pub fn here(job: &Job, open: usize) -> String {
    let state = match job.state {
        State::Proposed => "proposed, waiting for your principal's go",
        State::Paused => "paused",
        State::Waiting => "waiting",
        _ => "working in the background",
    };
    let asked = match open {
        0 => String::new(),
        n => format!(" Unanswered decisions: {n}."),
    };
    format!(
        "- Job {} here is {state}. Goal: {}{asked} Read it with pbot_job {{action:\"show\"}} before you talk about it. If this message is news for it, `wake` it; if your principal changes, pauses, resumes or stops it, or answers in words, record that first.",
        job.id,
        short_goal(&job.goal)
    )
}

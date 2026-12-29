use super::*;

const T0: Ms = 1_797_782_700_000;
const MIN: Ms = 60_000;
const SESSION: &str = "phantomchat:group:abc";

struct Fix {
    dir: tempfile::TempDir,
    st: JobStore,
}

fn fix() -> Fix {
    let dir = tempfile::tempdir().unwrap();
    let st = JobStore::open(&dir.path().join("memory.sqlite")).unwrap();
    Fix { dir, st }
}

impl Fix {
    fn new_job(&self, go: Option<&str>) -> (Job, Option<Decision>) {
        let new = NewJob {
            persona: "omar",
            conversation: SESSION,
            goal: "Sort receipts",
            done_when: "all filed",
            undo: "",
            schedule: "*/10 * * * *",
            steps: &["January".into()],
            go,
        };
        self.st.create(&new, T0).unwrap()
    }

    fn started(&self) -> i64 {
        self.new_job(Some("go on")).0.id
    }

    fn task(&self, id: i64) -> crate::tasks::store::Task {
        let job = self.st.get(id).unwrap().unwrap();
        let tasks = crate::tasks::store::open_write(&self.dir.path().join("memory.sqlite"));
        tasks.unwrap().get(job.task_id.unwrap()).unwrap().unwrap()
    }

    fn press(&self, action: &str, message: &str) -> Press {
        self.st
            .press("omar", SESSION, action, None, message, T0 + MIN)
            .unwrap()
    }

    fn notice(&self, id: i64) -> String {
        self.st.get(id).unwrap().unwrap().notice
    }

    fn state(&self, id: i64) -> State {
        self.st.get(id).unwrap().unwrap().state
    }
}

fn labels(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

#[test]
fn a_proposal_runs_nothing_until_start_is_pressed() {
    let f = fix();
    let (job, go) = f.new_job(None);
    let go = go.unwrap();
    assert_eq!((job.state, job.task_id), (State::Proposed, None));
    let start = action_id(&go, 0);
    assert!(matches!(f.press(&start, "m1"), Press::Recorded { .. }));
    assert_eq!(f.state(job.id), State::Working);
    let task = f.task(job.id);
    assert!(task.active && task.trusted);
    assert_eq!(task.deliver_to.as_deref(), Some(SESSION));
    assert_eq!(task.created_by, "job");
    // A double press, and "Not now" after "Start", change nothing.
    assert!(matches!(f.press(&start, "m2"), Press::Already { .. }));
    assert!(matches!(
        f.press(&action_id(&go, 1), "m3"),
        Press::Already { .. }
    ));
    assert_eq!(f.state(job.id), State::Working);
}

#[test]
fn not_now_ends_the_proposal_and_a_new_one_outdates_the_old_card() {
    let f = fix();
    let (first, go) = f.new_job(None);
    let old = go.unwrap();
    let (second, go) = f.new_job(None);
    assert_eq!(f.state(first.id), State::Stopped);
    assert_eq!(
        f.press(&action_id(&old, 0), "m1"),
        Press::Lapsed { job: first.id }
    );
    f.press(&action_id(&go.unwrap(), 1), "m2");
    assert_eq!(f.state(second.id), State::Stopped);
    assert!(f.st.live_in("omar", SESSION).unwrap().is_none());
}

#[test]
fn a_press_counts_once_for_the_right_job_only() {
    let f = fix();
    let id = f.started();
    let d =
        f.st.ask(id, "Pay 120?", "EUR 120", &labels(&["Pay", "Wait"]), T0)
            .unwrap();
    let pay = action_id(&d, 0);
    let elsewhere = |persona: &str, conversation: &str| {
        f.st.press(persona, conversation, &pay, None, "m0", T0)
            .unwrap()
    };
    assert_eq!(elsewhere("kai", SESSION), Press::Unknown);
    assert_eq!(elsewhere("omar", "phantomchat:group:zzz"), Press::Unknown);
    for junk in ["job:nope:1", "job:", "job:x:0", "pay"] {
        assert_eq!(f.press(junk, "m0"), Press::Unknown, "{junk}");
    }
    let first = f.press(&pay, "m1");
    assert!(matches!(&first, Press::Recorded { answer, .. } if answer == "Pay"));
    // The same message read again at its turn is still that press.
    assert_eq!(f.press(&pay, "m1"), first);
    assert!(matches!(
        f.press(&action_id(&d, 1), "m2"),
        Press::Already { .. }
    ));
    // The amount changed: the answer no longer counts, nor does the old card.
    f.st.lapse(id, d.id, "now EUR 180", T0).unwrap();
    assert_eq!(f.press(&pay, "m3"), Press::Lapsed { job: id });
    assert_eq!(f.st.decisions(id).unwrap()[0].state, "lapsed");
}

#[test]
fn a_form_answers_a_question_but_never_starts_a_job() {
    let f = fix();
    let (_, go) = f.new_job(None);
    let action = format!("job:{}", go.unwrap().token);
    let form = |action: &str| {
        f.st.press("omar", SESSION, action, Some("amount: \"5\""), "m", T0)
            .unwrap()
    };
    assert_eq!(form(&action), Press::Unknown);
    let id = f.started();
    let d = f.st.ask(id, "Which amount?", "", &[], T0).unwrap();
    assert!(matches!(
        form(&format!("job:{}", d.token)),
        Press::Recorded { .. }
    ));
}

#[test]
fn an_answer_during_a_run_wakes_the_job_right_after_it() {
    let f = fix();
    let id = f.started();
    let d =
        f.st.ask(id, "Send it?", "", &labels(&["Send", "Wait"]), T0)
            .unwrap();
    f.st.begin_run(id, T0).unwrap();
    f.press(&action_id(&d, 0), "m1");
    // The run had not seen the answer when it went to sleep.
    f.st.sleep(id, T0 + 60 * MIN, "his answer", T0).unwrap();
    f.st.end_run(id, Ended::Ok, T0 + 2 * MIN).unwrap();
    assert_eq!(f.task(id).next_run_at, T0 + 2 * MIN);
}

#[test]
fn sleep_sets_the_next_run_and_waiting_is_not_stalling() {
    let f = fix();
    let id = f.started();
    for n in 0..10 {
        let now = T0 + n * 60 * MIN;
        let job = f.st.begin_run(id, now).unwrap();
        assert_eq!(f.notice(id), "");
        assert_eq!(job.unwrap().waiting_for, if n == 0 { "" } else { "Lena" });
        f.st.sleep(id, now + 60 * MIN, "Lena", now).unwrap();
        f.st.end_run(id, Ended::Ok, now).unwrap();
        assert_eq!(f.notice(id), "");
        assert_eq!(f.task(id).next_run_at, now + 60 * MIN);
    }
    assert_eq!(f.state(id), State::Waiting);
    f.st.nudge(id, "Lena replied", T0 + 5 * MIN).unwrap();
    assert_eq!(f.task(id).next_run_at, T0 + 5 * MIN);
}

#[test]
fn progress_clears_the_stall_count() {
    let f = fix();
    let id = f.started();
    for _ in 0..2 {
        f.st.begin_run(id, T0).unwrap();
        f.st.end_run(id, Ended::Ok, T0).unwrap();
    }
    assert_eq!(f.st.get(id).unwrap().unwrap().stalled_runs, 2);
    f.st.begin_run(id, T0).unwrap();
    let step = f.st.steps(id).unwrap()[0].id;
    f.st.close_step(id, step, "done", "12 filed", T0).unwrap();
    f.st.end_run(id, Ended::Ok, T0).unwrap();
    assert_eq!(f.st.get(id).unwrap().unwrap().stalled_runs, 0);
}

#[test]
fn a_job_whose_runs_keep_dying_takes_breaks() {
    let f = fix();
    let id = f.started();
    f.st.begin_run(id, T0).unwrap();
    let mut lines = 0;
    for n in 1..=2 {
        assert!(f.st.begin_run(id, T0 + n * MIN).unwrap().is_some());
        let line = f.notice(id);
        lines += usize::from(!line.is_empty());
        f.st.told(id, &line).unwrap();
    }
    assert_eq!(lines, 1);
    assert!(f.st.begin_run(id, T0 + 3 * MIN).unwrap().is_none());
    assert_eq!(f.task(id).next_run_at, T0 + 43 * MIN);
    assert!(f.st.begin_run(id, T0 + 43 * MIN).unwrap().is_some());
}

#[test]
fn done_needs_every_step_and_question_closed() {
    let f = fix();
    let id = f.started();
    assert!(f
        .st
        .finish(id, "list", T0)
        .unwrap_err()
        .contains("1 open step"));
    let step = f.st.steps(id).unwrap()[0].id;
    f.st.close_step(id, step, "done", "ok", T0).unwrap();
    let d =
        f.st.ask(id, "Send?", "", &labels(&["Yes", "No"]), T0)
            .unwrap();
    assert!(f.st.finish(id, "list", T0).is_err());
    f.st.answer(id, d.id, "Yes", T0).unwrap();
    f.st.finish(id, "list", T0).unwrap();
    assert_eq!(f.state(id), State::Done);
    assert!(!f.task(id).active);
    assert!(f.st.note(id, "more", T0).is_err());
}

#[test]
fn pause_and_resume_keep_the_record_and_the_task_row() {
    let f = fix();
    let id = f.started();
    let row = f.task(id).id;
    f.st.pause(id, "he asked", T0).unwrap();
    assert!(!f.task(id).active);
    // A press while paused is kept but starts nothing.
    let d =
        f.st.ask(id, "Ok?", "", &labels(&["Yes", "No"]), T0)
            .unwrap();
    f.press(&action_id(&d, 0), "m1");
    assert!(!f.task(id).active);
    f.st.resume(id, T0 + 5 * MIN).unwrap();
    let task = f.task(id);
    assert_eq!((task.id, task.active), (row, true));
    assert_eq!(task.next_run_at, T0 + 5 * MIN);
}

#[test]
fn a_changed_goal_keeps_the_old_one_in_the_history() {
    let f = fix();
    let id = f.started();
    f.st.set_goal(id, "Only travel", None, "he said so", T0)
        .unwrap();
    let events = f.st.events(id, 50).unwrap();
    let goals: Vec<_> = events.iter().filter(|e| e.kind == "goal").collect();
    assert!(goals[0].detail.contains("Sort receipts"));
    assert!(goals[1].detail.contains("Only travel"));
    assert_eq!(f.st.get(id).unwrap().unwrap().done_when, "all filed");
}

#[test]
fn a_notice_is_one_short_line_that_wakes_nobody() {
    let line = short_goal(&format!("Ask @Kai\nand {}", "x".repeat(200)));
    assert!(line.starts_with("Ask Kai and"));
    assert_eq!(line.chars().count(), 80);
}

#[test]
fn a_run_that_fails_after_done_still_tells_the_session() {
    let f = fix();
    let id = f.started();
    f.st.begin_run(id, T0).unwrap();
    let step = f.st.steps(id).unwrap()[0].id;
    f.st.close_step(id, step, "done", "ok", T0).unwrap();
    f.st.finish(id, "all filed", T0).unwrap();
    f.st.end_run(id, Ended::Failed, T0).unwrap();
    let line = f.notice(id);
    assert!(line.contains("is done"), "{line}");
    // The row lives until that line has arrived, and no longer.
    assert!(f.task(id).active);
    f.st.told(id, &line).unwrap();
    assert!(!f.task(id).active);
}

#[test]
fn a_sleep_outlives_the_run_that_asked_for_it() {
    let f = fix();
    let id = f.started();
    let tomorrow = T0 + 24 * 60 * MIN;
    f.st.begin_run(id, T0).unwrap();
    f.st.sleep(id, tomorrow, "Lena", T0).unwrap();
    // Killed before `end_run`: the row is still due, and is claimed again.
    assert!(f.st.begin_run(id, T0 + MIN).unwrap().is_none());
    assert!(f.notice(id).contains("at the time I had planned"));
    assert_eq!(f.task(id).next_run_at, tomorrow);
    assert_eq!(f.state(id), State::Waiting);
    let job = f.st.begin_run(id, tomorrow).unwrap().unwrap();
    assert_eq!(job.waiting_for, "Lena");
    // A run that slept and then failed keeps its deadline too.
    f.st.sleep(id, tomorrow + 600 * MIN, "", tomorrow).unwrap();
    f.st.end_run(id, Ended::Failed, tomorrow).unwrap();
    assert_eq!(f.task(id).next_run_at, tomorrow + 600 * MIN);
}

#[test]
fn news_during_a_lost_run_wins_over_its_sleep() {
    let f = fix();
    let id = f.started();
    f.st.begin_run(id, T0).unwrap();
    f.st.sleep(id, T0 + 600 * MIN, "Lena", T0).unwrap();
    f.st.nudge(id, "Lena replied", T0).unwrap();
    assert!(f.st.begin_run(id, T0 + MIN).unwrap().is_some());
}

#[test]
fn a_pause_or_stop_just_before_the_run_starts_is_kept() {
    let f = fix();
    let id = f.started();
    f.st.pause(id, "he asked", T0).unwrap();
    assert!(f.st.begin_run(id, T0).unwrap().is_none());
    assert_eq!(f.state(id), State::Paused);
    f.st.stop(id, "he asked", T0).unwrap();
    assert!(f.st.begin_run(id, T0).unwrap().is_none());
    assert_eq!((f.state(id), f.task(id).active), (State::Stopped, false));
    assert_eq!(f.notice(id), "");
}

#[test]
fn a_job_stopped_in_the_middle_of_a_run_makes_room_for_the_next() {
    let f = fix();
    let old = f.started();
    f.st.begin_run(old, T0).unwrap();
    f.st.stop(old, "he asked", T0).unwrap();
    // Its run is still going; that does not block a new job.
    assert!(f.task(old).active);
    let new = f.started();
    f.st.end_run(old, Ended::Ok, T0).unwrap();
    assert!(!f.task(old).active && f.task(new).active);
}

#[test]
fn a_cancelled_task_row_pauses_its_job_at_once() {
    let f = fix();
    let id = f.started();
    f.st.begin_run(id, T0).unwrap();
    let path = f.dir.path().join("memory.sqlite");
    let tasks = crate::tasks::store::open_write(&path).unwrap();
    assert_eq!(tasks.cancel(f.task(id).id), Some(true));
    assert_eq!(f.state(id), State::Paused);
    f.st.end_run(id, Ended::Ok, T0).unwrap();
    assert_eq!((f.state(id), f.task(id).active), (State::Paused, false));
}

#[test]
fn a_job_paused_or_stopped_with_an_untold_line_keeps_its_row_until_told() {
    let f = fix();
    let id = f.started();
    f.st.begin_run(id, T0).unwrap();
    f.st.end_run(id, Ended::Failed, T0).unwrap();
    f.st.stop(id, "he asked", T0).unwrap();
    assert!(f.task(id).active);
    assert!(f.st.begin_run(id, T0 + MIN).unwrap().is_none());
    f.st.told(id, &f.notice(id)).unwrap();
    assert!(!f.task(id).active);
}

#[test]
fn a_resume_after_the_session_came_back_outlives_the_old_wake() {
    let f = fix();
    let id = f.started();
    let path = f.dir.path().join("memory.sqlite");
    let tasks = crate::tasks::store::open_write(&path).unwrap();
    for (n, resumed) in [true, false].into_iter().enumerate() {
        let now = T0 + n as Ms * 60 * MIN;
        f.st.begin_run(id, now).unwrap();
        // The wake finds the session gone and switches the row off ...
        let row = f.task(id).id;
        assert_eq!(tasks.deactivate_with_reason(row, "gone", now), Some(true));
        assert_eq!(f.state(id), State::Paused);
        // ... it comes back and the job is resumed before that wake closes.
        if resumed {
            f.st.resume(id, now + MIN).unwrap();
        }
        tasks
            .record_run(row, now, |_, _| Some(now + 10 * MIN))
            .unwrap();
        f.st.end_run(id, Ended::Gone, now + 2 * MIN).unwrap();
        let (job, task) = (f.st.get(id).unwrap().unwrap(), f.task(id));
        assert!(job.run_started_at.is_none());
        assert_eq!(
            (job.state == State::Working, task.active),
            (resumed, resumed)
        );
        if resumed {
            // It goes on at once, and as a fresh run, not a cut-off one.
            assert_eq!(task.next_run_at, now + 2 * MIN);
            assert!(f.st.begin_run(id, now + 3 * MIN).unwrap().is_some());
            assert_eq!(f.notice(id), "");
            f.st.end_run(id, Ended::Ok, now + 3 * MIN).unwrap();
        }
    }
}

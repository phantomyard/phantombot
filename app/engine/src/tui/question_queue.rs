//! The app's question screens across threads (`src/tui/App.tsx`'s `ask*`
//! helpers in the running app), R8b.
//!
//! [`super::app_questions::QuestionHost`] is synchronous: a flow asks and gets
//! its answer back on the spot (`ask_confirm` → `bool`). In the running app
//! the question is a SCREEN drawn by the event loop and the answer arrives on
//! a keystroke, so the flow runs on a worker thread and talks to the loop
//! through a channel pair:
//!
//! ```text
//! worker thread (the flow)            loop thread (the app)
//!   FlowQuestions  ── ScreenQuestion ─▶  QuestionPump
//!                  ◀── ScreenAnswer ──   parks the screen on the router; the
//!                                        key's HostCommand answer comes back
//! ```
//!
//! [`FlowQuestions`] is the [`QuestionHost`] the flow asks; [`QuestionPump`]
//! is the loop's end — it drains the questions the worker asked
//! ([`QuestionPump::try_next`]), the loop parks each on the router, and the
//! answer is handed back with [`QuestionPump::answer`] or routed straight
//! from the `HostCommand` a key produced ([`QuestionPump::answer_command`]).
//!
//! The brain test is two messages: its probe is a closure over the flow's own
//! state (not `Send`), so the worker asks for the screen, runs the probe while
//! the screen shows `Testing`, and then sends the outcome for it to draw
//! ([`super::brain_test::BrainTestState::probe_result`] /
//! [`super::brain_test::BrainTestState::probe_error`]) and takes the
//! apply/retry verdict. `esc` while testing dismisses the screen at once; the
//! flow itself resumes when the probe returns.
//!
//! The last message is [`ScreenQuestion::FlowDone`]: the flow is over and its
//! result notice is what the notice bar ends on — the loop lands it, ends the
//! prompting latch and refreshes, the TS `finally` around every flow.
//!
//! The loop sleeps until something wakes it, so every message also calls the
//! `wake` given to [`question_channel`] (the mount sends `Wake::Changed`).
//!
//! Deliberately free of a terminal, a loop and a clock: two channels and the
//! [`QuestionHost`] impl, so the hand-off is pinned by tests with two threads.

use std::sync::mpsc::{channel as mpsc_channel, Receiver, Sender};

use super::app_dispatch::HostCommand;
use super::app_questions::{ProbeAnswer, QuestionHost};
use super::ask::AskRequest;
use super::brain_test::{BrainTestRequest, BrainTestResult};
use super::choose::ChooseRequest;
use super::confirm::ConfirmRequest;
use super::reembed::ReembedState;
use super::search_list::SearchListRequest;

/// One thing a flow asks the screen for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScreenQuestion {
    /// `askConfirmValue` — yes/no; `esc` is the same answer as No.
    Confirm(ConfirmRequest),
    /// `askValue` — the typed value (`esc` answers `None`).
    Value(AskRequest),
    /// `askChoice` — the picked value (`esc` answers `None`).
    Choice(ChooseRequest),
    /// `askSearch` — the searchable list's pick (`esc` answers `None`).
    Search(SearchListRequest),
    /// `askBrainTest` — park the test screen on its `Testing` stage (spinner,
    /// `esc` cancels); the worker runs the probe while it is up.
    BrainTest(BrainTestRequest),
    /// The probe of the parked brain test answered: draw the outcome and ask
    /// for the verdict. Ignore it when no brain test is parked any more (the
    /// user cancelled just before it arrived).
    BrainTestProbed(ProbeAnswer),
    /// The notice bar (`setNotice`); no answer is waited for.
    Note { title: String, body: String },
    /// The re-embed panel opens (`setReembed({ space, state })` before the
    /// write). One-way, like `Note`: the loop parks the overlay on the router.
    ReembedOpened { space: String, state: ReembedState },
    /// `onProgress` — the panel's counts advance (`setReembed(prev => ...)`).
    /// One-way; a panel already closed stays closed (`update_reembed` is a
    /// no-op with nothing parked).
    ReembedProgress(ReembedState),
    /// The write returned: the panel closes (`setReembed(undefined)`).
    ReembedClosed,
    /// Open the in-app editor on this file: the identity picker's answer
    /// (`setEditorPath(choice); go("editor")` in `App.tsx`). A one-way
    /// message like `Note` — nothing is asked back.
    OpenEditor(String),
    /// The MCP row's delete went through: the server is gone from the
    /// persona's registry, so the screen's list drops the row
    /// (`setMcpServers(rows => rows?.filter(r => r.name !== name))` in
    /// `App.tsx`), before the flow's `FlowDone` notice lands. One-way, like
    /// `Note`.
    McpRowRemoved(String),
    /// The flow returned (or died): its result notice, which the loop lands
    /// on the notice bar and ends the prompting latch on (`finally {
    /// setPrompting(false); await refresh(); }`).
    FlowDone(String),
    /// The persona was created or resumed and the app lands on it
    /// (`setPersonaName(name); nav = []; setScreen("persona")` — the wizard's
    /// `onFinish` and Create Persona's `onCreate`). One-way, like `Note`: the
    /// landing is applied when the loop drains it, before the flow's
    /// `FlowDone` notice.
    CreatedPersona(String),
    /// The Brain setup returned: the loop applies the landing the result
    /// decides (`setScreen` in `App.tsx`). One-way, like `Note`: chat is
    /// earned by a verified brain, every other exit lands in Configure.
    BrainLanded {
        landing: BrainLanding,
        landing_is_chat: bool,
    },
}

/// Which screen a finished Brain setup lands on (`wizardBrain`'s and
/// `changeBrain`'s `setScreen` in `src/tui/App.tsx`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrainLanding {
    /// The wizard's brain steps: the new persona lands in chat on a verified
    /// brain, otherwise in Configure, and a finished wizard is not a place to
    /// go back to (`Router::wizard_finished`).
    Wizard { persona: String },
    /// The OpenClaw import started in the wizard: the same landing as the
    /// wizard's (`Router::persona_imported`).
    Imported { persona: String },
    /// Configure's Brain row: chat only on a verified brain; anything else
    /// leaves the screen where it is (`Router::change_brain_landing`).
    Configure,
}

/// What the screen answers back to the waiting flow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScreenAnswer {
    YesNo(bool),
    Value(Option<String>),
    Choice(Option<String>),
    Search(Option<String>),
    BrainTest(BrainTestResult),
    Noted,
}

/// The notice bar's text for a `note` — `App.tsx`'s
/// `setNotice(title ? \`${title}: ${body.split("\n")[0]}\` : body)`: with a
/// title the body's first line is its detail, without one the body is the
/// whole notice (a restarted service's multi-line `note(body)`).
pub fn notice_text(title: &str, body: &str) -> String {
    if title.is_empty() {
        return body.to_string();
    }
    let first_line = body.split('\n').next().unwrap_or("");
    format!("{title}: {first_line}")
}

/// The loop's end of the question channels: the questions a flow asked, and
/// the channel their answers go back on.
pub struct QuestionPump {
    questions: Receiver<ScreenQuestion>,
    answers: Sender<ScreenAnswer>,
}

/// The flow's end: the [`QuestionHost`] a worker thread asks through.
pub struct FlowQuestions {
    questions: Sender<ScreenQuestion>,
    answers: Receiver<ScreenAnswer>,
    wake: Box<dyn Fn() + Send>,
}

/// The pair: the pump stays on the loop, the host moves to the flow's thread.
/// `wake` is called after each message, to get the loop out of its wait.
pub fn question_channel(wake: impl Fn() + Send + 'static) -> (QuestionPump, FlowQuestions) {
    let (question_tx, question_rx) = mpsc_channel();
    let (answer_tx, answer_rx) = mpsc_channel();
    (
        QuestionPump {
            questions: question_rx,
            answers: answer_tx,
        },
        FlowQuestions {
            questions: question_tx,
            answers: answer_rx,
            wake: Box::new(wake),
        },
    )
}

impl QuestionPump {
    /// Take the next question without waiting: the loop's pump is called
    /// after a wake and must never block.
    pub fn try_next(&self) -> Option<ScreenQuestion> {
        self.questions.try_recv().ok()
    }

    /// The next question, waiting until a flow asks one (`None` once every
    /// flow has dropped its end).
    pub fn next_question(&self) -> Option<ScreenQuestion> {
        self.questions.recv().ok()
    }

    /// Hand the screen's answer back to the waiting flow; `false` when the
    /// flow is already gone (the screen must still be dismissed, never left
    /// parked).
    pub fn answer(&self, answer: ScreenAnswer) -> bool {
        self.answers.send(answer).is_ok()
    }

    /// Route a `HostCommand` answer (`Confirm`, `Ask`, `Choose`,
    /// `SearchList`, `BrainTest`) back to the flow that asked. `false` for a
    /// command that is not a question's answer.
    pub fn answer_command(&self, command: &HostCommand) -> bool {
        let answer = match command {
            HostCommand::Confirm(yes) => ScreenAnswer::YesNo(*yes),
            HostCommand::Ask(value) => ScreenAnswer::Value(value.clone()),
            HostCommand::Choose(value) => ScreenAnswer::Choice(value.clone()),
            HostCommand::SearchList(value) => ScreenAnswer::Search(value.clone()),
            HostCommand::BrainTest(result) => ScreenAnswer::BrainTest(result.clone()),
            _ => return false,
        };
        self.answer(answer)
    }
}

impl FlowQuestions {
    /// Send one message and wake the loop; `false` when the loop is gone.
    fn send(&self, question: ScreenQuestion) -> bool {
        let sent = self.questions.send(question).is_ok();
        if sent {
            (self.wake)();
        }
        sent
    }

    /// Ask the loop one question and wait for its answer. `None` when the
    /// loop is gone (the app exited): every question then takes its
    /// "nothing changed" answer.
    fn ask(&mut self, question: ScreenQuestion) -> Option<ScreenAnswer> {
        self.drain_stale();
        self.ask_more(question)
    }

    /// Send a message about the question already on screen and wait for its
    /// answer. Never drains: an `esc` queued a moment ago IS the answer.
    fn ask_more(&mut self, question: ScreenQuestion) -> Option<ScreenAnswer> {
        if !self.send(question) {
            return None;
        }
        self.answers.recv().ok()
    }

    /// An answer already queued before a new question belongs to a question
    /// that is gone: drop it so it cannot answer the next one.
    fn drain_stale(&mut self) {
        while self.answers.try_recv().is_ok() {}
    }

    /// The flow is over: send its result notice so the loop can land it and
    /// end the prompting latch. Called once, after [`super::app_flow`]'s
    /// work returns (or panics).
    pub fn finish(&self, notice: &str) {
        self.send(ScreenQuestion::FlowDone(notice.to_string()));
    }

    /// Open the in-app editor on `path` (the identity picker's pick): the
    /// loop opens the Editor screen on it before the flow's `finish`.
    pub fn open_editor(&self, path: &str) {
        self.send(ScreenQuestion::OpenEditor(path.to_string()));
    }

    /// The MCP row's delete went through: the loop drops the row from the
    /// screen's list, before the flow's `finish`.
    pub fn mcp_row_removed(&self, name: &str) {
        self.send(ScreenQuestion::McpRowRemoved(name.to_string()));
    }

    /// Land the app on the persona the flow just created: the loop clears the
    /// stack and opens Configure under its name, before the flow's `finish`.
    pub fn created_persona(&self, persona: &str) {
        self.send(ScreenQuestion::CreatedPersona(persona.to_string()));
    }

    /// The Brain setup returned: the loop applies the landing the result
    /// decides, before the flow's `finish`.
    pub fn brain_landed(&self, landing: BrainLanding, landing_is_chat: bool) {
        self.send(ScreenQuestion::BrainLanded {
            landing,
            landing_is_chat,
        });
    }

    /// The re-embed job starts: open the panel for `space` with its first
    /// counts (`setReembed({ space, state })`).
    pub fn reembed_opened(&self, space: &str, state: ReembedState) {
        self.send(ScreenQuestion::ReembedOpened {
            space: space.to_string(),
            state,
        });
    }

    /// A progress event for the open job (`setReembed(prev => ...)`).
    pub fn reembed_progress(&self, state: ReembedState) {
        self.send(ScreenQuestion::ReembedProgress(state));
    }

    /// The write returned and the panel closes (`setReembed(undefined)`).
    pub fn reembed_closed(&self) {
        self.send(ScreenQuestion::ReembedClosed);
    }
}

impl QuestionHost for FlowQuestions {
    fn ask_confirm(&mut self, request: ConfirmRequest) -> bool {
        match self.ask(ScreenQuestion::Confirm(request)) {
            Some(ScreenAnswer::YesNo(yes)) => yes,
            // A confirm whose screen vanished answers No: that is the answer
            // that changes nothing.
            _ => false,
        }
    }

    fn ask_value(&mut self, request: AskRequest) -> Option<String> {
        match self.ask(ScreenQuestion::Value(request)) {
            Some(ScreenAnswer::Value(value)) => value,
            _ => None,
        }
    }

    fn ask_choice(&mut self, request: ChooseRequest) -> Option<String> {
        match self.ask(ScreenQuestion::Choice(request)) {
            Some(ScreenAnswer::Choice(value)) => value,
            _ => None,
        }
    }

    fn ask_search(&mut self, request: SearchListRequest) -> Option<String> {
        match self.ask(ScreenQuestion::Search(request)) {
            Some(ScreenAnswer::Search(value)) => value,
            _ => None,
        }
    }

    fn ask_brain_test(
        &mut self,
        request: BrainTestRequest,
        probe: &mut dyn FnMut() -> ProbeAnswer,
    ) -> BrainTestResult {
        // The app left while the test ran: a failed test that does not retry.
        let gone = BrainTestResult::Failure {
            retry: false,
            detail: String::new(),
        };
        // The screen goes up first, on `Testing`; the probe belongs to the
        // flow (it is not `Send`), so it runs here meanwhile.
        self.drain_stale();
        if !self.send(ScreenQuestion::BrainTest(request)) {
            return gone;
        }
        let outcome = probe();
        // `esc` during the probe already answered: the screen is gone.
        let answer = match self.answers.try_recv() {
            Ok(answer) => Some(answer),
            Err(_) => self.ask_more(ScreenQuestion::BrainTestProbed(outcome)),
        };
        match answer {
            Some(ScreenAnswer::BrainTest(result)) => result,
            _ => gone,
        }
    }

    fn note(&mut self, title: &str, body: &str) {
        // A notice never blocks and has no answer.
        self.send(ScreenQuestion::Note {
            title: title.to_string(),
            body: body.to_string(),
        });
    }

    fn reembed_opened(&mut self, space: &str, state: ReembedState) {
        // The panel's opening never blocks either: one-way, like `note`.
        self.send(ScreenQuestion::ReembedOpened {
            space: space.to_string(),
            state,
        });
    }

    fn reembed_progress(&mut self, state: ReembedState) {
        self.send(ScreenQuestion::ReembedProgress(state));
    }

    fn reembed_closed(&mut self) {
        self.send(ScreenQuestion::ReembedClosed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;
    use std::time::Duration;

    fn within<T: Send + 'static>(rx: Receiver<T>) -> T {
        rx.recv_timeout(Duration::from_secs(5))
            .expect("an answer within 5s")
    }

    fn confirm(title: &str) -> ConfirmRequest {
        ConfirmRequest {
            title: title.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn a_worker_asks_and_the_loop_answers() {
        let (pump, mut host) = question_channel(|| {});
        let (done_tx, done_rx) = mpsc_channel();
        let worker = thread::spawn(move || {
            let yes = host.ask_confirm(confirm("Remove alice?"));
            done_tx.send(yes).unwrap();
        });
        let question = pump.next_question().expect("the question reaches the loop");
        assert_eq!(question, ScreenQuestion::Confirm(confirm("Remove alice?")));
        assert!(pump.answer_command(&HostCommand::Confirm(true)));
        assert!(within(done_rx));
        worker.join().unwrap();
    }

    #[test]
    fn each_answer_command_reaches_the_flow_that_asked() {
        let (pump, mut host) = question_channel(|| {});
        thread::spawn(move || {
            let _ = host.ask_value(AskRequest::default());
            let _ = host.ask_choice(ChooseRequest::default());
            let _ = host.ask_search(SearchListRequest::default());
            let _ = host.ask_brain_test(BrainTestRequest::new("robin", "claude"), &mut || {
                ProbeAnswer {
                    ok: true,
                    detail: "pong".to_string(),
                }
            });
        });
        // value
        assert!(matches!(
            pump.next_question(),
            Some(ScreenQuestion::Value(_))
        ));
        assert!(pump.answer_command(&HostCommand::Ask(Some("typed".to_string()))));
        // choice
        assert!(matches!(
            pump.next_question(),
            Some(ScreenQuestion::Choice(_))
        ));
        assert!(pump.answer_command(&HostCommand::Choose(None)));
        // search
        assert!(matches!(
            pump.next_question(),
            Some(ScreenQuestion::Search(_))
        ));
        assert!(pump.answer_command(&HostCommand::SearchList(Some("picked".to_string()))));
        // brain test: carries the probe's answer, routes the verdict
        assert!(matches!(
            pump.next_question(),
            Some(ScreenQuestion::BrainTest(_))
        ));
        match pump.next_question() {
            Some(ScreenQuestion::BrainTestProbed(probe)) => assert_eq!(probe.detail, "pong"),
            other => panic!("expected the probe's outcome, got {other:?}"),
        }
        let verdict = BrainTestResult::Success {
            apply: true,
            detail: "pong".to_string(),
        };
        assert!(pump.answer_command(&HostCommand::BrainTest(verdict.clone())));
    }

    #[test]
    fn the_flows_answers_are_what_the_screen_answered() {
        let (pump, mut host) = question_channel(|| {});
        let (done_tx, done_rx) = mpsc_channel();
        let worker = thread::spawn(move || {
            let value = host.ask_value(AskRequest::default());
            let choice = host.ask_choice(ChooseRequest::default());
            let search = host.ask_search(SearchListRequest::default());
            let result = host.ask_brain_test(BrainTestRequest::new("robin", "claude"), &mut || {
                ProbeAnswer {
                    ok: false,
                    detail: "401".to_string(),
                }
            });
            done_tx.send((value, choice, search, result)).unwrap();
        });
        let _ = pump.next_question().unwrap();
        assert!(pump.answer(ScreenAnswer::Value(Some("token".to_string()))));
        let _ = pump.next_question().unwrap();
        assert!(pump.answer(ScreenAnswer::Choice(Some("claude".to_string()))));
        let _ = pump.next_question().unwrap();
        assert!(pump.answer(ScreenAnswer::Search(None)));
        let _ = pump.next_question().unwrap();
        let _ = pump.next_question().unwrap();
        let failure = BrainTestResult::Failure {
            retry: true,
            detail: "401".to_string(),
        };
        assert!(pump.answer(ScreenAnswer::BrainTest(failure.clone())));
        let (value, choice, search, result) = within(done_rx);
        assert_eq!(value.as_deref(), Some("token"));
        assert_eq!(choice.as_deref(), Some("claude"));
        assert_eq!(search, None);
        assert_eq!(result, failure);
        worker.join().unwrap();
    }

    #[test]
    fn a_note_is_a_question_with_no_answer() {
        let (pump, mut host) = question_channel(|| {});
        thread::spawn(move || {
            host.note("Channels", "saved\nsecond line");
        });
        assert_eq!(
            pump.next_question(),
            Some(ScreenQuestion::Note {
                title: "Channels".to_string(),
                body: "saved\nsecond line".to_string(),
            })
        );
        assert_eq!(
            notice_text("Channels", "saved\nsecond line"),
            "Channels: saved"
        );
    }

    #[test]
    fn the_reembed_panel_messages_are_one_way_and_in_order() {
        let (pump, host) = question_channel(|| {});
        let state = |done| ReembedState {
            done,
            total: 10,
            path: "notes/one.md".to_string(),
            errors: 0,
            finished: false,
            error: None,
        };
        host.reembed_opened("v1:old", state(0));
        host.reembed_progress(state(4));
        host.reembed_closed();
        assert_eq!(
            pump.next_question(),
            Some(ScreenQuestion::ReembedOpened {
                space: "v1:old".to_string(),
                state: state(0),
            })
        );
        assert_eq!(
            pump.next_question(),
            Some(ScreenQuestion::ReembedProgress(state(4)))
        );
        assert_eq!(pump.next_question(), Some(ScreenQuestion::ReembedClosed));
    }

    #[test]
    fn a_flow_done_is_the_last_message_and_a_titleless_note_is_whole() {
        let (pump, host) = question_channel(|| {});
        host.finish("channels unchanged");
        assert_eq!(
            pump.next_question(),
            Some(ScreenQuestion::FlowDone("channels unchanged".to_string()))
        );
        assert_eq!(
            notice_text("", "restarted\nsecond line"),
            "restarted\nsecond line"
        );
    }

    #[test]
    fn a_command_that_is_not_an_answer_is_not_routed() {
        let (pump, _host) = question_channel(|| {});
        assert!(!pump.answer_command(&HostCommand::None));
        assert!(!pump.answer_command(&HostCommand::ChatSend {
            text: "hi".to_string(),
            attached: "hi".to_string()
        }));
        assert!(!pump.answer_command(&HostCommand::Quit));
    }

    #[test]
    fn a_question_with_no_loop_left_takes_the_do_nothing_answer() {
        let (pump, mut host) = question_channel(|| {});
        drop(pump);
        assert!(!host.ask_confirm(confirm("Apply?")));
        assert_eq!(host.ask_value(AskRequest::default()), None);
        assert_eq!(host.ask_choice(ChooseRequest::default()), None);
        assert_eq!(host.ask_search(SearchListRequest::default()), None);
        assert_eq!(
            host.ask_brain_test(BrainTestRequest::new("robin", "claude"), &mut || {
                ProbeAnswer {
                    ok: true,
                    detail: "pong".to_string(),
                }
            }),
            BrainTestResult::Failure {
                retry: false,
                detail: String::new()
            }
        );
    }

    #[test]
    fn a_stray_answer_does_not_answer_the_next_question() {
        let (pump, mut host) = question_channel(|| {});
        // An answer nobody is waiting for: its screen was answered as the
        // flow moved on.
        assert!(pump.answer(ScreenAnswer::Value(Some("stale".to_string()))));
        let (done_tx, done_rx) = mpsc_channel();
        let worker = thread::spawn(move || {
            let value = host.ask_value(AskRequest::default());
            done_tx.send(value).unwrap();
        });
        let _ = pump.next_question().expect("the question reaches the loop");
        assert!(pump.answer(ScreenAnswer::Value(Some("fresh".to_string()))));
        assert_eq!(within(done_rx).as_deref(), Some("fresh"));
        worker.join().unwrap();
    }

    #[test]
    fn esc_just_before_the_outcome_is_not_lost() {
        let (pump, mut host) = question_channel(|| {});
        assert!(
            pump.answer(ScreenAnswer::BrainTest(BrainTestResult::Failure {
                retry: false,
                detail: "cancelled".to_string(),
            }))
        );
        let (tx, rx) = mpsc_channel();
        thread::spawn(move || {
            let _ = tx.send(host.ask_more(ScreenQuestion::BrainTestProbed(ProbeAnswer {
                ok: true,
                detail: "pong".to_string(),
            })));
        });
        assert!(within(rx).is_some());
    }

    #[test]
    fn a_stray_answer_does_not_answer_the_brain_test() {
        let (pump, mut host) = question_channel(|| {});
        assert!(pump.answer(ScreenAnswer::Value(Some("stale".to_string()))));
        let (tx, rx) = mpsc_channel();
        thread::spawn(move || {
            let _ = tx.send(host.ask_brain_test(
                BrainTestRequest::new("robin", "claude"),
                &mut || ProbeAnswer {
                    ok: true,
                    detail: "pong".to_string(),
                },
            ));
        });
        assert!(matches!(
            pump.next_question(),
            Some(ScreenQuestion::BrainTest(_))
        ));
        assert!(matches!(
            pump.next_question(),
            Some(ScreenQuestion::BrainTestProbed(_))
        ));
        let verdict = BrainTestResult::Success {
            apply: true,
            detail: "pong".to_string(),
        };
        assert!(pump.answer(ScreenAnswer::BrainTest(verdict.clone())));
        assert_eq!(within(rx), verdict);
    }

    #[test]
    fn try_next_never_blocks_and_answers_a_dropped_flow_with_false() {
        let (pump, host) = question_channel(|| {});
        assert_eq!(pump.try_next(), None);
        drop(host);
        assert!(!pump.answer(ScreenAnswer::YesNo(true)));
    }

    #[test]
    fn the_brain_test_screen_is_up_while_the_probe_runs() {
        let (pump, mut host) = question_channel(|| {});
        let (release_tx, release_rx) = mpsc_channel::<()>();
        let (done_tx, done_rx) = mpsc_channel();
        thread::spawn(move || {
            let result = host.ask_brain_test(BrainTestRequest::new("robin", "claude"), &mut || {
                release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                ProbeAnswer {
                    ok: true,
                    detail: "pong".to_string(),
                }
            });
            done_tx.send((result, host)).unwrap();
        });
        // The probe is still held: the screen must already be asked for.
        assert_eq!(
            pump.questions.recv_timeout(Duration::from_secs(2)),
            Ok(ScreenQuestion::BrainTest(BrainTestRequest::new(
                "robin", "claude"
            )))
        );
        // `esc` on the Testing stage, then the probe comes back.
        let cancelled = BrainTestResult::Failure {
            retry: false,
            detail: "Test cancelled by user".to_string(),
        };
        assert!(pump.answer_command(&HostCommand::BrainTest(cancelled.clone())));
        release_tx.send(()).unwrap();
        let (result, _host) = within(done_rx);
        assert_eq!(result, cancelled);
        // A cancelled test sends no outcome for the next screen to trip on.
        assert_eq!(pump.try_next(), None);
    }

    #[test]
    fn every_message_wakes_the_loop() {
        let (wake_tx, wake_rx) = mpsc_channel();
        let (pump, mut host) = question_channel(move || {
            let _ = wake_tx.send(());
        });
        let worker = thread::spawn(move || {
            host.note("Channels", "saved");
            host.ask_confirm(confirm("Apply?"))
        });
        for _ in 0..2 {
            wake_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("a wake per message");
            assert!(pump.try_next().is_some(), "sent before the wake");
        }
        assert!(pump.answer(ScreenAnswer::YesNo(true)));
        assert!(worker.join().unwrap());
    }

    #[test]
    fn a_brain_landing_goes_out_before_the_flow_s_notice() {
        let (pump, host) = question_channel(|| {});
        host.brain_landed(
            BrainLanding::Wizard {
                persona: "atlas".to_string(),
            },
            true,
        );
        host.brain_landed(BrainLanding::Configure, false);
        host.finish("brain saved (untested): Native");
        assert_eq!(
            pump.next_question(),
            Some(ScreenQuestion::BrainLanded {
                landing: BrainLanding::Wizard {
                    persona: "atlas".to_string(),
                },
                landing_is_chat: true,
            })
        );
        assert_eq!(
            pump.next_question(),
            Some(ScreenQuestion::BrainLanded {
                landing: BrainLanding::Configure,
                landing_is_chat: false,
            })
        );
        assert_eq!(
            pump.next_question(),
            Some(ScreenQuestion::FlowDone(
                "brain saved (untested): Native".to_string()
            ))
        );
    }
}

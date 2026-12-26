//! The flow runner: a settings row's flow on a worker thread
//! (`src/tui/App.tsx`'s async row handlers), R8b.
//!
//! Every flow-backed row handler in `App.tsx` has the same shape: the latch
//! goes up (`setPrompting(true)`), the flow — `changeChannels`, `changeMemory`,
//! the Keys rows, … — asks its questions on screens, decides, lands on a
//! notice, and the handler ends with `setPrompting(false); await refresh();`.
//! This module is that shape in one place:
//!
//! - [`start_flow`] raises the prompting latch, opens the question channel
//!   ([`super::question_queue::question_channel`]) and runs the row's work on
//!   its own `tui-flow` thread. The work asks screens through its
//!   [`FlowQuestions`] (wrap it in
//!   [`super::app_questions::QuestionBridge`]) and returns the notice the row
//!   ends on.
//! - When the work returns — or panics — the worker sends
//!   [`ScreenQuestion::FlowDone`](super::question_queue::ScreenQuestion::FlowDone):
//!   the loop lands the notice, clears the latch and refreshes
//!   ([`super::app_shell::Shell::park_question`]). A panic has no message
//!   worth printing, so it lands `<name> failed: the flow stopped
//!   unexpectedly` — the TS `catch` around every row handler.
//! - A thread that cannot be spawned lands `<name> failed: could not start a
//!   worker thread` at once and leaves the latch off: the app is never stuck
//!   prompting with nothing behind it.
//!
//! Nothing here touches the terminal, the clock or the screen: the loop's end
//! is the [`QuestionPump`] returned, and `wake` is the mount's (it sends
//! [`Wake::Changed`](super::driver::Wake::Changed) so the loop parks the
//! question that just landed).

use std::panic::{catch_unwind, AssertUnwindSafe};

use super::app_shell::Shell;
use super::question_queue::{question_channel, FlowQuestions, QuestionPump};

/// A worker thread that cannot be spawned: the row ends at once instead of
/// leaving the app prompting forever (the same answer
/// `EngineHost` sends for its own workers).
pub const SPAWN_FAILED: &str = "could not start a worker thread";

/// What a flow that panicked lands: TS catches any throw inside a row handler
/// and puts its message on the notice bar; a panic has no message to print.
pub const WORKER_PANICKED: &str = "the flow stopped unexpectedly";

/// Start `work` on its own `tui-flow` thread as the row's flow: the prompting
/// latch goes up, the flow asks its screens through the [`FlowQuestions`] it
/// is given, and the `String` it returns is the notice the row lands when the
/// loop parks [`FlowDone`](super::question_queue::ScreenQuestion::FlowDone).
///
/// The pump is the loop's end: the host keeps it, drains it on every wake and
/// hands the screen's answer back with
/// [`QuestionPump::answer_command`](super::question_queue::QuestionPump::answer_command).
/// `None` when the thread could not be spawned: the failure notice is already
/// on the bar and the latch is already off.
pub fn start_flow(
    shell: &mut Shell,
    name: &str,
    wake: impl Fn() + Send + 'static,
    work: impl FnOnce(&mut FlowQuestions) -> String + Send + 'static,
) -> Option<QuestionPump> {
    shell.router.set_prompting(true);
    let (pump, questions) = question_channel(wake);
    let panicked_name = name.to_string();
    // The flow reads and writes through the engine's paths like any other
    // work: a thread-local scope does not follow a spawned thread by itself.
    let spawned = std::thread::Builder::new()
        .name("tui-flow".to_string())
        .spawn(crate::engine_scope::inherit_scope(move || {
            let mut questions = questions;
            let notice = match catch_unwind(AssertUnwindSafe(|| work(&mut questions))) {
                Ok(notice) => notice,
                Err(_) => format!("{panicked_name} failed: {WORKER_PANICKED}"),
            };
            questions.finish(&notice);
        }));
    if spawned.is_err() {
        shell
            .router
            .set_notice(format!("{name} failed: {SPAWN_FAILED}"));
        shell.router.set_prompting(false);
        return None;
    }
    Some(pump)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::RouterOptions;
    use crate::tui::app_dispatch::HostCommand;
    use crate::tui::app_questions::QuestionHost;
    use crate::tui::ask::AskRequest;
    use crate::tui::choose::ChooseRequest;
    use crate::tui::confirm::ConfirmRequest;
    use crate::tui::question_queue::ScreenAnswer;
    use crate::tui::question_queue::ScreenQuestion;

    fn shell() -> Shell {
        Shell::new(RouterOptions {
            start_persona: Some("robbie".to_string()),
            default_persona: "robbie".to_string(),
            ..Default::default()
        })
    }

    #[test]
    fn a_flow_asks_its_screens_and_lands_its_notice_when_it_returns() {
        let mut sh = shell();
        let pump = start_flow(
            &mut sh,
            "channels",
            || {},
            |q| {
                let picked = q.ask_choice(ChooseRequest {
                    title: "Chat channel for robbie".to_string(),
                    ..Default::default()
                });
                format!("channels saved: {}", picked.unwrap_or_default())
            },
        )
        .expect("the flow starts");
        assert!(sh.router.prompting(), "the latch is up while the flow runs");

        // The loop's end: the question is parked on the shell, then the
        // screen's answer goes back to the waiting flow.
        let question = pump.next_question().expect("the flow asks a screen");
        assert!(matches!(question, ScreenQuestion::Choice(_)));
        assert!(sh.park_question(question));
        assert!(pump.answer_command(&HostCommand::Choose(Some("telegram".to_string()))));

        let done = pump.next_question().expect("the flow finishes");
        assert_eq!(
            done,
            ScreenQuestion::FlowDone("channels saved: telegram".to_string())
        );
        assert!(sh.park_question(done));
        assert_eq!(sh.router.notice(), Some("channels saved: telegram"));
        assert!(!sh.router.prompting(), "the latch ends with the flow");
        assert_eq!(sh.effects.detail_nonce(), 1, "and the snapshot refreshes");
    }

    #[test]
    fn every_question_the_flow_asks_reaches_the_pump_in_order() {
        let mut sh = shell();
        let pump = start_flow(
            &mut sh,
            "keys",
            || {},
            |q| {
                let value = q.ask_value(AskRequest {
                    title: "Set GITHUB_TOKEN for robbie".to_string(),
                    ..Default::default()
                });
                let yes = q.ask_confirm(ConfirmRequest {
                    title: "Remove GITHUB_TOKEN from robbie's vault?".to_string(),
                    ..Default::default()
                });
                format!("{} / {yes}", value.unwrap_or_default())
            },
        )
        .expect("the flow starts");

        let first = pump.next_question().expect("the value screen");
        assert!(matches!(first, ScreenQuestion::Value(_)));
        assert!(sh.park_question(first));
        assert!(pump.answer(ScreenAnswer::Value(Some("sk-1".to_string()))));

        let second = pump.next_question().expect("the confirm screen");
        assert!(matches!(second, ScreenQuestion::Confirm(_)));
        assert!(sh.park_question(second));
        assert!(pump.answer_command(&HostCommand::Confirm(true)));

        let done = pump.next_question().expect("the flow finishes");
        assert_eq!(done, ScreenQuestion::FlowDone("sk-1 / true".to_string()));
    }

    #[test]
    fn a_panicking_flow_lands_a_failure_notice_and_ends_the_latch() {
        let mut sh = shell();
        let pump =
            start_flow(&mut sh, "channels", || {}, |_q| panic!("boom")).expect("the flow starts");
        let done = pump.next_question().expect("the failure lands");
        assert_eq!(
            done,
            ScreenQuestion::FlowDone("channels failed: the flow stopped unexpectedly".to_string())
        );
        assert!(sh.park_question(done));
        assert_eq!(
            sh.router.notice(),
            Some("channels failed: the flow stopped unexpectedly")
        );
        assert!(!sh.router.prompting(), "a dead flow never leaves it up");
    }

    #[test]
    fn a_flow_that_changes_nothing_still_lands_its_notice() {
        let mut sh = shell();
        let pump = start_flow(
            &mut sh,
            "channels",
            || {},
            |_q| "channels unchanged".to_string(),
        )
        .expect("the flow starts");
        let done = pump.next_question().expect("the notice lands");
        assert_eq!(
            done,
            ScreenQuestion::FlowDone("channels unchanged".to_string())
        );
        assert!(sh.park_question(done));
        assert_eq!(sh.router.notice(), Some("channels unchanged"));
        assert!(!sh.router.prompting());
    }

    #[test]
    fn the_wake_is_called_for_the_flow_s_last_message() {
        let mut sh = shell();
        let (woken_tx, woken_rx) = std::sync::mpsc::channel();
        let pump = start_flow(
            &mut sh,
            "channels",
            move || {
                let _ = woken_tx.send(());
            },
            |_q| "channels unchanged".to_string(),
        )
        .expect("the flow starts");
        let done = pump.next_question().expect("the notice lands");
        assert_eq!(
            done,
            ScreenQuestion::FlowDone("channels unchanged".to_string())
        );
        woken_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the message wakes the loop (the mount sends Wake::Changed)");
    }
    #[test]
    fn the_flow_thread_inherits_the_engine_scope() {
        use crate::engine_scope::{run_in_engine_scope, EngineScope};
        let scope = EngineScope {
            config_home: "/tmp/config".to_string(),
            data_home: "/tmp/data".to_string(),
            state_home: "/tmp/state".to_string(),
            ..Default::default()
        };
        run_in_engine_scope(scope, || {
            let mut sh = shell();
            let pump = start_flow(
                &mut sh,
                "channels",
                || {},
                |_q| {
                    let home = crate::engine_scope::current_engine_scope()
                        .map(|s| s.config_home)
                        .unwrap_or_default();
                    format!("config_home={home}")
                },
            )
            .expect("the flow starts");
            let done = pump.next_question().expect("the flow finishes");
            assert_eq!(
                done,
                ScreenQuestion::FlowDone("config_home=/tmp/config".to_string())
            );
        });
    }
}

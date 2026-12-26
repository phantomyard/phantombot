//! The full-screen boot bracket (`src/tui/index.tsx` — the render half of
//! `startTui`), R8b.
//!
//! [`super::entry`] carries the launch CONTRACT (what a bare `phantombot`
//! opens on); this module carries the terminal BRACKET that starts the app
//! once the launch is resolved:
//!
//! - The log sink is attached FIRST, before `hostSnapshot()`: the snapshot is
//!   the noisiest part of startup and stderr is the same terminal being drawn
//!   on, so a sink installed after it loses those lines to stderr (#478).
//! - A refusal puts the sink back, writes `phantombot: <refusal>` to stderr
//!   and exits 2 — without ever taking the screen.
//! - Otherwise the screen is taken in the order the renderer depends on:
//!   enter the alternate screen, gate stdout, install the stdin tap (BEFORE
//!   the renderer attaches to stdin), mount the app, register the prompt host
//!   and the signal handlers, then wait for exit.
//! - The prompt bracket lends the terminal to `$EDITOR` or a `@clack` flow and
//!   takes it back exactly once: writes gated off, keystrokes not forwarded,
//!   alternate screen left, kitty flags popped — and on the way back the flags
//!   are pushed again BEFORE anything reads stdin, the screen is re-entered,
//!   forwarding resumes (raw mode re-asserted, stdin RESUMED), and the frame
//!   is repainted in full because the renderer's diff is stale.
//! - `restore()` is the teardown EVERY exit path runs: the host slot, the log
//!   sink, the tap, the alternate screen, and one more kitty pop for a signal
//!   exit that may have skipped the renderer's own unmount.
//!
//! Like [`super::terminal`] and [`super::stdin`], the session holds the state
//! and returns the [`BootCommand`]s the driver must apply: no terminal, no
//! threads, no fs, so the order is pinned by tests.

use super::app::{RouterOptions, StartScreen};
use super::entry::{LaunchOpening, Opening, OpeningScreen, Seed};
use super::stdin::{HandoverEffect, LendStdin, Listener, StdinEffect, StdinTap};
use super::terminal::{FullScreen, StdoutGate, KITTY_POP, KITTY_PUSH};

/// The prefix of a refusal written to stderr (`phantombot: …`).
pub const REFUSAL_PREFIX: &str = "phantombot: ";

/// A refused launch exits 2 (unknown persona, nothing to open on).
pub const REFUSAL_EXIT: i32 = 2;

/// A signal exit takes the conventional code: `128 + signal`.
pub const SIGINT_EXIT: i32 = 130;
pub const SIGTERM_EXIT: i32 = 143;

/// The steps `startTui` performs before the screen is taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreStep {
    /// `setLogSink(line => logBuffer.push(line))`.
    InstallLogSink,
    /// `hostSnapshot()`.
    Snapshot,
    /// `resolveLaunchOpening(launch, host, context)`.
    ResolveLaunch,
}

/// The order of the pre-screen steps. The sink goes on BEFORE the snapshot:
/// snapshotting is the noisiest part of startup and its log lines must be
/// captured, not printed onto the terminal the frame will be drawn on (#478).
pub const PRE_STEPS: [PreStep; 3] = [
    PreStep::InstallLogSink,
    PreStep::Snapshot,
    PreStep::ResolveLaunch,
];

/// A signal an outside `kill` or a systemd stop sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    Int,
    Term,
}

/// One thing the host driver must do, in the order it is returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootCommand {
    /// Detach the log sink (`restoreLogs()`).
    RestoreLogSink,
    /// A line for stderr.
    Stderr(String),
    /// Bytes for stdout (screen brackets, kitty flags).
    WriteStdout(&'static str),
    /// Route writes through a [`StdoutGate`] (`gateStdout()`).
    GateStdout,
    /// One effect on the real stdin, from [`StdinTap`].
    Stdin(StdinEffect),
    /// One effect of a stdin borrow, from [`LendStdin`].
    Lend(HandoverEffect),
    /// Render the app with the props in [`TuiBoot::props`].
    MountApp,
    /// Register the prompt host (`setPromptHost`).
    InstallPromptHost,
    /// Register the signal and exit handlers (`installSignalExit`).
    InstallSignalExit,
    /// Await the renderer's exit (`waitUntilExit`).
    WaitExit,
    /// Repaint the frame after the renderer was detached (`rerender`).
    Rerender,
    /// Force a full repaint (`forceRepaint`: claim a narrower width, emit
    /// resize, hand the real width back, emit resize again).
    ForceRepaint,
    /// Clear the prompt-host slot (`restoreHost()`).
    UnsetPromptHost,
    /// Terminate the process with this code.
    Exit(i32),
}

/// The boot's screen bracket: the alternate screen, the stdout gate, the
/// stdin tap and the active borrow, if a prompt currently owns the terminal.
#[derive(Debug)]
pub struct BootSession {
    full_screen: FullScreen,
    gate: StdoutGate,
    tap: StdinTap,
    lend: Option<LendStdin>,
}

impl BootSession {
    /// Enter the screen and install the tap — in the order `startTui` does:
    /// enter the alternate screen, gate stdout, install the stdin tap (before
    /// the renderer attaches).
    pub fn new(is_tty: bool) -> (Self, Vec<BootCommand>) {
        let mut full_screen = FullScreen::new();
        let mut commands = Vec::new();
        if let Some(bytes) = full_screen.enter() {
            commands.push(BootCommand::WriteStdout(bytes));
        }
        commands.push(BootCommand::GateStdout);
        let (tap, effects) = StdinTap::install(is_tty);
        commands.extend(effects.into_iter().map(BootCommand::Stdin));
        (
            Self {
                full_screen,
                gate: StdoutGate::new(),
                tap,
                lend: None,
            },
            commands,
        )
    }

    pub fn full_screen(&self) -> &FullScreen {
        &self.full_screen
    }

    pub fn gate(&self) -> &StdoutGate {
        &self.gate
    }

    pub fn gate_mut(&mut self) -> &mut StdoutGate {
        &mut self.gate
    }

    pub fn tap(&self) -> &StdinTap {
        &self.tap
    }

    pub fn tap_mut(&mut self) -> &mut StdinTap {
        &mut self.tap
    }

    /// What the renderer gets to write: `None` while a prompt owns the
    /// terminal, else the gated chunk.
    pub fn write<'a>(&'a self, chunk: &'a str) -> Option<&'a str> {
        self.gate.write(chunk)
    }

    /// Hand the terminal to a prompt or child: gate the renderer's writes off,
    /// stop forwarding keystrokes, leave the alternate screen, pop the kitty
    /// flags (a readline or `$EDITOR` cannot parse CSI-u Enter), and lend
    /// stdin (snapshot its listeners and resume it so the borrower reads).
    pub fn begin_prompt_borrow(
        &mut self,
        listeners: &[Listener],
        poll_ms: Option<u64>,
    ) -> Vec<BootCommand> {
        let mut commands = Vec::new();
        self.gate.suspend();
        commands.extend(
            self.tap
                .set_forwarding(false)
                .into_iter()
                .map(BootCommand::Stdin),
        );
        if let Some(bytes) = self.full_screen.restore() {
            commands.push(BootCommand::WriteStdout(bytes));
        }
        commands.push(BootCommand::WriteStdout(KITTY_POP));
        let (lend, effects) = LendStdin::begin(listeners, poll_ms);
        self.lend = Some(lend);
        commands.extend(effects.into_iter().map(BootCommand::Lend));
        commands
    }

    /// Take the terminal back: drop whatever listeners the borrower left
    /// behind, push the kitty flags back BEFORE anything reads stdin again,
    /// re-enter the alternate screen, resume forwarding (which re-asserts raw
    /// mode, re-attaches the tap and RESUMES stdin — a paused stdin never
    /// emits `data` again), re-assert raw mode once more as TS does, then
    /// rerender and force a full repaint.
    pub fn end_prompt_borrow(&mut self, listeners: &[Listener]) -> Vec<BootCommand> {
        let mut commands = Vec::new();
        if let Some(mut lend) = self.lend.take() {
            commands.extend(lend.end(listeners).into_iter().map(BootCommand::Lend));
        }
        commands.push(BootCommand::WriteStdout(KITTY_PUSH));
        if let Some(bytes) = self.full_screen.enter() {
            commands.push(BootCommand::WriteStdout(bytes));
        }
        commands.extend(
            self.tap
                .set_forwarding(true)
                .into_iter()
                .map(BootCommand::Stdin),
        );
        self.gate.resume();
        if self.tap.is_filtering() {
            commands.push(BootCommand::Stdin(StdinEffect::SetRawMode(true)));
        }
        commands.push(BootCommand::Rerender);
        commands.push(BootCommand::ForceRepaint);
        commands
    }

    /// The teardown every exit path runs: clear the prompt host, put the log
    /// sink back, tear the tap down, leave the alternate screen, and pop the
    /// kitty flags once more — a SIGTERM path may never reach the renderer's
    /// own unmount, and a shell left in flag-1 mode gets CSI-u garbage on
    /// every Enter. Extra pops are ignored; the tap and the screen guard
    /// themselves, so a second call only repeats the idempotent steps.
    pub fn restore(&mut self) -> Vec<BootCommand> {
        let mut commands = vec![BootCommand::UnsetPromptHost, BootCommand::RestoreLogSink];
        commands.extend(self.tap.teardown().into_iter().map(BootCommand::Stdin));
        if let Some(bytes) = self.full_screen.restore() {
            commands.push(BootCommand::WriteStdout(bytes));
        }
        commands.push(BootCommand::WriteStdout(KITTY_POP));
        commands
    }

    /// A signal exit: restore the terminal, then exit with `128 + signal`.
    ///
    /// A signal listener suppresses the default termination, so returning
    /// after restoring would leave a deaf app painting over the user's shell.
    pub fn signal_exit(&mut self, signal: Signal) -> (Vec<BootCommand>, i32) {
        let code = match signal {
            Signal::Int => SIGINT_EXIT,
            Signal::Term => SIGTERM_EXIT,
        };
        let mut commands = self.restore();
        commands.push(BootCommand::Exit(code));
        (commands, code)
    }
}

/// The app's mount props (`<App host startPersona startScreen wizardStartAt
/// seedPrompt startNotice …/>`), from the resolved launch and the host's
/// default persona.
pub fn mount_props(
    opening: &Opening,
    start_screen: &Option<OpeningScreen>,
    seed: &Seed,
    default_persona: &str,
) -> RouterOptions {
    RouterOptions {
        start_persona: opening.persona.clone(),
        start_screen: start_screen
            .filter(|screen| *screen == OpeningScreen::Configure)
            .map(|_| StartScreen::Configure),
        wizard_start_at: opening.wizard_start_at,
        seed_prompt: seed.prompt.clone(),
        start_notice: seed.notice.clone(),
        default_persona: default_persona.to_string(),
    }
}

/// A booted app: the props the renderer mounts with and the screen bracket.
#[derive(Debug)]
pub struct TuiBoot {
    pub props: RouterOptions,
    pub session: BootSession,
}

/// What `start` resolved to.
#[derive(Debug)]
pub enum BootOutcome {
    /// The launch was refused: the sink was put back and the refusal line goes
    /// to stderr; exit 2 without taking the screen.
    Refusal { exit: i32 },
    /// The screen is taken and the app mounts.
    Running(Box<TuiBoot>),
}

/// The boot decision: given the resolved launch, either the refusal path or
/// the screen bracket plus the mount props.
///
/// `PRE_STEPS` runs first (the sink is on, the snapshot is read, the launch
/// is resolved); this picks it up at the refusal check.
pub fn start(
    launch: &LaunchOpening,
    default_persona: &str,
    is_tty: bool,
) -> (Vec<BootCommand>, BootOutcome) {
    match launch {
        LaunchOpening::Refusal(reason) => (
            vec![
                BootCommand::RestoreLogSink,
                BootCommand::Stderr(format!("{REFUSAL_PREFIX}{reason}\n")),
            ],
            BootOutcome::Refusal { exit: REFUSAL_EXIT },
        ),
        LaunchOpening::Open {
            opening,
            start_screen,
            seed,
        } => {
            let props = mount_props(opening, start_screen, seed, default_persona);
            let (session, mut commands) = BootSession::new(is_tty);
            commands.push(BootCommand::MountApp);
            commands.push(BootCommand::InstallPromptHost);
            commands.push(BootCommand::InstallSignalExit);
            commands.push(BootCommand::WaitExit);
            (
                commands,
                BootOutcome::Running(Box::new(TuiBoot { props, session })),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persona_complete::WizardStep;
    use crate::tui::terminal::{FULL_SCREEN_OFF, FULL_SCREEN_ON};

    fn ready_launch() -> LaunchOpening {
        LaunchOpening::Open {
            opening: Opening {
                screen: OpeningScreen::Chat,
                persona: Some("robin".to_string()),
                wizard_start_at: None,
            },
            start_screen: None,
            seed: Seed {
                prompt: Some("hello".to_string()),
                notice: None,
            },
        }
    }

    #[test]
    fn the_log_sink_goes_on_before_the_snapshot() {
        assert_eq!(PRE_STEPS[0], PreStep::InstallLogSink);
        let sink = PRE_STEPS
            .iter()
            .position(|s| *s == PreStep::InstallLogSink)
            .unwrap();
        let snapshot = PRE_STEPS
            .iter()
            .position(|s| *s == PreStep::Snapshot)
            .unwrap();
        let resolve = PRE_STEPS
            .iter()
            .position(|s| *s == PreStep::ResolveLaunch)
            .unwrap();
        assert!(sink < snapshot);
        assert!(snapshot < resolve);
    }

    #[test]
    fn a_refusal_restores_the_sink_writes_stderr_and_exits_2_without_the_screen() {
        let launch = LaunchOpening::Refusal("no phantom named x".to_string());
        let (commands, outcome) = start(&launch, "robin", true);
        assert_eq!(
            commands,
            vec![
                BootCommand::RestoreLogSink,
                BootCommand::Stderr("phantombot: no phantom named x\n".to_string()),
            ]
        );
        match outcome {
            BootOutcome::Refusal { exit } => assert_eq!(exit, 2),
            BootOutcome::Running(_) => panic!("a refusal must not start the screen"),
        }
    }

    #[test]
    fn a_ready_launch_takes_the_screen_in_order_then_mounts_the_app() {
        let (commands, outcome) = start(&ready_launch(), "robin", true);
        assert_eq!(
            commands,
            vec![
                BootCommand::WriteStdout(FULL_SCREEN_ON),
                BootCommand::GateStdout,
                BootCommand::Stdin(StdinEffect::AddDataListener),
                BootCommand::MountApp,
                BootCommand::InstallPromptHost,
                BootCommand::InstallSignalExit,
                BootCommand::WaitExit,
            ]
        );
        let boot = match outcome {
            BootOutcome::Running(boot) => boot,
            BootOutcome::Refusal { .. } => panic!("a ready launch must start the screen"),
        };
        assert_eq!(boot.props.start_persona.as_deref(), Some("robin"));
        assert_eq!(boot.props.start_screen, None);
        assert_eq!(boot.props.seed_prompt.as_deref(), Some("hello"));
        assert_eq!(boot.props.start_notice, None);
        assert_eq!(boot.props.default_persona, "robin");
        assert!(boot.session.full_screen().active());
    }

    #[test]
    fn the_tap_is_installed_before_the_app_is_mounted() {
        let (commands, _) = start(&ready_launch(), "robin", true);
        let tap = commands
            .iter()
            .position(|c| *c == BootCommand::Stdin(StdinEffect::AddDataListener))
            .unwrap();
        let mount = commands
            .iter()
            .position(|c| *c == BootCommand::MountApp)
            .unwrap();
        assert!(
            tap < mount,
            "the tap must exist before the renderer attaches"
        );
    }

    #[test]
    fn without_a_tty_the_boot_installs_no_stdin_effects() {
        let (commands, outcome) = start(&ready_launch(), "robin", false);
        assert!(!commands.iter().any(|c| matches!(c, BootCommand::Stdin(_))));
        let boot = match outcome {
            BootOutcome::Running(boot) => boot,
            BootOutcome::Refusal { .. } => panic!("expected a running app"),
        };
        assert!(!boot.session.tap().is_filtering());

        // The borrow is likewise only a flag flip and a lend.
        let mut session = boot.session;
        let begin = session.begin_prompt_borrow(&[], None);
        assert_eq!(
            begin,
            vec![
                BootCommand::WriteStdout(FULL_SCREEN_OFF),
                BootCommand::WriteStdout(KITTY_POP),
                BootCommand::Lend(HandoverEffect::Resume),
            ]
        );
        let end = session.end_prompt_borrow(&[]);
        assert_eq!(
            end,
            vec![
                BootCommand::Lend(HandoverEffect::ClearTimer),
                BootCommand::WriteStdout(KITTY_PUSH),
                BootCommand::WriteStdout(FULL_SCREEN_ON),
                BootCommand::Rerender,
                BootCommand::ForceRepaint,
            ]
        );
    }

    #[test]
    fn a_configure_opening_lands_on_the_configure_screen() {
        let launch = LaunchOpening::Open {
            opening: Opening {
                screen: OpeningScreen::Configure,
                persona: Some("robin".to_string()),
                wizard_start_at: None,
            },
            start_screen: Some(OpeningScreen::Configure),
            seed: Seed {
                prompt: None,
                notice: Some("brain missing".to_string()),
            },
        };
        let (_, outcome) = start(&launch, "robin", true);
        let boot = match outcome {
            BootOutcome::Running(boot) => boot,
            BootOutcome::Refusal { .. } => panic!("expected a running app"),
        };
        assert_eq!(boot.props.start_screen, Some(StartScreen::Configure));
        assert_eq!(boot.props.start_persona.as_deref(), Some("robin"));
        assert_eq!(boot.props.start_notice.as_deref(), Some("brain missing"));
    }

    #[test]
    fn a_wizard_opening_has_no_persona_and_resumes_at_its_step() {
        let launch = LaunchOpening::Open {
            opening: Opening {
                screen: OpeningScreen::Wizard,
                persona: None,
                wizard_start_at: Some(WizardStep::Identity),
            },
            start_screen: None,
            seed: Seed::default(),
        };
        let (_, outcome) = start(&launch, "robin", true);
        let boot = match outcome {
            BootOutcome::Running(boot) => boot,
            BootOutcome::Refusal { .. } => panic!("expected a running app"),
        };
        assert_eq!(boot.props.start_persona, None);
        assert_eq!(boot.props.start_screen, None);
        assert_eq!(boot.props.wizard_start_at, Some(WizardStep::Identity));
        assert_eq!(boot.props.default_persona, "robin");
    }

    #[test]
    fn the_prompt_borrow_hands_the_terminal_over_and_takes_it_back() {
        let (_, outcome) = start(&ready_launch(), "robin", true);
        let mut boot = match outcome {
            BootOutcome::Running(boot) => boot,
            BootOutcome::Refusal { .. } => panic!("expected a running app"),
        };
        let session = &mut boot.session;

        let begin = session.begin_prompt_borrow(&[], None);
        assert_eq!(
            begin,
            vec![
                BootCommand::Stdin(StdinEffect::RemoveDataListener),
                BootCommand::Stdin(StdinEffect::SetRawMode(false)),
                BootCommand::WriteStdout(FULL_SCREEN_OFF),
                BootCommand::WriteStdout(KITTY_POP),
                BootCommand::Lend(HandoverEffect::Resume),
            ]
        );
        // While the prompt owns the terminal the renderer writes nothing, the
        // screen is back with the user's shell, and keystrokes are not
        // forwarded to the app.
        assert!(session.write("frame").is_none());
        assert!(!session.full_screen().active());
        assert!(!session.tap().forwarding());

        let end = session.end_prompt_borrow(&[]);
        assert_eq!(
            end,
            vec![
                BootCommand::Lend(HandoverEffect::ClearTimer),
                BootCommand::WriteStdout(KITTY_PUSH),
                BootCommand::WriteStdout(FULL_SCREEN_ON),
                BootCommand::Stdin(StdinEffect::SetRawMode(true)),
                BootCommand::Stdin(StdinEffect::AddDataListener),
                BootCommand::Stdin(StdinEffect::Resume),
                BootCommand::Stdin(StdinEffect::SetRawMode(true)),
                BootCommand::Rerender,
                BootCommand::ForceRepaint,
            ]
        );
        assert!(session.full_screen().active());
        assert!(session.tap().forwarding());
        assert_eq!(session.write("frame"), Some("frame"));

        // The kitty flags go back on BEFORE anything reads stdin again: a bare
        // `\r` mid-frame would otherwise arrive as Enter.
        let push = end
            .iter()
            .position(|c| *c == BootCommand::WriteStdout(KITTY_PUSH))
            .unwrap();
        let first_stdin = end
            .iter()
            .position(|c| matches!(c, BootCommand::Stdin(_)))
            .unwrap();
        assert!(push < first_stdin);
    }

    #[test]
    fn the_borrow_drops_the_listeners_its_borrower_left_behind() {
        let (_, outcome) = start(&ready_launch(), "robin", true);
        let mut boot = match outcome {
            BootOutcome::Running(boot) => boot,
            BootOutcome::Refusal { .. } => panic!("expected a running app"),
        };
        let session = &mut boot.session;
        let before = vec![Listener::new("data", 1)];
        session.begin_prompt_borrow(&before, Some(10));
        let after = vec![Listener::new("data", 1), Listener::new("data", 2)];
        let end = session.end_prompt_borrow(&after);
        assert!(
            end.contains(&BootCommand::Lend(HandoverEffect::RemoveListener(
                "data".to_string(),
                2
            ))),
            "the borrower's listener must be removed: {end:?}"
        );
        assert!(
            !end.contains(&BootCommand::Lend(HandoverEffect::RemoveListener(
                "data".to_string(),
                1
            ))),
            "a listener that predates the borrow must survive"
        );
    }

    #[test]
    fn restore_tears_down_in_order_and_guards_the_screen_and_the_tap() {
        let (_, outcome) = start(&ready_launch(), "robin", true);
        let mut boot = match outcome {
            BootOutcome::Running(boot) => boot,
            BootOutcome::Refusal { .. } => panic!("expected a running app"),
        };
        let session = &mut boot.session;
        assert_eq!(
            session.restore(),
            vec![
                BootCommand::UnsetPromptHost,
                BootCommand::RestoreLogSink,
                BootCommand::Stdin(StdinEffect::RemoveDataListener),
                BootCommand::Stdin(StdinEffect::SetRawMode(false)),
                BootCommand::Stdin(StdinEffect::Pause),
                BootCommand::Stdin(StdinEffect::Unref),
                BootCommand::WriteStdout(FULL_SCREEN_OFF),
                BootCommand::WriteStdout(KITTY_POP),
            ]
        );
        assert!(!session.full_screen().active());
        assert!(session.tap().torn());

        // Second call (the exit-path backstop after a normal exit): the screen
        // and the tap are guarded, so only the idempotent steps repeat and the
        // extra kitty pop is harmless.
        assert_eq!(
            session.restore(),
            vec![
                BootCommand::UnsetPromptHost,
                BootCommand::RestoreLogSink,
                BootCommand::WriteStdout(KITTY_POP),
            ]
        );
    }

    #[test]
    fn signals_restore_the_terminal_then_exit_with_128_plus_the_signal() {
        for (signal, code) in [(Signal::Int, 130), (Signal::Term, 143)] {
            let (_, outcome) = start(&ready_launch(), "robin", true);
            let mut boot = match outcome {
                BootOutcome::Running(boot) => boot,
                BootOutcome::Refusal { .. } => panic!("expected a running app"),
            };
            let (commands, exit) = boot.session.signal_exit(signal);
            assert_eq!(exit, code);
            assert_eq!(commands.last(), Some(&BootCommand::Exit(code)));
            let restore = commands
                .iter()
                .position(|c| *c == BootCommand::WriteStdout(FULL_SCREEN_OFF))
                .unwrap();
            let pop = commands.len() - 2;
            assert_eq!(commands[pop], BootCommand::WriteStdout(KITTY_POP));
            assert!(restore < pop);
            assert!(!boot.session.full_screen().active());
        }
    }

    #[test]
    fn restore_still_leaves_the_screen_when_a_borrow_is_open() {
        let (_, outcome) = start(&ready_launch(), "robin", true);
        let mut boot = match outcome {
            BootOutcome::Running(boot) => boot,
            BootOutcome::Refusal { .. } => panic!("expected a running app"),
        };
        let session = &mut boot.session;
        session.begin_prompt_borrow(&[], None);
        // Exiting mid-borrow: restore still leaves the screen and pops the
        // flags (TS never drops a pending lend from restore — the borrow's
        // own finally does).
        let commands = session.restore();
        assert!(commands.contains(&BootCommand::WriteStdout(KITTY_POP)));
        assert!(!session.full_screen().active());
    }
}

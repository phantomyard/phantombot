//! The bare `phantombot` launch: the routing in `src/cliMain.ts` and the
//! full-screen entry (`startTui` in `src/tui/index.tsx`), R8b.
//!
//! [`route`] decides what a launch invocation opens:
//!
//! - `Tui`: a bare terminal launch, optionally with `--prompt` / `--persona`;
//! - `Repl`: `--no-tui` on a terminal, the same session in line mode
//!   (`super::repl::run_repl`);
//! - `Refuse`: launch flags that cannot open a watched TUI (`--prompt` or
//!   `--persona` without a terminal, or `--no-tui` with one). One line on
//!   stderr and exit 2, before any config or vault read;
//! - `Other`: not a launch (a subcommand, usage) — the caller keeps
//!   dispatching.
//!
//! [`start_tui`] is `startTui`: the log sink goes on FIRST so startup noise is
//! captured into the session ring instead of printed onto the frame the app
//! draws (#478); the launch persona is settled from a first config read and
//! its start-up bootstrap runs ([`crate::vault::bootstrap::launch`]: legacy
//! plaintext import, that phantom's vault into the environment, the `tmp/`
//! and `scratch/` sweeps — `cliMain.ts`'s); the host snapshot and the launch
//! contract are resolved after it (`super::entry`), so values the vault
//! injected are in force; `super::boot` decides the terminal bracket and the
//! mount props; and the loop runs against the real engine:
//!
//! - `EngineHost` over the real backend (sessions, `/status`, doctor);
//! - `RuntimeHost`: flows on the question pump, chat turns on the worker,
//!   `/update` and `/restart` after their reply frame;
//! - `AppScene` with the shared chat mirror and the host loader a write's
//!   refresh re-reads;
//! - `TerminalPort` over the real stdin/stdout, answers from the host.
//!
//! Fatal signals write [`super::terminal::SIGNAL_RESTORE`] and exit with the
//! conventional code (130 SIGINT, 143 SIGTERM): raw mode means a terminal
//! `^c` is a key the app handles, this is the outside `kill`/systemd stop
//! (`installSignalExit` in `startTui`).

use std::cell::RefCell;
use std::io::{self, BufRead, Write};
use std::rc::Rc;
use std::sync::Arc;

use super::app::RouterOptions;
use super::app_scene::{AppScene, ChatMirror, SharedChat};
use super::boot::{self, BootCommand, BootOutcome, BootSession};
use super::driver_host::RuntimeHost;
use super::engine_host::EngineHost;
use super::entry::{resolve_launch_opening, LaunchContext, OpeningHost, SystemLaunchHost};
use super::gate::{
    bare_invocation_mode, launch_refusal, parse_launch_flags, resolve_launch_persona,
    BareInvocationMode, LaunchFlags, LaunchPersona, TtyState,
};
use super::log_buffer::push_session_line;
use super::mount::initial_size;
use super::snapshot::{host_snapshot, HostSnapshot};
use super::terminal::SIGNAL_RESTORE;
use super::terminal_port::{self, TerminalPort};
use super::transcript_store::tui_conversation_key;
use crate::config::Config;
use crate::log_sink::LogSink;

/// What a launch invocation opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchRoute {
    /// Not a launch invocation: the caller keeps dispatching.
    Other,
    /// Launch flags that cannot open a watched TUI; the line is the refusal.
    Refuse { message: String },
    /// `--no-tui` on a terminal: the line-mode conversation.
    Repl,
    /// The full-screen app, with the parsed launch flags.
    Tui(LaunchFlags),
}

/// The full-process argv shape the gate reads: `[program, script, args...]`
/// (`process.argv` in TypeScript). `run_native` receives the arguments
/// without argv[0], so the two leading entries are the shape the gate expects.
pub fn gate_argv(args: &[String]) -> Vec<String> {
    let mut argv = Vec::with_capacity(args.len() + 2);
    argv.push("phantombot".to_string());
    argv.push("phantombot".to_string());
    argv.extend(args.iter().cloned());
    argv
}

/// `cliMain.ts`'s bare routing decision for the launch flags of `args`.
pub fn route(args: &[String], tty: TtyState) -> LaunchRoute {
    let argv = gate_argv(args);
    match bare_invocation_mode(&argv, tty) {
        BareInvocationMode::Usage => LaunchRoute::Other,
        BareInvocationMode::Refuse => LaunchRoute::Refuse {
            message: launch_refusal(&argv),
        },
        BareInvocationMode::Repl => LaunchRoute::Repl,
        // A bare launch has no flags to parse: `parse_launch_flags` returns
        // None for it, and the defaults are what it opens with.
        BareInvocationMode::Tui => LaunchRoute::Tui(match parse_launch_flags(&argv) {
            Some(Ok(flags)) => flags,
            _ => LaunchFlags::default(),
        }),
    }
}

/// The bare entry the engine dispatch asks: `None` when this is not a launch
/// invocation, otherwise the exit code (it blocks until the TUI exits when it
/// opens one).
pub fn entry(args: &[String]) -> Option<i32> {
    let tty = TtyState::current();
    match route(args, tty) {
        LaunchRoute::Other => None,
        LaunchRoute::Refuse { message } => {
            eprintln!("phantombot: {message}");
            Some(2)
        }
        LaunchRoute::Repl => Some(start_repl()),
        LaunchRoute::Tui(launch) => Some(start_tui(&launch, tty)),
    }
}

/// `runRepl` over the real terminal: the default phantom's session, one line
/// in and one reply out.
fn start_repl() -> i32 {
    let stdin = io::stdin();
    let lines = stdin.lock().lines().map_while(Result::ok);
    let mut out = io::stdout();
    match super::repl::run_repl(lines, &mut out) {
        Ok(code) => code,
        Err(message) => {
            eprintln!("phantombot: {message}");
            1
        }
    }
}

/// The log sink installed by [`start_tui`]: capture into the session ring for
/// as long as the app holds the terminal.
struct LogSinkGuard {
    restore: Option<Box<dyn FnOnce()>>,
}

impl LogSinkGuard {
    fn install() -> Self {
        let restore = crate::log_sink::set_log_sink(push_session_line);
        LogSinkGuard {
            restore: Some(Box::new(restore)),
        }
    }

    /// Idempotent: the boot refusal path restores the sink before its stderr
    /// line, and the guard restores it again on the way out if nothing did.
    fn restore(&mut self) {
        if let Some(restore) = self.restore.take() {
            restore();
        }
    }
}

impl Drop for LogSinkGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

/// `startTui(launch, context)`: the full-screen app on the real terminal.
pub fn start_tui(launch: &LaunchFlags, tty: TtyState) -> i32 {
    // FIRST, before the snapshot: startup logs go into the session ring, never
    // onto the terminal the frame is about to be drawn on (#478).
    let mut logs = LogSinkGuard::install();
    start_tui_inner(launch, tty, &mut logs)
}

/// `cliMain.ts`'s launch order, shared by the full-screen TUI and the line
/// mode (`--no-tui`): the FIRST config load only settles which phantom the
/// launch is for (`--persona` beats `PHANTOMBOT_PERSONA` beats the configured
/// default); the launch bootstrap then imports the legacy plaintext files and
/// injects that phantom's vault into the environment; and the config READ
/// BACK after it is the one the app runs on. Reading the config before the
/// bootstrap would miss every setting the bootstrap injected (`PHANTOMBOT_*`
/// memory DB path, harness timeouts, …).
pub(crate) fn config_after_launch_bootstrap(
    launch: &LaunchFlags,
    env_persona: Option<&str>,
    bootstrap: impl FnOnce(&str),
) -> Result<(Config, LaunchPersona), String> {
    let first = crate::config::load(None).map_err(|e| e.to_string())?;
    let persona = resolve_launch_persona(launch, env_persona, &first.default_persona);
    bootstrap(&persona.name);
    let config = crate::config::load(None).map_err(|e| e.to_string())?;
    Ok((config, persona))
}

fn start_tui_inner(launch: &LaunchFlags, tty: TtyState, logs: &mut LogSinkGuard) -> i32 {
    // The routing environment as it is NOW, before any config or vault read
    // can touch it (src/cliMain.ts).
    let env_persona = std::env::var("PHANTOMBOT_PERSONA").ok();
    // `cliMain.ts`'s order: the first config read only settles which phantom
    // this launch is for; the start-up bootstrap (the legacy plaintext
    // import, that phantom's vault into the environment, the `tmp/` and
    // `scratch/` sweeps) runs next, and ONLY THEN are the snapshot and the
    // host config taken, so a setting the vault injected is in force for
    // everything the app reads. Best-effort, never wedges the launch.
    let (_, persona) = match config_after_launch_bootstrap(
        launch,
        env_persona.as_deref(),
        crate::vault::bootstrap::launch,
    ) {
        Ok(resolved) => resolved,
        Err(error) => return fail(&error),
    };
    let snapshot = match host_snapshot() {
        Ok(snapshot) => snapshot,
        Err(error) => return fail(&error.to_string()),
    };
    let mut host = match SystemLaunchHost::from_snapshot(&snapshot) {
        Ok(host) => host,
        Err(error) => return fail(&error),
    };
    let context = LaunchContext {
        persona: Some(persona),
        env_persona: env_persona.as_deref(),
    };
    let opening = match resolve_launch_opening(launch, &context, &mut host) {
        Ok(opening) => opening,
        Err(error) => return fail(&error),
    };
    let default_persona = host.host_default_persona();
    let (commands, outcome) = boot::start(&opening, &default_persona, tty.stdin);
    match outcome {
        BootOutcome::Refusal { exit } => {
            let mut terminal = RealTerminal::new(None, None, tty);
            apply_commands(&commands, &mut terminal, &mut || logs.restore());
            exit
        }
        BootOutcome::Running(boot) => {
            let boot = *boot;
            let mut terminal = RealTerminal::new(Some(boot.props), Some(snapshot), tty);
            let code =
                apply_commands(&commands, &mut terminal, &mut || logs.restore()).unwrap_or(0);
            let teardown = teardown_commands(boot.session);
            apply_commands(&teardown, &mut terminal, &mut || logs.restore());
            code
        }
    }
}

/// The teardown `restore()` returns for the exit path: prompt host cleared,
/// log sink put back, stdin tap torn down, alternate screen left, kitty flags
/// popped.
fn teardown_commands(mut session: BootSession) -> Vec<BootCommand> {
    session.restore()
}

fn fail(message: &str) -> i32 {
    eprintln!("phantombot: {message}");
    1
}

fn write_stdout(bytes: &str) {
    let mut out = io::stdout();
    let _ = out.write_all(bytes.as_bytes());
    let _ = out.flush();
}

fn write_stderr(text: &str) {
    let mut err = io::stderr();
    let _ = err.write_all(text.as_bytes());
    let _ = err.flush();
}

/// What the boot command list acts on in production: the terminal's writes,
/// the loop itself, and the signal exit.
trait TerminalActions {
    fn write_stdout(&mut self, bytes: &str);
    fn write_stderr(&mut self, text: &str);
    fn mount(&mut self) -> i32;
    fn install_signal_exit(&mut self);
}

/// The production terminal: the real stdout/stderr, and the app mounted over
/// the real engine once `WaitExit` is reached.
struct RealTerminal {
    props: Option<RouterOptions>,
    snapshot: Option<HostSnapshot>,
    tty: TtyState,
}

impl RealTerminal {
    fn new(props: Option<RouterOptions>, snapshot: Option<HostSnapshot>, tty: TtyState) -> Self {
        RealTerminal {
            props,
            snapshot,
            tty,
        }
    }
}

impl TerminalActions for RealTerminal {
    fn write_stdout(&mut self, bytes: &str) {
        write_stdout(bytes);
    }

    fn write_stderr(&mut self, text: &str) {
        write_stderr(text);
    }

    fn mount(&mut self) -> i32 {
        let props = self.props.take().expect("the mount runs once, with props");
        let snapshot = self
            .snapshot
            .take()
            .expect("the mount runs once, with a snapshot");
        mount_app(props, snapshot, self.tty)
    }

    fn install_signal_exit(&mut self) {
        install_signal_exit();
    }
}

/// Apply a boot command list in order (`BootCommand` is the sequence
/// `startTui` performs): stdout writes and the refusal line go out as they
/// appear, `RestoreLogSink` puts the sink back, `InstallSignalExit` registers
/// the handlers, and the loop runs at `WaitExit` — the commands between
/// `MountApp` (the render) and `WaitExit` (the await) complete before it
/// blocks, exactly in the TypeScript order.
///
/// Returns the app's exit code when one ran.
fn apply_commands<T: TerminalActions>(
    commands: &[BootCommand],
    terminal: &mut T,
    restore_logs: &mut dyn FnMut(),
) -> Option<i32> {
    let mut mounted = false;
    let mut code = None;
    for command in commands {
        match command {
            BootCommand::WriteStdout(bytes) => terminal.write_stdout(bytes),
            BootCommand::Stderr(text) => terminal.write_stderr(text),
            BootCommand::RestoreLogSink => restore_logs(),
            BootCommand::MountApp => mounted = true,
            BootCommand::InstallSignalExit => terminal.install_signal_exit(),
            BootCommand::WaitExit => {
                if mounted {
                    mounted = false;
                    code = Some(terminal.mount());
                }
            }
            // The bracket's own bookkeeping: stdout gating is the frame
            // writer's, raw mode and the stdin reader belong to
            // `run_terminal` and `TerminalPort`, and the prompt host is
            // passed to the flows, never a global slot.
            BootCommand::GateStdout | BootCommand::Stdin(_) | BootCommand::InstallPromptHost => {}
            // Produced only by the prompt-borrow and signal-teardown halves
            // of `BootSession`, which the production mount never runs.
            BootCommand::Lend(_)
            | BootCommand::Rerender
            | BootCommand::ForceRepaint
            | BootCommand::UnsetPromptHost
            | BootCommand::Exit(_) => {}
        }
    }
    code
}

/// Mount the app over the real engine and run the loop until the user leaves.
fn mount_app(props: RouterOptions, snapshot: HostSnapshot, tty: TtyState) -> i32 {
    let sink: LogSink = Arc::new(push_session_line);
    let (engine, answers) = EngineHost::new(sink);
    let engine = engine.with_working_dir(Some(crate::launch_cwd::launch_working_dir()));
    let port = TerminalPort::start(answers);
    let waker = port.waker();
    let chat: SharedChat = Rc::new(RefCell::new(ChatMirror::default()));
    let host = RuntimeHost::new(engine, waker, chat.clone());
    let conversation = tui_conversation_key(
        props
            .start_persona
            .as_deref()
            .unwrap_or(&props.default_persona),
    );
    let inbox = crate::channels::telegram_parse::inbox_dir(&conversation);
    let size = initial_size(terminal_port::console_size());
    let mut scene = AppScene::new(snapshot, inbox.to_string_lossy().into_owned(), size.rows)
        .with_chat_mirror(chat)
        .with_host_loader(|| host_snapshot().map_err(|error| error.to_string()));
    let mut host = host;
    super::mount::run_terminal(props, &mut scene, &mut host, tty.stdin, port)
}

/// Install the fatal-signal handlers that put the terminal back before the
/// process exits (`installSignalExit` in `startTui`).
#[cfg(unix)]
fn install_signal_exit() {
    use std::sync::OnceLock;
    static INSTALLED: OnceLock<()> = OnceLock::new();
    if INSTALLED.set(()).is_err() {
        return;
    }
    unsafe {
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
    }
}

/// The handler: the termios raw mode replaced goes back first (`tcsetattr(3)`
/// is async-signal-safe, and the `RawMode` guard never drops on this path),
/// then one `write(2)` of the static restore bytes (cursor shown, alternate
/// screen left, kitty flags popped), then `_exit` with `128 + signal`.
#[cfg(unix)]
extern "C" fn on_signal(signal: libc::c_int) {
    let code = if signal == libc::SIGINT { 130 } else { 143 };
    terminal_port::restore_signal_termios();
    unsafe {
        let _ = libc::write(
            1,
            SIGNAL_RESTORE.as_ptr().cast::<libc::c_void>(),
            SIGNAL_RESTORE.len(),
        );
        libc::_exit(code);
    }
}

/// Windows delivers Ctrl+C as a console event, handled by the console
/// launcher; in raw mode the terminal sends `^c` as a key the app handles
/// itself, so there is no signal exit to register here.
#[cfg(not(unix))]
fn install_signal_exit() {}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn tty(stdin: bool, stdout: bool) -> TtyState {
        TtyState::new(stdin, stdout)
    }

    /// `cliMain.ts`'s order: the config the launch runs on is read AFTER the
    /// bootstrap injected the launch persona's vault, and the persona is
    /// resolved from the first config (`--persona` wins over the default).
    #[test]
    fn the_launch_bootstraps_before_the_config_the_app_reads() {
        let base = tempfile::tempdir().unwrap();
        let root = base.path();
        let cfg_home = root.join("cfg");
        let cfg_dir = cfg_home.join("phantombot");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let cfg_path = cfg_dir.join("config.toml");
        std::fs::write(&cfg_path, "default_persona = \"kai\"\n").unwrap();
        let scope = crate::engine_scope::EngineScope {
            config_home: cfg_home.to_string_lossy().to_string(),
            data_home: root.join("data").to_string_lossy().to_string(),
            state_home: root.join("state").to_string_lossy().to_string(),
            log_sink: None,
            persona: None,
        };
        let flags = LaunchFlags {
            prompt: None,
            persona: Some("lena".to_string()),
        };
        // The bootstrap stand-in rewrites the config like a vault-injected
        // setting would: the config returned must be the one read afterwards.
        let (config, persona) = crate::engine_scope::run_in_engine_scope(scope, || {
            config_after_launch_bootstrap(&flags, None, |name| {
                assert_eq!(name, "lena");
                std::fs::write(
                    &cfg_path,
                    "default_persona = \"kai\"\nharness_hard_timeout_s = 1234\n",
                )
                .unwrap();
            })
            .unwrap()
        });
        assert_eq!(persona.name, "lena");
        assert_eq!(
            config.harness_hard_timeout_ms, 1_234_000,
            "the config must be read back after the vault bootstrap"
        );
    }

    #[test]
    fn gate_argv_prepends_the_program_and_script() {
        assert_eq!(
            gate_argv(&args(&["--prompt", "hi"])),
            args(&["phantombot", "phantombot", "--prompt", "hi"])
        );
    }

    #[test]
    fn a_bare_terminal_launch_opens_the_tui_with_default_flags() {
        assert_eq!(
            route(&args(&[]), tty(true, true)),
            LaunchRoute::Tui(LaunchFlags::default())
        );
    }

    #[test]
    fn launch_flags_seed_the_tui() {
        assert_eq!(
            route(
                &args(&["--prompt", "hello", "--persona", "kai"]),
                tty(true, true)
            ),
            LaunchRoute::Tui(LaunchFlags {
                prompt: Some("hello".to_string()),
                persona: Some("kai".to_string()),
            })
        );
    }

    #[test]
    fn a_seeded_launch_without_a_terminal_is_refused_with_the_gate_line() {
        let launch = args(&["--prompt", "hello"]);
        match route(&launch, tty(false, false)) {
            LaunchRoute::Refuse { message } => {
                assert!(
                    message.contains("need a terminal on stdin and stdout"),
                    "{message}"
                );
                assert!(message.contains("phantombot ask"), "{message}");
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn no_tui_on_a_terminal_is_the_line_mode_repl() {
        assert_eq!(
            route(&args(&["--no-tui"]), tty(true, true)),
            LaunchRoute::Repl
        );
    }

    #[test]
    fn no_tui_without_a_terminal_is_not_a_launch() {
        assert_eq!(
            route(&args(&["--no-tui"]), tty(false, false)),
            LaunchRoute::Other
        );
    }

    #[test]
    fn a_subcommand_or_help_is_not_a_launch() {
        assert_eq!(
            route(&args(&["task", "list"]), tty(true, true)),
            LaunchRoute::Other
        );
        assert_eq!(
            route(&args(&["--help"]), tty(true, true)),
            LaunchRoute::Other
        );
        assert_eq!(
            route(&args(&["--version"]), tty(true, true)),
            LaunchRoute::Other
        );
    }

    #[test]
    fn a_bare_call_without_a_tty_is_not_a_launch() {
        assert_eq!(route(&args(&[]), tty(true, false)), LaunchRoute::Other);
        assert_eq!(route(&args(&[]), tty(false, false)), LaunchRoute::Other);
    }

    #[derive(Default)]
    struct Recorder {
        events: Vec<String>,
        mount_code: i32,
    }

    impl TerminalActions for Recorder {
        fn write_stdout(&mut self, bytes: &str) {
            self.events.push(format!("stdout:{bytes}"));
        }
        fn write_stderr(&mut self, text: &str) {
            self.events.push(format!("stderr:{text}"));
        }
        fn mount(&mut self) -> i32 {
            self.events.push("mount".to_string());
            self.mount_code
        }
        fn install_signal_exit(&mut self) {
            self.events.push("signal".to_string());
        }
    }

    #[test]
    fn the_mount_runs_at_wait_exit_after_the_signal_handlers_are_registered() {
        let mut rec = Recorder::default();
        let mut logs_restored = false;
        let commands = vec![
            BootCommand::WriteStdout("on"),
            BootCommand::GateStdout,
            BootCommand::Stdin(crate::tui::stdin::StdinEffect::SetRawMode(true)),
            BootCommand::MountApp,
            BootCommand::InstallPromptHost,
            BootCommand::InstallSignalExit,
            BootCommand::WaitExit,
        ];
        let code = apply_commands(&commands, &mut rec, &mut || logs_restored = true);
        assert_eq!(code, Some(0));
        assert_eq!(rec.events, vec!["stdout:on", "signal", "mount"]);
        assert!(!logs_restored);
    }

    #[test]
    fn a_refusal_restores_the_log_sink_before_the_stderr_line() {
        let mut rec = Recorder::default();
        let mut events: Vec<String> = Vec::new();
        let commands = vec![
            BootCommand::RestoreLogSink,
            BootCommand::Stderr("phantombot: no such persona\n".to_string()),
        ];
        let code = apply_commands(&commands, &mut rec, &mut || {
            events.push("logs".to_string());
        });
        assert_eq!(code, None);
        assert_eq!(events, vec!["logs"]);
        assert_eq!(rec.events, vec!["stderr:phantombot: no such persona\n"]);
    }

    #[test]
    fn the_teardown_restores_the_screen_and_pops_the_kitty_flags_after_the_loop() {
        let mut rec = Recorder::default();
        let mut logs_restored = false;
        let commands = vec![
            BootCommand::UnsetPromptHost,
            BootCommand::RestoreLogSink,
            BootCommand::WriteStdout("off"),
            BootCommand::WriteStdout("\x1b[<u"),
        ];
        apply_commands(&commands, &mut rec, &mut || logs_restored = true);
        assert!(logs_restored);
        assert_eq!(rec.events, vec!["stdout:off", "stdout:\x1b[<u"]);
    }
}

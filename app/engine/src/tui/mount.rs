//! The mount: the loop on the real terminal (item 14b, `startTui`'s render
//! half).
//!
//! [`super::boot`] decides the bracket and the props, [`super::driver`] is
//! the loop, [`super::terminal_port`] is the terminal end. This module is the
//! seam that starts the loop between them:
//!
//! - the size the first frame lays out at is the console's, or the 80x24
//!   default when stdout cannot say (`terminalSize(stdout)`): a pipe reports
//!   nothing, and a zero height must never reach the layout engine;
//! - stdin goes into raw mode when the launch took the screen, and the guard
//!   is dropped after the loop returns — a panic unwind puts the tty back
//!   exactly like a clean exit;
//! - the keyboard and cursor modes Ink's `render()` set go on with it
//!   ([`ScreenModes`]): the kitty flag that tells Shift+Enter from Enter, and
//!   the hidden cursor (the app draws its own caret);
//! - the production port is built over the answers channel the host sends
//!   its [`HostAnswer`](super::app_host::HostAnswer)s on; the port's own drop
//!   parks the stdin reader, so whoever runs next (`init`'s prompts, a child)
//!   is the only reader.
//!
//! The loop itself is [`Driver::run`]; nothing here re-decides anything the
//! driver, the scene or the host already decide.

use std::io::{self, IsTerminal, Write};

use super::app::RouterOptions;
use super::driver::{Driver, DriverHost, DriverPort, DriverScene};
use super::terminal::{terminal_size, TerminalSize, KITTY_POP, KITTY_PUSH};
use super::terminal_port::{self, TerminalPort};

/// `cliCursor.hide` / `cliCursor.show`.
pub const HIDE_CURSOR: &str = "\x1b[?25l";
pub const SHOW_CURSOR: &str = "\x1b[?25h";

/// The terminal modes Ink's `render()` turned on and its unmount turned off.
///
/// - `kittyKeyboard: { mode: "enabled" }` pushes the disambiguate flag when
///   stdin AND stdout are TTYs. Without it a terminal sends a bare `\r` for
///   Shift+Enter, so the chat box would send instead of adding a line.
/// - log-update hides the cursor on a TTY stdout.
///
/// Dropping the guard undoes what was set, still inside the alternate screen
/// (kitty keeps one flag stack per screen), on a panic unwind too.
pub struct ScreenModes<W: Write> {
    out: W,
    kitty: bool,
    cursor: bool,
}

impl<W: Write> ScreenModes<W> {
    pub fn enter(mut out: W, stdin_tty: bool, stdout_tty: bool) -> Self {
        let kitty = stdin_tty && stdout_tty;
        if kitty {
            let _ = out.write_all(KITTY_PUSH.as_bytes());
        }
        if stdout_tty {
            let _ = out.write_all(HIDE_CURSOR.as_bytes());
        }
        let _ = out.flush();
        ScreenModes {
            out,
            kitty,
            cursor: stdout_tty,
        }
    }
}

impl<W: Write> Drop for ScreenModes<W> {
    fn drop(&mut self) {
        if self.kitty {
            let _ = self.out.write_all(KITTY_POP.as_bytes());
        }
        if self.cursor {
            let _ = self.out.write_all(SHOW_CURSOR.as_bytes());
        }
        let _ = self.out.flush();
    }
}

/// The size the first frame lays out at: the console's when it can be read,
/// else the 80x24 default (`terminalSize(stdout)`).
pub fn initial_size(console: Option<TerminalSize>) -> TerminalSize {
    terminal_size(
        console.map(|size| size.rows),
        console.map(|size| size.columns),
    )
}

/// Run the mounted app's live loop over a port at `size`: the driver is built
/// for the seeded window and the loop's exit code comes back (always 0 —
/// `^q` and a Quit answer both leave cleanly).
pub fn run_driver<S, H, P>(
    props: RouterOptions,
    scene: &mut S,
    host: &mut H,
    port: &mut P,
    size: TerminalSize,
) -> i32
where
    S: DriverScene,
    H: DriverHost,
    P: DriverPort,
{
    // The scene pages by the same height the frame is painted at.
    scene.resize(size.rows);
    let mut driver = Driver::new(props, size.columns, size.rows);
    driver.run(scene, host, port)
}

/// The mounted app on the real terminal: raw mode (when the launch took the
/// screen and stdin is a TTY), the console's size seeded into the driver, the
/// production port over the host's answers.
///
/// `port` is built by the caller over the answers channel
/// [`EngineHost::new`](super::engine_host::new) returned, so it can take the
/// port's [`waker`](TerminalPort::waker) and
/// [`stdin_reader`](TerminalPort::stdin_reader) handles before the loop starts
/// and owns them for its lifetime. Nothing here decides the launch: the caller
/// has already resolved it ([`super::boot::start`]).
pub fn run_terminal<S, H>(
    props: RouterOptions,
    scene: &mut S,
    host: &mut H,
    is_tty: bool,
    port: TerminalPort,
) -> i32
where
    S: DriverScene,
    H: DriverHost,
{
    let _raw = if is_tty {
        terminal_port::enter_raw_mode().ok()
    } else {
        None
    };
    let _modes = ScreenModes::enter(io::stdout(), is_tty, io::stdout().is_terminal());
    // Declared after the guards so it drops first: the stdin reader is parked
    // before the tty leaves raw mode.
    let mut port = port;
    let size = initial_size(terminal_port::console_size());
    run_driver(props, scene, host, &mut port, size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app_dispatch::{DispatchEnv, HostCommand};
    use crate::tui::app_host::EffectsHost;
    use crate::tui::app_render::RenderEnv;
    use crate::tui::app_shell::Shell;
    use crate::tui::chat::ChatRuntime;
    use crate::tui::dashboard;
    use crate::tui::doctor::Platform;
    use crate::tui::driver::Wake;
    use crate::tui::keys::KeysState;
    use crate::tui::paint::{move_to, CLEAR_LINE};
    use crate::tui::snapshot::{self, HostSnapshot};
    use crate::tui::system::SystemLogState;

    const COLS: usize = 100;
    const ROWS: usize = 25;

    #[test]
    fn initial_size_uses_the_console_size() {
        assert_eq!(
            initial_size(Some(TerminalSize {
                rows: 40,
                columns: 120
            })),
            TerminalSize {
                rows: 40,
                columns: 120
            }
        );
    }

    #[test]
    fn initial_size_falls_back_to_80x24_when_the_console_cannot_say() {
        assert_eq!(
            initial_size(None),
            TerminalSize {
                rows: 24,
                columns: 80
            }
        );
    }

    #[test]
    fn a_zero_dimension_is_as_useless_as_absent() {
        assert_eq!(
            initial_size(Some(TerminalSize {
                rows: 0,
                columns: 0
            })),
            TerminalSize {
                rows: 24,
                columns: 80
            }
        );
    }

    #[test]
    fn a_single_zero_dimension_falls_back_on_its_own() {
        assert_eq!(
            initial_size(Some(TerminalSize {
                rows: 0,
                columns: 120
            })),
            TerminalSize {
                rows: 24,
                columns: 120
            }
        );
        assert_eq!(
            initial_size(Some(TerminalSize {
                rows: 40,
                columns: 0
            })),
            TerminalSize {
                rows: 40,
                columns: 80
            }
        );
    }

    // --- the modes Ink's render() set -----------------------------------

    fn modes(stdin_tty: bool, stdout_tty: bool) -> (String, String) {
        let mut out = Vec::new();
        let guard = ScreenModes::enter(&mut out, stdin_tty, stdout_tty);
        let entered = String::from_utf8(guard.out.clone()).unwrap();
        drop(guard);
        let all = String::from_utf8(out).unwrap();
        let left = all[entered.len()..].to_string();
        (entered, left)
    }

    #[test]
    fn a_terminal_gets_the_kitty_flag_and_a_hidden_cursor_and_both_are_undone() {
        assert_eq!(
            modes(true, true),
            (
                format!("{KITTY_PUSH}{HIDE_CURSOR}"),
                format!("{KITTY_POP}{SHOW_CURSOR}")
            )
        );
    }

    #[test]
    fn the_kitty_flag_needs_both_ends_and_a_pipe_gets_nothing() {
        assert_eq!(
            modes(false, true),
            (HIDE_CURSOR.to_string(), SHOW_CURSOR.to_string())
        );
        assert_eq!(modes(true, false), (String::new(), String::new()));
    }

    #[test]
    fn a_panic_in_the_loop_still_undoes_the_modes() {
        let mut out = Vec::new();
        let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _modes = ScreenModes::enter(&mut out, true, true);
            panic!("the loop died");
        }));
        assert!(run.is_err());
        let all = String::from_utf8(out).unwrap();
        assert!(all.ends_with(&format!("{KITTY_POP}{SHOW_CURSOR}")));
    }

    // --- the loop at the seeded size ------------------------------------

    struct Port {
        now: u64,
        wakes: std::collections::VecDeque<Option<Wake>>,
        written: Vec<String>,
    }

    impl DriverPort for Port {
        fn now_ms(&mut self) -> u64 {
            self.now
        }
        fn next_wake(&mut self, _timeout_ms: Option<u64>) -> Option<Wake> {
            self.wakes.pop_front().unwrap_or(None)
        }
        fn write(&mut self, bytes: &str) {
            self.written.push(bytes.to_string());
        }
    }

    #[derive(Default)]
    struct Host;

    impl EffectsHost for Host {
        fn open_session(&mut self, _token: u64, _persona: &str) {}
        fn close_session(&mut self, _token: u64) {}
        fn gather_status(&mut self, _token: u64, _persona: &str, _chain: Option<&[String]>) {}
        fn probe_service(&mut self) {}
        fn run_doctor(&mut self, _token: u64, _persona: &str) {}
    }

    impl DriverHost for Host {
        fn command(&mut self, _shell: &mut Shell, _host: &HostSnapshot, _command: HostCommand) {}
    }

    struct Scene {
        rows: usize,
        host: HostSnapshot,
        view: dashboard::HostSnapshot,
        keys_state: KeysState,
        system_state: SystemLogState,
    }

    /// The one persona the mount's test scene shows: `robbie`, complete.
    fn robbie() -> snapshot::PersonaSnapshot {
        use crate::persona_complete::{PersonaCompleteness, WizardStep};
        snapshot::PersonaSnapshot {
            name: "robbie".to_string(),
            dir: "/tmp/personas/robbie".to_string(),
            is_default: true,
            autostart: true,
            autostart_mode: "login".to_string(),
            autostart_via_default: false,
            chain: Vec::new(),
            native_keys: Vec::new(),
            resolved_harness: None,
            brain_configured: false,
            channels: vec!["cli only".to_string()],
            voice_provider: None,
            voice_key_env: None,
            voice_name: None,
            voice_hears: false,
            identity: snapshot::IdentitySnapshot {
                files: Vec::new(),
                description: None,
            },
            channel_details: Vec::new(),
            nightly: None,
            secret_names: None,
            mcp_servers: None,
            memory: snapshot::MemorySnapshot {
                db_path: "/tmp/personas/robbie/memory.sqlite".to_string(),
                db_bytes: Some(1024),
                journal_rows: None,
                oldest_journal_day: None,
                drawer_counts: None,
                kb_notes: None,
                kb_links: None,
                embedding: None,
                indexed_in_space: None,
                indexed_total: None,
            },
            completeness: PersonaCompleteness {
                persona: "robbie".to_string(),
                complete: true,
                requirements: Vec::new(),
                resume_at: WizardStep::Done,
            },
            config_sources: None,
        }
    }

    impl Scene {
        fn new() -> Self {
            let host = HostSnapshot {
                version: crate::version::VERSION.to_string(),
                service_active: None,
                update_channel: "stable".to_string(),
                default_persona: "robbie".to_string(),
                personas_dir: "/tmp/personas".to_string(),
                personas: vec![robbie()],
            };
            let view = crate::tui::app_scene::dashboard_host(&host, None);
            Scene {
                rows: 0,
                host,
                view,
                keys_state: KeysState::default(),
                system_state: SystemLogState::default(),
            }
        }
    }

    impl DriverScene for Scene {
        fn sync(&mut self, _shell: &Shell, _now_ms: u64) {}
        fn resize(&mut self, rows: usize) {
            self.rows = rows;
        }
        fn persona_present(&self) -> bool {
            true
        }
        fn host(&self) -> &HostSnapshot {
            &self.host
        }
        fn dispatch_env(&self) -> DispatchEnv<'_> {
            DispatchEnv {
                personas: &self.view.personas,
                keys_rows: &[],
                mcp_servers: &[],
                system: crate::tui::app_dispatch::SystemScope {
                    body_rows: 10,
                    filtered_len: 0,
                    types: &[],
                    personas: &[],
                    source_count: 0,
                },
                configure: None,
                inbox: "/tmp/inbox",
                rows: self.rows,
            }
        }
        fn render_env(&self) -> RenderEnv<'_> {
            RenderEnv {
                version: crate::version::VERSION,
                host: &self.view,
                persona: self.view.personas.first(),
                chat: None,
                chat_runtime: ChatRuntime::default(),
                configure: None,
                configure_status: None,
                keys: None,
                system: None,
                system_logs: None,
                doctor_report: None,
                doctor_status: &[],
                doctor_running: false,
                platform: Platform::Linux,
                mcp_servers: &[],
                archive_count: None,
                editor: None,
                wizard: None,
                create_persona: None,
                dashboard_cursor: 0,
                configure_cursor: 0,
                keys_state: &self.keys_state,
                system_state: &self.system_state,
                doctor_offset: 0,
                mcp_cursor: 0,
                new_persona_cursor: 0,
                confirm_state: None,
                ask_state: None,
                choose_cursor: None,
                search_state: None,
                brain_test_state: None,
                brain_test_spinner: "",
                reembed_elapsed_ms: 0.0,
            }
        }
        fn busy_since(&self) -> Option<u64> {
            None
        }
    }

    fn props() -> RouterOptions {
        RouterOptions {
            start_persona: Some("robbie".to_string()),
            default_persona: "robbie".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn the_loop_paints_for_the_seeded_window_and_quits_cleanly() {
        let mut scene = Scene::new();
        let mut host = Host;
        // `^q` is the chat's quit key.
        let mut port = Port {
            now: 1_000,
            wakes: vec![Some(Wake::Input("\u{11}".to_string()))].into(),
            written: Vec::new(),
        };
        let size = TerminalSize {
            rows: ROWS,
            columns: COLS,
        };
        assert_eq!(
            run_driver(props(), &mut scene, &mut host, &mut port, size),
            0
        );
        let first = port
            .written
            .first()
            .expect("the mount paints a first frame");
        // One CLEAR_LINE per painted row, and the cursor parked one row below
        // the frame — the window's height came from the seed, not a default.
        assert_eq!(first.matches(CLEAR_LINE).count(), ROWS);
        assert!(first.contains(&move_to(ROWS + 1)));
    }

    #[test]
    fn the_seeded_width_reaches_the_frame() {
        let mut scene = Scene::new();
        let mut host = Host;
        let mut port = Port {
            now: 1_000,
            wakes: vec![Some(Wake::Input("\u{11}".to_string()))].into(),
            written: Vec::new(),
        };
        let size = TerminalSize {
            rows: 21,
            columns: 90,
        };
        assert_eq!(
            run_driver(props(), &mut scene, &mut host, &mut port, size),
            0
        );
        let first = port
            .written
            .first()
            .expect("the mount paints a first frame");
        assert_eq!(first.matches(CLEAR_LINE).count(), 21);
        assert!(first.contains(&move_to(22)));
        // The scene pages by the seeded height too, not by the one it was
        // built with.
        assert_eq!(scene.dispatch_env().rows, 21);
    }
}

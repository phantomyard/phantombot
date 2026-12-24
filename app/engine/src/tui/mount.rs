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
//! - the production port is [`TerminalPort::start`], over the answers channel
//!   the host sends its [`HostAnswer`]s on; the port's own drop parks the
//!   stdin reader, so whoever runs next (`init`'s prompts, a child) is the
//!   only reader.
//!
//! The loop itself is [`Driver::run`]; nothing here re-decides anything the
//! driver, the scene or the host already decide.

use std::sync::mpsc::Receiver;

use super::app::RouterOptions;
use super::app_host::HostAnswer;
use super::driver::{Driver, DriverHost, DriverPort, DriverScene};
use super::terminal::{terminal_size, TerminalSize};
use super::terminal_port::{self, TerminalPort};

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
    let mut driver = Driver::new(props, size.columns, size.rows);
    driver.run(scene, host, port)
}

/// The mounted app on the real terminal: raw mode (when the launch took the
/// screen and stdin is a TTY), the console's size seeded into the driver, the
/// production port over the host's answers.
///
/// `answers` is the receiving end [`EngineHost::new`](super::engine_host::EngineHost::new)
/// returned; the loop drains it for [`HostAnswer`]s. Nothing here decides the
/// launch: the caller has already resolved it ([`super::boot::start`]).
pub fn run_terminal<S, H>(
    props: RouterOptions,
    scene: &mut S,
    host: &mut H,
    is_tty: bool,
    answers: Receiver<HostAnswer>,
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
    let size = initial_size(terminal_port::console_size());
    let mut port = TerminalPort::start(answers);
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
    use crate::tui::dashboard::{HostSnapshot, PersonaSnapshot};
    use crate::tui::doctor::Platform;
    use crate::tui::driver::Wake;
    use crate::tui::keys::KeysState;
    use crate::tui::paint::{move_to, CLEAR_LINE};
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
        fn command(&mut self, _shell: &mut Shell, _command: HostCommand) {}
    }

    struct Scene {
        host: HostSnapshot,
        keys_state: KeysState,
        system_state: SystemLogState,
    }

    impl Scene {
        fn new() -> Self {
            Scene {
                host: HostSnapshot {
                    version: crate::version::VERSION.to_string(),
                    service_active: None,
                    update_channel: "stable".to_string(),
                    default_persona: "robbie".to_string(),
                    personas_dir: "/tmp/personas".to_string(),
                    personas: vec![PersonaSnapshot {
                        name: "robbie".to_string(),
                        is_default: true,
                        autostart: true,
                        complete: true,
                        brain: Some("claude".to_string()),
                        channels: vec!["cli only".to_string()],
                        memory_db_bytes: Some(1024),
                    }],
                },
                keys_state: KeysState::default(),
                system_state: SystemLogState::default(),
            }
        }
    }

    impl DriverScene for Scene {
        fn sync(&mut self, _shell: &Shell, _now_ms: u64) {}
        fn resize(&mut self, _rows: usize) {}
        fn persona_present(&self) -> bool {
            true
        }
        fn dispatch_env(&self) -> DispatchEnv<'_> {
            DispatchEnv {
                personas: &self.host.personas,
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
                rows: ROWS,
            }
        }
        fn render_env(&self) -> RenderEnv<'_> {
            RenderEnv {
                version: crate::version::VERSION,
                host: &self.host,
                persona: self.host.personas.first(),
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
    }
}

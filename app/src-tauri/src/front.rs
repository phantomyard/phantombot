//! The `phantomyard-ai` front door (S1 in app/PLAN.md): decides from argv,
//! before any GUI code runs, whether this run is the desktop app or a command
//! line one. Command line runs go to the built-in phantombot CLI (the
//! `phantombot-host` sidecar), on the normal phantombot data, until each area
//! is ported to Rust.
//!
//!   phantomyard-ai               TUI in a terminal; Desktop with no terminal
//!   phantomyard-ai --desktop     Desktop (shortcuts and autostart use this or --hidden)
//!   phantomyard-ai -p "<prompt>" one headless answer (phantombot ask)
//!   phantomyard-ai serve         the phantom as a service (phantombot run)
//!   phantomyard-ai <anything>    that phantombot command
//!   phantombot <anything>        the same CLI under the permanent alias (S-last)
//!
//! A command already ported to Rust (S2+, the `phantomyard-engine` crate in
//! app/engine) runs in this process; every other one goes to the built-in
//! engine. `PHANTOMYARD_NATIVE=0` sends everything to the built-in engine.
//!
//! No Tauri types and no GTK: a Linux server without a display runs every
//! route except Desktop.

use std::{io::IsTerminal, path::Path, process::Command};

/// Flags only the desktop app understands: seeing one means Desktop. Shared
/// with the Windows console launcher, which must not wait on a Desktop run.
#[cfg(test)]
const DESKTOP_ONLY: &[&str] = phantomyard_ai_console::DESKTOP_FLAGS;
/// The app's own one-shot probes, answered in lib.rs before the GUI starts.
const DESKTOP_PROBES: &[&str] = &["--log-path", "--phantombot-probe"];

#[derive(Debug, PartialEq, Eq)]
pub enum Route {
    Desktop,
    /// Print the front door's commands, then the engine's `--help`.
    Help,
    /// Print the engine's version (same commit and version as the app).
    Version,
    /// Run the built-in phantombot CLI with these arguments.
    Engine(Vec<String>),
}

/// `argv0` is the name the binary was called by, `args` excludes it.
///
/// The permanent `phantombot` alias (S-last in app/PLAN.md) is the phantombot
/// CLI, whatever it is handed: never the desktop app and never this front
/// door's own help, because `phantombot --help` is the engine's, as it always
/// was. `phantombot --version` stays the bare version string scripts parse.
/// Every other name is the app's own front door, [`route`].
pub fn route_named(argv0: &str, args: &[String], interactive: bool) -> Route {
    if phantomyard_engine::call_name::is_phantombot_alias(argv0) {
        return match (args.len(), args.first().map(String::as_str)) {
            (1, Some("--version")) => Route::Version,
            _ => Route::Engine(args.to_vec()),
        };
    }
    route(args, interactive)
}

/// `args` excludes argv[0]. `interactive` = a terminal on stdin and stdout.
pub fn route(args: &[String], interactive: bool) -> Route {
    // Older macOS hands a Finder launch a process serial number argument.
    let args: Vec<String> = args
        .iter()
        .filter(|a| !a.starts_with("-psn_"))
        .cloned()
        .collect();
    let Some(first) = args.first() else {
        // Double-click, Start menu, Dock: no terminal, so the app.
        return if interactive {
            Route::Engine(vec![])
        } else {
            Route::Desktop
        };
    };
    // Desktop only when every argument is a desktop flag (what shortcuts and
    // autostart pass): a `--hidden` inside a prompt or message is data.
    if phantomyard_ai_console::is_desktop_run(&args) || DESKTOP_PROBES.contains(&first.as_str()) {
        return Route::Desktop;
    }
    match (first.as_str(), args.len()) {
        ("--version" | "-V", 1) => Route::Version,
        ("--help" | "-h" | "help", 1) => Route::Help,
        ("-p" | "--print", _) => {
            // Passed through as typed. `ask` itself reads a piped stdin when
            // there is no prompt, or "-" in either form (src/cli/ask.ts
            // promptSource), so `echo hi | phantomyard-ai -p --persona kai`
            // works without this router guessing which flags take values.
            let mut engine = vec!["ask".to_string()];
            engine.extend(args[1..].iter().cloned());
            Route::Engine(engine)
        }
        ("serve", _) => {
            let mut engine = vec!["run".to_string()];
            engine.extend(args[1..].iter().cloned());
            Route::Engine(engine)
        }
        _ => Route::Engine(args),
    }
}

pub const HELP: &str = "\
phantomyard-ai: Phantomyard Desktop and the phantombot engine, one binary.

  phantomyard-ai                 terminal UI (opens Desktop when there is no terminal)
  phantomyard-ai --desktop       Phantomyard Desktop
  phantomyard-ai -p \"<prompt>\"   one headless answer (same as: ask)
  phantomyard-ai serve           run the phantom as a service (same as: run)
  phantomyard-ai <command>       any phantombot command below

update, install and uninstall stay on the standalone phantombot for now.

";

/// Whether this run has a terminal to talk to. On Windows the release build
/// is a GUI program, so it first joins the console it was started from;
/// joining one is not enough on its own, since `echo hi | phantomyard-ai -p`
/// has a console but its stdin is a pipe.
pub fn interactive() -> bool {
    let _joined = console::attach_parent();
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// Runs a non-Desktop route and returns the exit code (Unix replaces this
/// process with the engine instead, so the terminal, signals and exit code
/// are the engine's own).
pub fn launch(route: Route, engine: &Path) -> i32 {
    match route {
        Route::Desktop => unreachable!("Desktop is the GUI's job"),
        Route::Version => match engine_version(engine) {
            Some(v) => {
                println!("{v}");
                0
            }
            None => {
                eprintln!("phantomyard-ai: the built-in phantombot did not answer --version");
                1
            }
        },
        Route::Help => {
            use std::io::Write;
            print!("{HELP}");
            let _ = std::io::stdout().flush();
            run_engine(engine, &["--help".to_string()])
        }
        Route::Engine(args) => match phantomyard_engine::run_native(&args) {
            Some(code) => code,
            None => run_engine(engine, &args),
        },
    }
}

/// The engine's `{phantombot, pi, bun}` probe, reduced to the bare version
/// scripts expect from `phantombot --version`.
fn engine_version(engine: &Path) -> Option<String> {
    let out = Command::new(engine).arg("--version").output().ok()?;
    if !out.status.success() {
        return None;
    }
    parse_engine_version(&out.stdout)
}

pub fn parse_engine_version(stdout: &[u8]) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(stdout).ok()?;
    value["phantombot"].as_str().map(str::to_string)
}

#[cfg(unix)]
fn run_engine(engine: &Path, args: &[String]) -> i32 {
    use std::os::unix::process::CommandExt;
    let err = Command::new(engine).args(args).exec();
    eprintln!(
        "phantomyard-ai: the built-in phantombot ({}) could not start: {err}",
        engine.display()
    );
    127
}

#[cfg(windows)]
fn run_engine(engine: &Path, args: &[String]) -> i32 {
    // A per-process handler, not the inherited ignore flag: the engine must
    // still get Ctrl+C (phantomyard_ai_console::survive_ctrl_c).
    phantomyard_ai_console::survive_ctrl_c();
    match Command::new(engine).args(args).status() {
        Ok(status) => status.code().unwrap_or(1),
        Err(err) => {
            eprintln!(
                "phantomyard-ai: the built-in phantombot ({}) could not start: {err}",
                engine.display()
            );
            127
        }
    }
}

#[cfg(windows)]
mod console {
    //! The release build is a GUI-subsystem program (no console window on a
    //! double-click), so a run from cmd or PowerShell has no stdio until it
    //! joins the parent's console. Typed in a shell, `phantomyard-ai` is the
    //! console launcher (app/console, `phantomyard-ai.com`), which the shell
    //! waits on; this is the console the app joins. The engine child inherits whatever the
    //! std handles are at spawn time.
    use std::{fs::OpenOptions, os::windows::io::IntoRawHandle};

    type Handle = *mut core::ffi::c_void;
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    const STD_INPUT_HANDLE: u32 = -10i32 as u32;
    const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
    const STD_ERROR_HANDLE: u32 = -12i32 as u32;

    #[link(name = "kernel32")]
    extern "system" {
        fn AttachConsole(process: u32) -> i32;
        fn FreeConsole() -> i32;
        fn GetStdHandle(which: u32) -> Handle;
        fn SetStdHandle(which: u32, handle: Handle) -> i32;
    }

    fn unset(handle: Handle) -> bool {
        handle.is_null() || handle as isize == -1
    }

    /// Joins the starting console. Std handles a script already redirected
    /// are kept; only missing ones are pointed at the console.
    pub fn attach_parent() -> bool {
        // SAFETY: plain Win32 calls on this process's own console and handles.
        unsafe {
            if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
                return false;
            }
            for (which, name, write) in [
                (STD_INPUT_HANDLE, "CONIN$", false),
                (STD_OUTPUT_HANDLE, "CONOUT$", true),
                (STD_ERROR_HANDLE, "CONOUT$", true),
            ] {
                if unset(GetStdHandle(which)) {
                    if let Ok(file) = OpenOptions::new().read(true).write(write).open(name) {
                        SetStdHandle(which, file.into_raw_handle() as Handle);
                    }
                }
            }
        }
        true
    }

    /// The Desktop route: let go of the console so the prompt is not held.
    pub fn detach() {
        // SAFETY: detaching from a console this process attached to.
        unsafe {
            FreeConsole();
        }
    }
}

#[cfg(not(windows))]
mod console {
    pub fn attach_parent() -> bool {
        false
    }
    pub fn detach() {}
}

pub use console::detach as detach_console;

#[cfg(test)]
mod tests {
    use super::*;

    fn a(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    fn engine(args: &[&str]) -> Route {
        Route::Engine(a(args))
    }

    #[test]
    fn bare_run_is_the_tui_in_a_terminal_and_desktop_otherwise() {
        assert_eq!(route(&[], true), engine(&[]));
        assert_eq!(route(&[], false), Route::Desktop);
        // A Finder launch on older macOS.
        assert_eq!(route(&a(&["-psn_0_12345"]), false), Route::Desktop);
    }

    #[test]
    fn desktop_flags_and_probes_open_the_app() {
        for args in [
            a(&["--desktop"]),
            a(&["--hidden"]),
            a(&["--hidden", "--desktop"]),
            a(&["--log-path"]),
            a(&["--phantombot-probe"]),
        ] {
            assert_eq!(route(&args, true), Route::Desktop, "{args:?}");
        }
    }

    #[test]
    fn front_door_commands_map_onto_phantombot() {
        assert_eq!(
            route(&a(&["-p", "hi there"]), false),
            engine(&["ask", "hi there"])
        );
        assert_eq!(
            route(&a(&["--print", "hi", "--persona", "kai"]), true),
            engine(&["ask", "hi", "--persona", "kai"])
        );
        // A piped prompt is ask's to read (src/cli/ask.ts promptSource).
        assert_eq!(route(&a(&["-p"]), false), engine(&["ask"]));
        assert_eq!(route(&a(&["-p"]), true), engine(&["ask"]));
        assert_eq!(
            route(&a(&["-p", "--persona", "kai", "-"]), false),
            engine(&["ask", "--persona", "kai", "-"])
        );
        assert_eq!(route(&a(&["serve"]), false), engine(&["run"]));
        assert_eq!(
            route(&a(&["serve", "--persona", "kai"]), false),
            engine(&["run", "--persona", "kai"])
        );
    }

    #[test]
    fn desktop_flags_inside_command_data_stay_command_data() {
        // Review (Kai): these opened GTK and dropped the command.
        for args in [
            a(&["-p", "--", "--hidden"]),
            a(&["-p", "--hidden"]),
            a(&["ask", "--", "--hidden"]),
            a(&["notify", "--message", "--desktop"]),
            a(&["--", "--desktop"]),
        ] {
            assert!(matches!(route(&args, false), Route::Engine(_)), "{args:?}");
            assert!(matches!(route(&args, true), Route::Engine(_)), "{args:?}");
        }
        assert_eq!(
            route(&a(&["-p", "--", "--hidden"]), false),
            engine(&["ask", "--", "--hidden"])
        );
    }

    #[test]
    fn everything_else_passes_through_untouched() {
        assert_eq!(
            route(&a(&["task", "list"]), false),
            engine(&["task", "list"])
        );
        assert_eq!(
            route(&a(&["notify", "--message", "-p"]), false),
            engine(&["notify", "--message", "-p"])
        );
        assert_eq!(
            route(&a(&["ask", "--help"]), true),
            engine(&["ask", "--help"])
        );
        // Blocked commands are refused by the engine itself (app/host/role.ts),
        // so a direct phantombot-host run is covered too.
        assert_eq!(route(&a(&["update"]), true), engine(&["update"]));
    }

    #[test]
    fn desktop_flags_are_shared_with_the_console_launcher() {
        assert!(DESKTOP_ONLY.contains(&"--desktop"));
        assert!(DESKTOP_ONLY.contains(&crate::presence::HIDDEN_FLAG));
        for flag in DESKTOP_ONLY {
            assert_eq!(route(&a(&[flag]), true), Route::Desktop);
            assert!(phantomyard_ai_console::opens_desktop(
                &[std::ffi::OsString::from(flag)],
                true
            ));
        }
    }

    #[test]
    fn the_phantombot_alias_is_always_the_cli() {
        let alias = "/usr/local/bin/phantombot";
        // A bare alias never opens the desktop, not even without a terminal.
        assert_eq!(route_named(alias, &[], false), engine(&[]));
        assert_eq!(route_named(alias, &[], true), engine(&[]));
        // The desktop flags are the engine's to reject, not ours to act on.
        assert_eq!(
            route_named(alias, &a(&["--desktop"]), true),
            engine(&["--desktop"])
        );
        assert_eq!(
            route_named(alias, &a(&["--log-path"]), true),
            engine(&["--log-path"])
        );
        // `phantombot --help` is the engine's help, not this front door's.
        assert_eq!(
            route_named(alias, &a(&["--help"]), false),
            engine(&["--help"])
        );
        assert_eq!(
            route_named(alias, &a(&["help", "task"]), false),
            engine(&["help", "task"])
        );
        // `-p` and `serve` are the app's shorthand; phantombot has neither.
        assert_eq!(
            route_named(alias, &a(&["-p", "hi"]), false),
            engine(&["-p", "hi"])
        );
        assert_eq!(
            route_named(alias, &a(&["serve"]), false),
            engine(&["serve"])
        );
        assert_eq!(route_named(alias, &a(&["--version"]), true), Route::Version);
        // Windows: the same alias with the executable suffix.
        assert_eq!(
            route_named("C:\\Users\\andrew\\.local\\bin\\phantombot.exe", &[], false),
            engine(&[])
        );
    }

    #[test]
    fn the_app_keeps_its_own_front_door() {
        let app = "/opt/phantomyard/phantomyard-ai";
        assert_eq!(route_named(app, &[], false), Route::Desktop);
        assert_eq!(
            route_named(app, &a(&["-p", "hi"]), false),
            engine(&["ask", "hi"])
        );
        assert_eq!(route_named(app, &a(&["--help"]), false), Route::Help);
        assert_eq!(route_named(app, &a(&["--version"]), false), Route::Version);
    }

    #[test]
    fn version_and_help() {
        assert_eq!(route(&a(&["--version"]), false), Route::Version);
        assert_eq!(route(&a(&["-V"]), false), Route::Version);
        assert_eq!(route(&a(&["--help"]), false), Route::Help);
        assert_eq!(route(&a(&["help"]), false), Route::Help);
        // `help task` is the engine's.
        assert_eq!(
            route(&a(&["help", "task"]), false),
            engine(&["help", "task"])
        );
        assert_eq!(
            parse_engine_version(br#"{"phantombot":"1.1.547","pi":"1.10.0","bun":"1.3"}"#),
            Some("1.1.547".into())
        );
        assert_eq!(parse_engine_version(b"not json"), None);
    }
}

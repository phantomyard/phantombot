//! `phantomyard-ai.com`, the Windows console launcher.
//!
//! The release `phantomyard-ai.exe` is a GUI-subsystem program, so a
//! double-click opens no console window. The cost is that cmd and PowerShell
//! do not wait for a GUI program: the prompt came back before a command line
//! run had printed anything. Both shells try `.COM` before `.EXE` (PATHEXT),
//! so typing `phantomyard-ai` runs this console program instead. It starts
//! the app next to it with the same arguments and the same console, waits,
//! and hands back its exit code. Desktop runs are started and left alone, so
//! the shell is not held while the app is open.
//!
//! The installer puts this file alone in `<install dir>\bin` and adds that
//! folder to the user's PATH (src-tauri/windows/hooks.nsh), so the app's other
//! files (the uninstaller, the engine) stay off PATH.

use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
};

/// Flags only the desktop app understands. The app's router (front.rs) uses
/// this same list, so the two can never disagree on what is a Desktop run.
pub const DESKTOP_FLAGS: &[&str] = &["--desktop", "--hidden"];

/// The GUI program this launcher fronts.
pub const APP_EXE: &str = "phantomyard-ai.exe";

/// Tells the app which name it was called by. Its own argv[0] cannot: a Windows
/// program does not choose that for the one it starts, and an AppImage's runtime
/// starts the app by its real path and sets this same variable.
pub const CALL_NAME_ENV: &str = "ARGV0";

/// `phantombot.com`: this launcher under its other name. That is always the
/// command line, as in front.rs, never Desktop.
pub fn is_phantombot(launcher: &Path) -> bool {
    launcher
        .file_stem()
        .is_some_and(|stem| stem.eq_ignore_ascii_case("phantombot"))
}

/// Whether these (non-empty) arguments ask for Desktop: every one of them is
/// a desktop flag. That is exactly what shortcuts and autostart pass
/// (`--desktop`, `--hidden`). Anything else is a command line run, so a
/// `--hidden` inside a prompt or message (`-p -- --hidden`, `ask -- --hidden`,
/// `notify --message --hidden`) is data for the engine, never a GUI switch.
/// front.rs and this launcher both decide with this one function.
pub fn is_desktop_run<S: AsRef<OsStr>>(args: &[S]) -> bool {
    !args.is_empty()
        && args.iter().all(|a| {
            a.as_ref()
                .to_str()
                .is_some_and(|a| DESKTOP_FLAGS.contains(&a))
        })
}

/// Whether this run opens Desktop, so the launcher must not wait for it.
/// `interactive` = a terminal on stdin and stdout. A bare run with no
/// terminal (e.g. output redirected) is Desktop too, as in front.rs.
pub fn opens_desktop(args: &[OsString], interactive: bool) -> bool {
    if args.is_empty() {
        return !interactive;
    }
    is_desktop_run(args)
}

/// Keeps a waiting parent (this launcher, or the app waiting on its engine)
/// alive through Ctrl+C and Ctrl+Break, so it can hand back the child's exit
/// code. The child gets the event itself through the shared console.
///
/// A registered handler is per-process; `SetConsoleCtrlHandler(NULL, TRUE)`
/// is not: its ignore flag is INHERITED, so a child (Bun's SIGINT included)
/// never saw Ctrl+C. Never use the NULL form here.
#[cfg(windows)]
pub fn survive_ctrl_c() {
    // SAFETY: registers a plain function as this process's console handler.
    unsafe {
        win::SetConsoleCtrlHandler(Some(win::swallow), 1);
    }
}

#[cfg(not(windows))]
pub fn survive_ctrl_c() {}

#[cfg(windows)]
#[doc(hidden)]
pub mod win {
    pub const CTRL_C_EVENT: u32 = 0;
    pub const CTRL_BREAK_EVENT: u32 = 1;

    #[link(name = "kernel32")]
    extern "system" {
        pub fn SetConsoleCtrlHandler(
            handler: Option<unsafe extern "system" fn(u32) -> i32>,
            add: i32,
        ) -> i32;
        pub fn GenerateConsoleCtrlEvent(event: u32, group: u32) -> i32;
    }

    /// Handled (TRUE) for Ctrl+C / Ctrl+Break; anything else (close, logoff,
    /// shutdown) falls through to the default, which ends the process.
    pub unsafe extern "system" fn swallow(event: u32) -> i32 {
        i32::from(event == CTRL_C_EVENT || event == CTRL_BREAK_EVENT)
    }
}

/// The app next to the launcher, or one folder up (the installed layout:
/// `<install dir>\bin\phantomyard-ai.com` and `<install dir>\phantomyard-ai.exe`).
pub fn locate_app(launcher: &Path) -> Option<PathBuf> {
    let dir = launcher.parent()?;
    [Some(dir), dir.parent()]
        .into_iter()
        .flatten()
        .map(|d| d.join(APP_EXE))
        .find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn only_desktop_runs_are_left_running() {
        assert!(opens_desktop(&os(&["--desktop", "--hidden"]), true));
        assert!(opens_desktop(&os(&["--hidden"]), true));
        assert!(opens_desktop(&os(&[]), false));
        // A desktop flag that is command data is the engine's (review, Kai).
        for args in [
            os(&["-p", "--", "--hidden"]),
            os(&["-p", "--hidden"]),
            os(&["ask", "--", "--hidden"]),
            os(&["notify", "--message", "--desktop"]),
            os(&["--hidden", "task", "list"]),
            os(&["--", "--desktop"]),
        ] {
            assert!(!opens_desktop(&args, true), "{args:?}");
            assert!(!opens_desktop(&args, false), "{args:?}");
        }
        // The TUI, -p, serve and every phantombot command are waited on.
        assert!(!opens_desktop(&os(&[]), true));
        for args in [
            os(&["-p", "hi"]),
            os(&["serve"]),
            os(&["task", "list"]),
            os(&["--version"]),
            os(&["--log-path"]),
            os(&["notify", "--message", "desktop"]),
        ] {
            assert!(!opens_desktop(&args, true), "{args:?}");
            assert!(!opens_desktop(&args, false), "{args:?}");
        }
    }

    #[test]
    fn the_launcher_knows_its_other_name() {
        assert!(is_phantombot(Path::new("bin/phantombot.com")));
        assert!(is_phantombot(Path::new("bin/PHANTOMBOT.COM")));
        assert!(!is_phantombot(Path::new("bin/phantomyard-ai.com")));
    }

    #[test]
    fn finds_the_app_beside_or_above_the_launcher() {
        let root = std::env::temp_dir().join(format!("pyai-console-{}", std::process::id()));
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let launcher = bin.join("phantomyard-ai.com");
        assert_eq!(locate_app(&launcher), None);

        fs::write(root.join(APP_EXE), b"").unwrap();
        assert_eq!(locate_app(&launcher), Some(root.join(APP_EXE)));

        // A copy beside the launcher (a dev build, a portable folder) wins.
        fs::write(bin.join(APP_EXE), b"").unwrap();
        assert_eq!(locate_app(&launcher), Some(bin.join(APP_EXE)));

        // A folder with the right name is not the app.
        fs::remove_file(bin.join(APP_EXE)).unwrap();
        fs::create_dir(bin.join(APP_EXE)).unwrap();
        assert_eq!(locate_app(&launcher), Some(root.join(APP_EXE)));
        fs::remove_dir_all(&root).unwrap();
    }
}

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
    ffi::OsString,
    path::{Path, PathBuf},
};

/// Flags only the desktop app understands. The app's router (front.rs) uses
/// this same list, so the two can never disagree on what is a Desktop run.
pub const DESKTOP_FLAGS: &[&str] = &["--desktop", "--hidden"];

/// The GUI program this launcher fronts.
pub const APP_EXE: &str = "phantomyard-ai.exe";

/// Whether this run opens Desktop, so the launcher must not wait for it.
/// `interactive` = a terminal on stdin and stdout. A bare run with no
/// terminal (e.g. output redirected) is Desktop too, as in front.rs.
pub fn opens_desktop(args: &[OsString], interactive: bool) -> bool {
    if args.is_empty() {
        return !interactive;
    }
    args.iter()
        .any(|a| a.to_str().is_some_and(|a| DESKTOP_FLAGS.contains(&a)))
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

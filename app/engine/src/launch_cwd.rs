//! `lib/launchCwd.ts` (#575): the directory an interactive TUI turn works in.
//!
//! A human who runs `phantombot` from `~/Work/project` means "work here" — the
//! same contract as `pi`, `claude` and `codex`. Interactive launches only: the
//! full-screen TUI and its `--no-tui` line-mode twin. `phantombot ask` and every
//! channel keep `homedir()`.
//!
//! Falls back to the home directory when the launch cwd is gone (deleted out
//! from under the shell, so `process.cwd()` throws) or is not a directory the
//! user can list: a harness spawned in an unreadable cwd fails in ways that look
//! nothing like the cause.

use std::path::{Path, PathBuf};

/// `launchWorkingDir()`: the process cwd when it is a readable, searchable
/// directory, else `homedir()`.
pub fn launch_working_dir() -> PathBuf {
    launch_working_dir_with(|| std::env::current_dir().ok(), crate::paths::home)
}

/// The same with the two seams a test can substitute: the cwd probe (throwing
/// or `None` when the directory is gone) and the home directory.
pub fn launch_working_dir_with(
    cwd: impl FnOnce() -> Option<PathBuf>,
    home: impl FnOnce() -> PathBuf,
) -> PathBuf {
    if let Some(dir) = cwd() {
        if is_listable_dir(&dir) {
            return dir;
        }
    }
    home()
}

/// `statSync(dir).isDirectory()` + `accessSync(dir, R_OK | X_OK)`: listing the
/// directory needs read, and resolving `.` inside it needs search (`X_OK` on
/// Unix); on Windows both are read. `read_dir` alone succeeds on a mode `0400`
/// directory that TS rejects, so require both probes.
fn is_listable_dir(dir: &Path) -> bool {
    std::fs::metadata(dir).map(|m| m.is_dir()).unwrap_or(false)
        && std::fs::read_dir(dir).is_ok()
        && std::fs::metadata(dir.join(".")).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> PathBuf {
        PathBuf::from("/home/tester")
    }

    #[test]
    fn a_readable_launch_directory_is_kept() {
        let dir = std::env::temp_dir();
        let got = launch_working_dir_with(|| Some(dir.clone()), home);
        assert_eq!(got, dir);
    }

    #[test]
    fn a_gone_launch_directory_falls_back_to_home() {
        // `process.cwd()` throws when the directory was deleted: the seam
        // reports `None`.
        let got = launch_working_dir_with(|| None, home);
        assert_eq!(got, home());
        // a path that does not exist at all
        let missing = std::env::temp_dir().join("phantombot-launch-cwd-does-not-exist");
        assert_eq!(launch_working_dir_with(|| Some(missing), home), home());
    }

    #[test]
    fn a_regular_file_is_not_a_working_directory() {
        let file = std::env::temp_dir().join("phantombot-launch-cwd-file.txt");
        std::fs::write(&file, "x").unwrap();
        let got = launch_working_dir_with(|| Some(file.clone()), home);
        let _ = std::fs::remove_file(&file);
        assert_eq!(got, home());
    }

    #[cfg(unix)]
    #[test]
    fn an_unlistable_directory_falls_back_to_home() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join("phantombot-launch-cwd-noperm");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        let got = launch_working_dir_with(|| Some(dir.clone()), home);
        // root ignores the mode bits, so only assert when the probe actually
        // fails for this user.
        let unlistable = std::fs::read_dir(&dir).is_err();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        if unlistable {
            assert_eq!(got, home());
        } else {
            assert_eq!(got, dir);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_read_only_directory_without_the_search_bit_falls_back_to_home() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join("phantombot-launch-cwd-0400");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o400)).unwrap();
        // `read_dir` still succeeds on a 0400 directory (read bit is set); the
        // probe also needs search permission to resolve `.` inside it, which
        // only a privileged user has here.
        let listable = std::fs::read_dir(&dir).is_ok() && std::fs::metadata(dir.join(".")).is_ok();
        let got = launch_working_dir_with(|| Some(dir.clone()), home);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        if listable {
            // root ignores the mode bits: the probe keeps the directory.
            assert_eq!(got, dir);
        } else {
            // mode 0400: readable but not searchable, TS accessSync(R_OK|X_OK)
            // throws and launchCwd falls back to homedir().
            assert_eq!(got, home());
        }
    }

    #[test]
    fn the_live_probe_returns_a_listable_directory() {
        let got = launch_working_dir();
        assert!(std::fs::read_dir(&got).is_ok(), "{got:?}");
    }
}

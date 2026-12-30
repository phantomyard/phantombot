//! The `phantombot` and `phantomyard-ai` commands of an app that no installer
//! set up: a Mac app is dragged into place and an AppImage is one file, so the
//! app links both into `~/.local/bin` itself when it starts. (Windows and the
//! .deb do it during the install: src-tauri/windows/hooks.nsh and
//! src-tauri/linux/postinst.sh.)
//!
//! Never in the way of a phantombot that is already here: a live file under
//! either name stays as it is, and so does one anywhere else on this PC.

use std::{
    fs,
    io::{self, Write},
    os::unix::fs::symlink,
    path::{Path, PathBuf},
};

use super::scan;
use crate::migrate::alias::TARGET_NAME;

const PHANTOMBOT: &str = "phantombot";

/// The program the commands start: the AppImage file itself, never the folder
/// it is mounted on while it runs, or the Mac app where the user put it. `None`
/// for a Mac app still on its disk image or in quarantine.
pub fn program(appimage: Option<&str>, exe: &Path) -> Option<PathBuf> {
    if let Some(file) = appimage.filter(|file| !file.is_empty()) {
        return Some(file.into());
    }
    let at = exe.to_string_lossy();
    (!at.starts_with("/Volumes/") && !at.contains("/AppTranslocation/")).then(|| exe.into())
}

/// Link the commands to `program`; a link left behind by an app that has moved
/// is made again. Returns the names it (re)made.
pub fn ensure(
    program: &Path,
    home: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> io::Result<Vec<&'static str>> {
    let bin = home.join(".local").join("bin");
    let ours = fs::canonicalize(program)?;
    let is_ours = |path: &Path| fs::canonicalize(path).is_ok_and(|real| real == ours);
    let mut made = Vec::new();
    for name in [TARGET_NAME, PHANTOMBOT] {
        let link = bin.join(name);
        let elsewhere = || {
            scan::phantombot_candidates(env, false, home)
                .iter()
                .any(|path| path.exists() && !is_ours(path))
        };
        if link.exists() || (name == PHANTOMBOT && elsewhere()) {
            continue;
        }
        fs::create_dir_all(&bin)?;
        if link.is_symlink() {
            fs::remove_file(&link)?;
        }
        symlink(program, &link)?;
        made.push(name);
    }
    if !made.is_empty() {
        put_on_path(home, env)?;
    }
    Ok(made)
}

/// A new terminal finds `~/.local/bin`: the line install.sh adds, unless a
/// shell file already names that folder.
pub(super) fn put_on_path(home: &Path, env: &dyn Fn(&str) -> Option<String>) -> io::Result<()> {
    const FILES: [&str; 6] = [
        ".zshrc",
        ".zprofile",
        ".zshenv",
        ".bashrc",
        ".bash_profile",
        ".profile",
    ];
    let shell = env("SHELL").unwrap_or_default();
    let mine = if shell.ends_with("/zsh") {
        &FILES[..3]
    } else {
        &FILES[3..]
    };
    let named = |file: &&str| {
        fs::read_to_string(home.join(file)).is_ok_and(|text| text.contains(".local/bin"))
    };
    if mine.iter().any(named) {
        return Ok(());
    }
    // A Mac terminal opens a login shell, which for bash skips .bashrc.
    let file = match mine[0] {
        ".bashrc" if cfg!(target_os = "macos") => ".bash_profile",
        file => file,
    };
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(home.join(file))?;
    file.write_all(b"\n# added by Phantomyard Desktop\nexport PATH=\"$HOME/.local/bin:$PATH\"\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A home folder with the app in it, and what `ensure` answers there.
    /// `PATH` holds one folder of its own, so this PC's real phantombot in
    /// /usr/local/bin is the only thing outside it that could be seen.
    fn home() -> (tempfile::TempDir, PathBuf) {
        let home = tempfile::tempdir().unwrap();
        let app = home.path().join("Phantomyard.AppImage");
        fs::write(&app, "app").unwrap();
        (home, app)
    }

    fn run(home: &Path, app: &Path, shell: &str) -> Vec<&'static str> {
        let path = home.join("tools").display().to_string();
        let env = |name: &str| match name {
            "PATH" => Some(path.clone()),
            "SHELL" => Some(shell.to_owned()),
            _ => None,
        };
        ensure(app, home, &env).unwrap()
    }

    #[test]
    fn a_fresh_pc_gets_both_commands_once() {
        let (home, app) = home();
        let home = home.path();
        assert_eq!(run(home, &app, "/bin/zsh"), [TARGET_NAME, PHANTOMBOT]);
        let link = home.join(".local/bin/phantombot");
        assert_eq!(fs::read_link(&link).unwrap(), app);
        let zshrc = fs::read_to_string(home.join(".zshrc")).unwrap();
        assert!(zshrc.contains(".local/bin"));
        assert!(run(home, &app, "/bin/zsh").is_empty());
        assert_eq!(fs::read_to_string(home.join(".zshrc")).unwrap(), zshrc);

        // The app moved: both follow it, and PATH is not added twice.
        let moved = home.join("Moved.AppImage");
        fs::rename(&app, &moved).unwrap();
        assert_eq!(run(home, &moved, "/bin/zsh").len(), 2);
        assert_eq!(fs::read_link(&link).unwrap(), moved);
        assert_eq!(fs::read_to_string(home.join(".zshrc")).unwrap(), zshrc);
    }

    #[test]
    fn a_phantombot_already_here_keeps_its_name() {
        for at in [".local/bin", "tools"] {
            let (home, app) = home();
            let home = home.path();
            let other = home.join(at).join("phantombot");
            fs::create_dir_all(other.parent().unwrap()).unwrap();
            fs::write(&other, "theirs").unwrap();
            assert_eq!(run(home, &app, "/bin/bash"), [TARGET_NAME], "{at}");
            assert_eq!(fs::read_to_string(&other).unwrap(), "theirs");
            assert!(!other.is_symlink());
        }
    }

    #[test]
    fn a_shell_that_knows_the_folder_is_left_alone() {
        let (home, app) = home();
        let home = home.path();
        let profile = "PATH=\"$HOME/.local/bin:$PATH\"\n";
        fs::write(home.join(".profile"), profile).unwrap();
        run(home, &app, "/bin/bash");
        assert_eq!(fs::read_to_string(home.join(".profile")).unwrap(), profile);
        assert!(!home.join(".bashrc").exists());
        assert!(!home.join(".bash_profile").exists());
    }

    #[test]
    fn only_a_program_that_stays_put_is_linked() {
        let mac = Path::new("/Applications/Phantomyard Desktop.app/Contents/MacOS/phantomyard-ai");
        assert_eq!(program(None, mac).as_deref(), Some(mac));
        assert_eq!(
            program(
                Some("/home/x/P.AppImage"),
                Path::new("/tmp/.mount_P/usr/bin/phantomyard-ai")
            ),
            Some("/home/x/P.AppImage".into())
        );
        for exe in [
            "/Volumes/Phantomyard/P.app/Contents/MacOS/phantomyard-ai",
            "/private/var/folders/x/AppTranslocation/y/d/P.app/Contents/MacOS/phantomyard-ai",
        ] {
            assert_eq!(program(None, Path::new(exe)), None);
        }
    }
}

//! The permanent `phantombot` alias of `phantomyard-ai` (S-last, app/PLAN.md).
//!
//! `phantombot` becomes a permanent alias of `phantomyard-ai` so existing
//! scripts, tasks, prompts and muscle memory keep working; it is never
//! removed. On Linux and macOS it is a symlink beside the binary; on Windows,
//! where creating a symlink needs admin rights, a hard link to the console
//! launcher `phantomyard-ai.com`, beside it in the folder the installer puts on
//! PATH (`<install dir>\bin\phantombot.com`) — so `phantombot` is a console
//! program cmd and PowerShell wait on, like `phantomyard-ai` itself. Every
//! install and update calls [`ensure_alias`]: it creates the alias when it is
//! missing and repairs it when it dangles. A different program that happens to
//! sit at the alias path is never overwritten ([`AliasError::Conflict`]); the
//! migration removes an old `phantombot` only after the switch to the new
//! binary is proven.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The binary the alias points at.
pub const TARGET_NAME: &str = "phantomyard-ai";

/// The alias's file name: `phantombot`, or `phantombot.com` on Windows — a
/// console program, so cmd and PowerShell wait for it and keep its exit code.
pub const ALIAS_NAME: &str = if cfg!(windows) {
    "phantombot.com"
} else {
    "phantombot"
};

/// The Windows console launcher the `phantombot.com` alias hard-links to.
#[cfg(windows)]
const LAUNCHER_NAME: &str = "phantomyard-ai.com";

/// The folder the installer puts the launcher in and adds to PATH.
#[cfg(windows)]
const BIN_DIR: &str = "bin";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AliasState {
    /// The alias did not exist and now points at the binary.
    Created,
    /// The alias already pointed at the binary.
    Present,
    /// A dangling alias was replaced.
    Repaired,
}

#[derive(Debug)]
pub enum AliasError {
    /// A different file sits at the alias path. It is left untouched.
    Conflict(PathBuf),
    Io(PathBuf, io::Error),
}

impl std::fmt::Display for AliasError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AliasError::Conflict(path) => {
                write!(
                    f,
                    "a different file is at the alias path {}",
                    path.display()
                )
            }
            AliasError::Io(path, err) => write!(f, "{}: {err}", path.display()),
        }
    }
}

impl std::error::Error for AliasError {}

/// Whether `target` is the alias target (`phantomyard-ai`, `.exe` allowed) —
/// the only binary `ensure_alias` is called for.
pub fn is_alias_target(target: &Path) -> bool {
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let stem = name.strip_suffix(".exe").unwrap_or(&name);
    stem == TARGET_NAME
}

fn io_err(path: &Path, err: io::Error) -> AliasError {
    AliasError::Io(path.to_path_buf(), err)
}

/// The alias path for the binary at `target`: beside it, named [`ALIAS_NAME`].
#[cfg(unix)]
pub fn alias_path(target: &Path) -> PathBuf {
    let dir = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    dir.join(ALIAS_NAME)
}

/// The alias path for the binary at `target`: beside the Windows console
/// launcher in the PATH folder (`<install dir>\bin\phantombot.com`).
#[cfg(windows)]
pub fn alias_path(target: &Path) -> PathBuf {
    launcher_for(target).with_file_name(ALIAS_NAME)
}

/// The Windows console launcher for the app at `target`: `target` itself when
/// it already is the launcher, else `<target's folder>\bin\phantomyard-ai.com`
/// (the installed layout: `<install dir>\phantomyard-ai.exe` with the launcher
/// in `<install dir>\bin`).
#[cfg(windows)]
fn launcher_for(target: &Path) -> PathBuf {
    if target
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case(LAUNCHER_NAME))
    {
        return target.to_path_buf();
    }
    let dir = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    dir.join(BIN_DIR).join(LAUNCHER_NAME)
}

/// The Windows console launcher the `phantombot.com` alias is a hard link to
/// for the binary at `target`: `<install dir>\bin\phantomyard-ai.com`. The
/// first-run hook installs it there when the legacy update delivered only the
/// `.exe` (item 15 point 4).
#[cfg(windows)]
pub fn console_launcher_path(target: &Path) -> PathBuf {
    launcher_for(target)
}

/// Ensure the `phantombot` alias beside `target` points at `target`.
///
/// The alias is never deleted: a dangling symlink is replaced atomically, and
/// anything that resolves to a live file that is not the binary — a regular
/// file, a hard link to something else, a symlink to another program — is
/// reported as [`AliasError::Conflict`] rather than overwritten.
#[cfg(unix)]
pub fn ensure_alias(target: &Path) -> Result<AliasState, AliasError> {
    use std::os::unix::fs::symlink;
    let alias = alias_path(target);
    let want = target
        .file_name()
        .map(Path::new)
        .ok_or_else(|| AliasError::Conflict(target.to_path_buf()))?;
    match fs::symlink_metadata(&alias) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            symlink(want, &alias).map_err(|e| io_err(&alias, e))?;
            Ok(AliasState::Created)
        }
        Err(e) => Err(io_err(&alias, e)),
        Ok(meta) if meta.file_type().is_symlink() => {
            let current = fs::read_link(&alias).map_err(|e| io_err(&alias, e))?;
            if points_at(&alias, &current, want, target) {
                Ok(AliasState::Present)
            } else if fs::metadata(&alias).is_ok() {
                // The link resolves to a file that is not our binary: another
                // live program (an old install may be packaged as a symlink).
                // Only a dangling link is ours to repair.
                Err(AliasError::Conflict(alias))
            } else {
                replace_symlink(&alias, want)?;
                Ok(AliasState::Repaired)
            }
        }
        // A hard link to the binary already is the alias; anything else is
        // somebody's program.
        Ok(meta) if same_unix_file(&meta, target) => Ok(AliasState::Present),
        Ok(_) => Err(AliasError::Conflict(alias)),
    }
}

#[cfg(unix)]
fn same_unix_file(meta: &fs::Metadata, target: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match fs::metadata(target) {
        Ok(t) => meta.dev() == t.dev() && meta.ino() == t.ino(),
        Err(_) => false,
    }
}

/// Whether the alias for `target` exists AND is ours: on unix a symlink or
/// hard link that resolves to `target` itself; on Windows a hard link to the
/// console launcher `launcher_for(target)` (so `canonicalize` is no use there —
/// the alias's own path is what it resolves to).
#[cfg(unix)]
pub fn is_alias_of(target: &Path) -> bool {
    let alias = alias_path(target);
    match fs::symlink_metadata(&alias) {
        Ok(meta) if meta.file_type().is_symlink() => {
            match (fs::canonicalize(&alias), fs::canonicalize(target)) {
                (Ok(a), Ok(t)) => a == t,
                _ => false,
            }
        }
        Ok(meta) => same_unix_file(&meta, target),
        Err(_) => false,
    }
}

/// Whether the alias for `target` exists AND is ours: a hard link to the
/// Windows console launcher (`<install dir>\bin\phantombot.com` ←
/// `<install dir>\bin\phantomyard-ai.com`).
#[cfg(windows)]
pub fn is_alias_of(target: &Path) -> bool {
    let alias = alias_path(target);
    same_windows_file(&alias, &launcher_for(target))
}

/// Whether the symlink at `alias` (read as `current`) ends at `target`.
#[cfg(unix)]
fn points_at(alias: &Path, current: &Path, want: &Path, target: &Path) -> bool {
    if current == want {
        return true;
    }
    // An absolute or `../` link to the same binary is just as good.
    match (fs::canonicalize(alias), fs::canonicalize(target)) {
        (Ok(a), Ok(t)) => a == t,
        _ => false,
    }
}

/// Replace the symlink at `alias` with one pointing at `want`, atomically: a
/// reader sees the old link or the new one, never a missing alias.
#[cfg(unix)]
fn replace_symlink(alias: &Path, want: &Path) -> Result<(), AliasError> {
    use std::os::unix::fs::symlink;
    let dir = alias.parent().unwrap_or_else(|| Path::new("."));
    let tmp = dir.join(format!(".{ALIAS_NAME}.{}.tmp", std::process::id()));
    let _ = fs::remove_file(&tmp);
    symlink(want, &tmp).map_err(|e| io_err(&tmp, e))?;
    match fs::rename(&tmp, alias) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(io_err(alias, e))
        }
    }
}

/// Ensure the `phantombot.com` console program beside the Windows launcher is
/// a hard link to that launcher (`phantomyard-ai.com`).
///
/// Windows needs no admin rights for a hard link, so that is the alias. It
/// sits beside the launcher in the folder the installer puts on PATH, and
/// shares the launcher's console subsystem: cmd and PowerShell wait for it,
/// pipes and exit codes work, and it finds the app one folder up.
#[cfg(windows)]
pub fn ensure_alias(target: &Path) -> Result<AliasState, AliasError> {
    let launcher = launcher_for(target);
    let alias = launcher.with_file_name(ALIAS_NAME);
    match fs::symlink_metadata(&alias) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::hard_link(&launcher, &alias).map_err(|e| io_err(&alias, e))?;
            Ok(AliasState::Created)
        }
        Err(e) => Err(io_err(&alias, e)),
        Ok(_) if same_windows_file(&alias, &launcher) => Ok(AliasState::Present),
        Ok(_) => Err(AliasError::Conflict(alias)),
    }
}

/// Re-point the Windows console hard links at `target` after a self-update
/// swapped the binary in. A hard link does not follow the rename-aside swap:
/// the launcher (`bin\phantomyard-ai.com`) and the alias (`bin\phantombot.com`)
/// still link the OLD file, now `old_binary` (`phantomyard-ai.exe.old`), so
/// [`ensure_alias`] would see them equal to each other and report
/// [`AliasState::Present`] while `phantombot` still runs the old build.
///
/// Only links that are hard links of `old_binary` are replaced; a launcher
/// from another program (a desktop install's console launcher) is left
/// untouched and reported as [`AliasError::Conflict`].
#[cfg(windows)]
pub fn relink_after_swap(target: &Path, old_binary: &Path) -> Result<AliasState, AliasError> {
    let launcher = launcher_for(target);
    let mut relaunched = false;
    match fs::symlink_metadata(&launcher) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = launcher.parent() {
                fs::create_dir_all(parent).map_err(|e| io_err(&launcher, e))?;
            }
            fs::hard_link(target, &launcher).map_err(|e| io_err(&launcher, e))?;
            relaunched = true;
        }
        Err(e) => return Err(io_err(&launcher, e)),
        Ok(_) if same_windows_file(&launcher, target) => {}
        Ok(_) if same_windows_file(&launcher, old_binary) => {
            replace_hard_link(&launcher, target)?;
            relaunched = true;
        }
        Ok(_) => return Err(AliasError::Conflict(launcher)),
    }
    let alias = launcher.with_file_name(ALIAS_NAME);
    match fs::symlink_metadata(&alias) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::hard_link(&launcher, &alias).map_err(|e| io_err(&alias, e))?;
            Ok(AliasState::Created)
        }
        Err(e) => Err(io_err(&alias, e)),
        Ok(_) if same_windows_file(&alias, &launcher) => Ok(if relaunched {
            AliasState::Repaired
        } else {
            AliasState::Present
        }),
        Ok(_) if same_windows_file(&alias, old_binary) => {
            replace_hard_link(&alias, &launcher)?;
            Ok(AliasState::Repaired)
        }
        Ok(_) => Err(AliasError::Conflict(alias)),
    }
}

/// Replace the hard link at `dest` with a fresh link to `source`. A running
/// image cannot be deleted on Windows but can be renamed aside (the same
/// rule the binary swap relies on): move the stale link out of the way, link
/// the new file in, then tidy the aside name when it is free.
#[cfg(windows)]
fn replace_hard_link(dest: &Path, source: &Path) -> Result<(), AliasError> {
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut aside = dest.with_file_name(format!("{name}.old"));
    let _ = fs::remove_file(&aside);
    // Still there: a terminal session from before an earlier update runs from
    // it. Take a unique name, like the binary swap does. Failing here would
    // leave the link on a build that no later update recognises as its own.
    if fs::symlink_metadata(&aside).is_ok() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        aside = dest.with_file_name(format!("{name}.{stamp}.old"));
    }
    fs::rename(dest, &aside).map_err(|e| io_err(dest, e))?;
    if let Err(e) = fs::hard_link(source, dest) {
        // Put the old link back: the alias never goes missing.
        let _ = fs::rename(&aside, dest);
        return Err(io_err(dest, e));
    }
    remove_asides(dest, &name);
    Ok(())
}

/// Best effort: remove every `<name>.old` / `<name>.<stamp>.old` beside `dest`
/// that no running process holds any more.
#[cfg(windows)]
fn remove_asides(dest: &Path, name: &str) {
    let Some(entries) = dest.parent().and_then(|dir| fs::read_dir(dir).ok()) else {
        return;
    };
    let prefix = format!("{name}.");
    for entry in entries.flatten() {
        let file = entry.file_name().to_string_lossy().into_owned();
        if file.starts_with(&prefix) && file.ends_with(".old") {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(windows)]
fn same_windows_file(alias: &Path, target: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    let (Ok(a), Ok(t)) = (fs::metadata(alias), fs::metadata(target)) else {
        return false;
    };
    // Hard links to one file share every field (std has no file identity on
    // Windows yet — windows_by_handle is still unstable): the 100ns creation
    // time, the write time and the size together identify the file.
    a.file_attributes() == t.file_attributes()
        && a.creation_time() == t.creation_time()
        && a.last_write_time() == t.last_write_time()
        && a.file_size() == t.file_size()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn binary_in(dir: &Path) -> PathBuf {
        let target = dir.join(TARGET_NAME);
        fs::write(&target, b"binary").unwrap();
        target
    }

    #[cfg(unix)]
    #[test]
    fn alias_path_sits_beside_the_binary() {
        assert_eq!(
            alias_path(Path::new("/opt/phantomyard/phantomyard-ai")),
            Path::new("/opt/phantomyard").join(ALIAS_NAME)
        );
        assert_eq!(
            alias_path(Path::new("phantomyard-ai")),
            Path::new(".").join(ALIAS_NAME)
        );
    }

    #[cfg(unix)]
    #[test]
    fn creates_the_alias_as_a_relative_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let target = binary_in(dir.path());
        assert_eq!(ensure_alias(&target).unwrap(), AliasState::Created);
        let alias = alias_path(&target);
        assert_eq!(fs::read_link(&alias).unwrap(), Path::new(TARGET_NAME));
        // A second call neither recreates nor repoints it.
        assert_eq!(ensure_alias(&target).unwrap(), AliasState::Present);
        assert_eq!(fs::read_link(&alias).unwrap(), Path::new(TARGET_NAME));
    }

    #[cfg(unix)]
    #[test]
    fn repairs_a_dangling_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let target = binary_in(dir.path());
        let alias = alias_path(&target);
        std::os::unix::fs::symlink("something-else", &alias).unwrap();
        assert_eq!(ensure_alias(&target).unwrap(), AliasState::Repaired);
        assert_eq!(fs::read_link(&alias).unwrap(), Path::new(TARGET_NAME));
    }

    #[cfg(unix)]
    #[test]
    fn a_live_symlink_to_another_program_is_a_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let target = binary_in(dir.path());
        let alias = alias_path(&target);
        let other = dir.path().join("old-phantombot");
        fs::write(&other, b"old install").unwrap();
        std::os::unix::fs::symlink("old-phantombot", &alias).unwrap();
        assert!(matches!(
            ensure_alias(&target),
            Err(AliasError::Conflict(path)) if path == alias
        ));
        // The other program keeps its link and its file.
        assert_eq!(fs::read_link(&alias).unwrap(), Path::new("old-phantombot"));
        assert_eq!(fs::read(&other).unwrap(), b"old install");
    }

    #[cfg(unix)]
    #[test]
    fn keeps_an_absolute_symlink_to_the_same_binary() {
        let dir = tempfile::tempdir().unwrap();
        let target = binary_in(dir.path());
        let alias = alias_path(&target);
        std::os::unix::fs::symlink(&target, &alias).unwrap();
        assert_eq!(ensure_alias(&target).unwrap(), AliasState::Present);
        assert_eq!(fs::read_link(&alias).unwrap(), target);
    }

    #[cfg(unix)]
    #[test]
    fn is_alias_of_only_accepts_our_alias() {
        let dir = tempfile::tempdir().unwrap();
        let target = binary_in(dir.path());
        let alias = alias_path(&target);
        assert!(!is_alias_of(&target));
        ensure_alias(&target).unwrap();
        assert!(is_alias_of(&target));
        // A foreign program at the alias path is not ours, so unwind must
        // leave it alone.
        fs::remove_file(&alias).unwrap();
        fs::write(&alias, b"someone else's phantombot").unwrap();
        assert!(!is_alias_of(&target));
    }

    #[cfg(unix)]
    #[test]
    fn a_hard_link_to_the_binary_is_already_the_alias() {
        let dir = tempfile::tempdir().unwrap();
        let target = binary_in(dir.path());
        let alias = alias_path(&target);
        fs::hard_link(&target, &alias).unwrap();
        assert_eq!(ensure_alias(&target).unwrap(), AliasState::Present);
    }

    #[cfg(unix)]
    #[test]
    fn never_overwrites_a_different_program() {
        let dir = tempfile::tempdir().unwrap();
        let target = binary_in(dir.path());
        let alias = alias_path(&target);
        fs::write(&alias, b"someone else's phantombot").unwrap();
        assert!(matches!(
            ensure_alias(&target),
            Err(AliasError::Conflict(path)) if path == alias
        ));
        assert_eq!(fs::read(&alias).unwrap(), b"someone else's phantombot");
        assert_eq!(fs::read(&target).unwrap(), b"binary");
    }

    /// The installed Windows layout: the app one folder up from the PATH
    /// folder, and the console launcher alone inside it.
    #[cfg(windows)]
    fn installed_layout(dir: &Path) -> (PathBuf, PathBuf) {
        let app = dir.join("phantomyard-ai.exe");
        fs::write(&app, b"app").unwrap();
        let bin = dir.join(BIN_DIR);
        fs::create_dir_all(&bin).unwrap();
        let launcher = bin.join(LAUNCHER_NAME);
        fs::write(&launcher, b"launcher").unwrap();
        (app, launcher)
    }

    #[cfg(windows)]
    #[test]
    fn alias_path_sits_beside_the_launcher() {
        let dir = tempfile::tempdir().unwrap();
        let (app, launcher) = installed_layout(dir.path());
        let wanted = dir.path().join(BIN_DIR).join(ALIAS_NAME);
        assert_eq!(alias_path(&app), wanted);
        assert_eq!(alias_path(&launcher), wanted);
    }

    #[cfg(windows)]
    #[test]
    fn windows_hard_links_the_launcher_and_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let (app, launcher) = installed_layout(dir.path());
        let alias = alias_path(&app);
        assert_eq!(ensure_alias(&app).unwrap(), AliasState::Created);
        // On PATH beside the launcher, sharing the launcher's file: a console
        // program cmd and PowerShell wait on.
        assert_eq!(alias.parent().unwrap(), dir.path().join(BIN_DIR).as_path());
        assert!(same_windows_file(&alias, &launcher));
        assert_eq!(ensure_alias(&app).unwrap(), AliasState::Present);
        assert_eq!(ensure_alias(&launcher).unwrap(), AliasState::Present);
        fs::remove_file(&alias).unwrap();
        fs::write(&alias, b"someone else's phantombot").unwrap();
        assert!(matches!(
            ensure_alias(&app),
            Err(AliasError::Conflict(path)) if path == alias
        ));
    }

    /// An installed app after one update: the new binary at `target`, the old
    /// one renamed aside, and both console links still on the old one.
    #[cfg(windows)]
    fn windows_swapped_install(dir: &Path) -> (PathBuf, PathBuf) {
        let target = dir.join("phantomyard-ai.exe");
        fs::write(&target, b"v1").unwrap();
        fs::create_dir_all(dir.join(BIN_DIR)).unwrap();
        fs::hard_link(&target, launcher_for(&target)).unwrap();
        assert_eq!(ensure_alias(&target).unwrap(), AliasState::Created);
        (target.clone(), windows_swap(&target, b"v2 build"))
    }

    #[cfg(windows)]
    fn windows_swap(target: &Path, new: &[u8]) -> PathBuf {
        let old = target.with_file_name(format!("{}.old", new.len()));
        fs::rename(target, &old).unwrap();
        fs::write(target, new).unwrap();
        old
    }

    #[cfg(windows)]
    #[test]
    fn windows_relink_after_swap_moves_both_console_links_to_the_new_binary() {
        let dir = tempfile::tempdir().unwrap();
        let (target, old) = windows_swapped_install(dir.path());
        assert_eq!(
            relink_after_swap(&target, &old).unwrap(),
            AliasState::Repaired
        );
        assert_eq!(fs::read(launcher_for(&target)).unwrap(), b"v2 build");
        assert_eq!(fs::read(alias_path(&target)).unwrap(), b"v2 build");
        assert_eq!(
            relink_after_swap(&target, &old).unwrap(),
            AliasState::Present
        );
        assert_eq!(fs::read_dir(dir.path().join(BIN_DIR)).unwrap().count(), 2);
    }

    #[cfg(windows)]
    #[test]
    fn windows_relink_after_swap_survives_an_aside_that_is_still_in_use() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (target, old) = windows_swapped_install(dir.path());
        // A session from an earlier build still holds the aside name.
        let aside = alias_path(&target).with_file_name("phantombot.com.old");
        fs::write(&aside, b"v0").unwrap();
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&aside)
            .unwrap();
        assert_eq!(
            relink_after_swap(&target, &old).unwrap(),
            AliasState::Repaired
        );
        assert_eq!(fs::read(alias_path(&target)).unwrap(), b"v2 build");
        drop(held);
        // The next update follows on, and tidies what the session left.
        let old = windows_swap(&target, b"v3 newer build");
        assert_eq!(
            relink_after_swap(&target, &old).unwrap(),
            AliasState::Repaired
        );
        assert_eq!(fs::read(alias_path(&target)).unwrap(), b"v3 newer build");
        assert_eq!(fs::read_dir(dir.path().join(BIN_DIR)).unwrap().count(), 2);
    }

    #[cfg(windows)]
    #[test]
    fn windows_relink_after_swap_leaves_another_programs_launcher_alone() {
        let dir = tempfile::tempdir().unwrap();
        let (target, old) = windows_swapped_install(dir.path());
        let launcher = launcher_for(&target);
        fs::remove_file(&launcher).unwrap();
        fs::write(&launcher, b"desktop launcher").unwrap();
        assert!(matches!(
            relink_after_swap(&target, &old),
            Err(AliasError::Conflict(path)) if path == launcher
        ));
        assert_eq!(fs::read(&launcher).unwrap(), b"desktop launcher");
    }
}

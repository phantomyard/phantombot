//! The permanent `phantombot` alias of `phantomyard-ai` (S-last, app/PLAN.md).
//!
//! `phantombot` becomes a permanent alias of `phantomyard-ai` so existing
//! scripts, tasks, prompts and muscle memory keep working; it is never
//! removed. On Linux and macOS it is a symlink beside the binary; on Windows,
//! where creating a symlink needs admin rights, a hard link. Every install and
//! update calls [`ensure_alias`]: it creates the alias when it is missing and
//! repairs it when it points somewhere else. A different program that happens
//! to sit at the alias path is never overwritten ([`AliasError::Conflict`]);
//! the migration removes an old `phantombot` only after the switch to the new
//! binary is proven.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The binary the alias points at.
pub const TARGET_NAME: &str = "phantomyard-ai";

/// The alias's file name: `phantombot`, or `phantombot.exe` on Windows.
pub const ALIAS_NAME: &str = if cfg!(windows) {
    "phantombot.exe"
} else {
    "phantombot"
};

#[derive(Debug, PartialEq, Eq)]
pub enum AliasState {
    /// The alias did not exist and now points at the binary.
    Created,
    /// The alias already pointed at the binary.
    Present,
    /// The alias pointed elsewhere and was replaced.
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

fn io_err(path: &Path, err: io::Error) -> AliasError {
    AliasError::Io(path.to_path_buf(), err)
}

/// The alias path for the binary at `target`: beside it, named [`ALIAS_NAME`].
pub fn alias_path(target: &Path) -> PathBuf {
    let dir = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    dir.join(ALIAS_NAME)
}

/// Ensure the `phantombot` alias beside `target` points at `target`.
///
/// The alias is never deleted: a wrong symlink is replaced atomically, and a
/// regular file that is a different program is reported as
/// [`AliasError::Conflict`] rather than overwritten.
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

/// Ensure the `phantombot.exe` hard link beside `target` points at `target`.
///
/// Windows needs no admin rights for a hard link, so that is the alias.
#[cfg(windows)]
pub fn ensure_alias(target: &Path) -> Result<AliasState, AliasError> {
    let alias = alias_path(target);
    match fs::symlink_metadata(&alias) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::hard_link(target, &alias).map_err(|e| io_err(&alias, e))?;
            Ok(AliasState::Created)
        }
        Err(e) => Err(io_err(&alias, e)),
        Ok(_) if same_windows_file(&alias, target) => Ok(AliasState::Present),
        Ok(_) => Err(AliasError::Conflict(alias)),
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

    fn binary_in(dir: &Path) -> PathBuf {
        let target = dir.join(TARGET_NAME);
        fs::write(&target, b"binary").unwrap();
        target
    }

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
    fn repairs_a_symlink_pointing_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let target = binary_in(dir.path());
        let alias = alias_path(&target);
        std::os::unix::fs::symlink("something-else", &alias).unwrap();
        assert_eq!(ensure_alias(&target).unwrap(), AliasState::Repaired);
        assert_eq!(fs::read_link(&alias).unwrap(), Path::new(TARGET_NAME));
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

    #[cfg(windows)]
    #[test]
    fn windows_hard_links_and_repairs() {
        let dir = tempfile::tempdir().unwrap();
        let target = binary_in(dir.path());
        assert_eq!(ensure_alias(&target).unwrap(), AliasState::Created);
        assert_eq!(ensure_alias(&target).unwrap(), AliasState::Present);
        let alias = alias_path(&target);
        fs::remove_file(&alias).unwrap();
        fs::write(&alias, b"someone else's phantombot").unwrap();
        assert!(matches!(
            ensure_alias(&target),
            Err(AliasError::Conflict(path)) if path == alias
        ));
    }
}

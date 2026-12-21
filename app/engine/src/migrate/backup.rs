//! Backup, verification and restore of the program files the migration
//! replaces (S-last b, app/PLAN.md).
//!
//! Every file the migration moves out of the way is first copied into
//! `<data home>/phantombot/backups/migrate-<stamp>/`, hashed, and the copy is
//! hashed again before anything else touches the install dir. The manifest
//! records the source path, size, SHA-256 and time so a restore is possible
//! even after the original is gone, and so a later run can tell a real backup
//! from a half-written one.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use serde_json::json;
use sha2::{Digest, Sha256};

use super::detect::Roots;

pub const BACKUPS_DIR_NAME: &str = "backups";
pub const MANIFEST_NAME: &str = "manifest.json";

/// `<data home>/phantombot/backups` — next to the memory database's own
/// `backups/` folder, one level up.
pub fn migrate_backups_root(roots: &Roots) -> PathBuf {
    roots.app_data_dir().join(BACKUPS_DIR_NAME)
}

/// A program file copied into the migration backups folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramBackup {
    /// `.../backups/migrate-<stamp>[-n]`
    pub dir: PathBuf,
    /// The copy inside `dir`.
    pub program_path: PathBuf,
    /// Where the program was before the migration.
    pub source_path: PathBuf,
    /// The program's own file name (`phantombot`, `phantombot.exe`, ...).
    pub file_name: String,
    pub bytes: u64,
    pub sha256: String,
    /// ISO-8601 UTC time the backup was written.
    pub created: String,
}

#[derive(Debug)]
pub enum BackupError {
    /// The source is not a regular file (missing, a directory, a symlink).
    NotRegularFile(PathBuf),
    /// The backup folder could not be created or written.
    Io(PathBuf, io::Error),
    /// The copy does not hash to the source's SHA-256.
    DigestMismatch { expected: String, found: String },
}

impl std::fmt::Display for BackupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BackupError::NotRegularFile(p) => {
                write!(f, "{} is not a regular file", p.display())
            }
            BackupError::Io(p, e) => write!(f, "{}: {e}", p.display()),
            BackupError::DigestMismatch { expected, found } => write!(
                f,
                "backup copy does not match the source (expected sha256 {expected}, got {found})"
            ),
        }
    }
}

impl std::error::Error for BackupError {}

fn io_err(path: &Path, err: io::Error) -> BackupError {
    BackupError::Io(path.to_path_buf(), err)
}

/// SHA-256 of a file, lowercase hex.
pub fn sha256_file(path: &Path) -> Result<String, BackupError> {
    let mut file = File::open(path).map_err(|e| io_err(path, e))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|e| io_err(path, e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

fn fresh_backup_dir(backups_root: &Path, stamp: &str) -> Result<PathBuf, BackupError> {
    fs::create_dir_all(backups_root).map_err(|e| io_err(backups_root, e))?;
    let base = format!("migrate-{stamp}");
    for n in 1..1000 {
        let name = if n == 1 {
            base.clone()
        } else {
            format!("{base}-{n}")
        };
        let dir = backups_root.join(name);
        match fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(io_err(&dir, e)),
        }
    }
    Err(io_err(
        backups_root,
        io::Error::new(io::ErrorKind::AlreadyExists, "no free backup folder name"),
    ))
}

/// Copy `source` (a regular program file) into a new folder under
/// `backups_root` named `migrate-<stamp>`, hash both, and write the manifest.
/// The source is left in place; the caller decides when to retire it.
pub fn backup_program(
    source: &Path,
    backups_root: &Path,
    stamp: &str,
    created_iso: &str,
) -> Result<ProgramBackup, BackupError> {
    let meta = fs::symlink_metadata(source).map_err(|e| io_err(source, e))?;
    if !meta.file_type().is_file() {
        return Err(BackupError::NotRegularFile(source.to_path_buf()));
    }
    let file_name = source
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| BackupError::NotRegularFile(source.to_path_buf()))?;

    let dir = fresh_backup_dir(backups_root, stamp)?;
    let program_path = dir.join(&file_name);
    let source_hash = sha256_file(source)?;
    fs::copy(source, &program_path).map_err(|e| io_err(&program_path, e))?;
    let copy_hash = sha256_file(&program_path)?;
    if copy_hash != source_hash {
        return Err(BackupError::DigestMismatch {
            expected: source_hash,
            found: copy_hash,
        });
    }

    let bytes = fs::metadata(&program_path)
        .map_err(|e| io_err(&program_path, e))?
        .len();
    let record = ProgramBackup {
        dir: dir.clone(),
        program_path,
        source_path: source.to_path_buf(),
        file_name,
        bytes,
        sha256: source_hash,
        created: created_iso.to_string(),
    };
    write_manifest(&record)?;
    Ok(record)
}

fn write_manifest(record: &ProgramBackup) -> Result<(), BackupError> {
    let manifest = record.dir.join(MANIFEST_NAME);
    let body = json!({
        "kind": "program",
        "source": record.source_path.to_string_lossy(),
        "file": record.file_name,
        "bytes": record.bytes,
        "sha256": record.sha256,
        "created": record.created,
    });
    let text = serde_json::to_string_pretty(&body).unwrap_or_default() + "\n";
    let tmp = record.dir.join(format!("{MANIFEST_NAME}.tmp"));
    {
        let mut f = File::create(&tmp).map_err(|e| io_err(&tmp, e))?;
        f.write_all(text.as_bytes()).map_err(|e| io_err(&tmp, e))?;
        f.sync_all().map_err(|e| io_err(&tmp, e))?;
    }
    fs::rename(&tmp, &manifest).map_err(|e| io_err(&manifest, e))
}

/// Prove a backup copy still exists and still hashes to its recorded digest.
pub fn verify_program_backup(record: &ProgramBackup) -> Result<(), BackupError> {
    let meta =
        fs::symlink_metadata(&record.program_path).map_err(|e| io_err(&record.program_path, e))?;
    if !meta.file_type().is_file() {
        return Err(BackupError::NotRegularFile(record.program_path.clone()));
    }
    if meta.len() != record.bytes {
        return Err(BackupError::DigestMismatch {
            expected: record.sha256.clone(),
            found: format!("{} bytes (recorded {} bytes)", meta.len(), record.bytes),
        });
    }
    let found = sha256_file(&record.program_path)?;
    if found != record.sha256 {
        return Err(BackupError::DigestMismatch {
            expected: record.sha256.clone(),
            found,
        });
    }
    Ok(())
}

/// Put the backed-up program back at its original path, atomically: the copy
/// is written beside the destination and renamed over it.
pub fn restore_program_backup(record: &ProgramBackup) -> Result<(), BackupError> {
    verify_program_backup(record)?;
    if let Some(parent) = record.source_path.parent() {
        fs::create_dir_all(parent).map_err(|e| io_err(parent, e))?;
    }
    let tmp = record
        .source_path
        .with_extension(format!("{}.migrate-restore", std::process::id()));
    fs::copy(&record.program_path, &tmp).map_err(|e| io_err(&tmp, e))?;
    if let Ok(perm) = fs::metadata(&record.program_path).map(|m| m.permissions()) {
        let _ = fs::set_permissions(&tmp, perm);
    }
    fs::rename(&tmp, &record.source_path).map_err(|e| io_err(&record.source_path, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_home(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "phm-backup-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn backup_copies_hashes_and_writes_a_manifest() {
        let home = temp_home("copy");
        let src = home.join("phantombot");
        fs::write(&src, b"old program bytes").unwrap();
        let root = migrate_backups_root(&Roots::under(&home));

        let rec =
            backup_program(&src, &root, "20261221T220000Z", "2026-12-21T22:00:00.000Z").unwrap();
        assert!(rec.program_path.is_file());
        assert!(src.is_file(), "source is left in place");
        assert_eq!(rec.bytes, 17);
        assert_eq!(rec.sha256, sha256_file(&src).unwrap());
        let manifest = fs::read_to_string(rec.dir.join(MANIFEST_NAME)).unwrap();
        assert!(manifest.contains("\"kind\": \"program\""));
        assert!(manifest.contains(&rec.sha256));
        verify_program_backup(&rec).unwrap();
        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn a_second_backup_with_the_same_stamp_gets_its_own_folder() {
        let home = temp_home("stamp");
        let src = home.join("phantombot");
        fs::write(&src, b"one").unwrap();
        let root = migrate_backups_root(&Roots::under(&home));
        let a =
            backup_program(&src, &root, "20261221T220000Z", "2026-12-21T22:00:00.000Z").unwrap();
        let b =
            backup_program(&src, &root, "20261221T220000Z", "2026-12-21T22:00:00.000Z").unwrap();
        assert_ne!(a.dir, b.dir);
        assert!(b.dir.ends_with("migrate-20261221T220000Z-2"));
        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn a_symlink_or_missing_source_is_refused() {
        let home = temp_home("notfile");
        let root = migrate_backups_root(&Roots::under(&home));
        let missing = home.join("nope");
        let err = backup_program(&missing, &root, "s", "t").unwrap_err();
        assert!(matches!(err, BackupError::Io(_, _)));
        #[cfg(unix)]
        {
            let target = home.join("real");
            fs::write(&target, b"x").unwrap();
            let link = home.join("phantombot");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            let err = backup_program(&link, &root, "s", "t").unwrap_err();
            assert!(matches!(err, BackupError::NotRegularFile(_)));
        }
        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn a_corrupted_backup_fails_verification() {
        let home = temp_home("corrupt");
        let src = home.join("phantombot");
        fs::write(&src, b"old program bytes").unwrap();
        let root = migrate_backups_root(&Roots::under(&home));
        let rec =
            backup_program(&src, &root, "20261221T220000Z", "2026-12-21T22:00:00.000Z").unwrap();
        // Same length, different bytes: caught by the digest, not the size.
        fs::write(&rec.program_path, b"OLD PROGRAM BYTES").unwrap();
        assert!(matches!(
            verify_program_backup(&rec),
            Err(BackupError::DigestMismatch { .. })
        ));
        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn restore_puts_the_program_back() {
        let home = temp_home("restore");
        let src = home.join("bin").join("phantombot");
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        fs::write(&src, b"old program bytes").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&src, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let root = migrate_backups_root(&Roots::under(&home));
        let rec =
            backup_program(&src, &root, "20261221T220000Z", "2026-12-21T22:00:00.000Z").unwrap();
        fs::remove_file(&src).unwrap();
        restore_program_backup(&rec).unwrap();
        assert_eq!(fs::read(&src).unwrap(), b"old program bytes");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&src).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755, "the program keeps its executable bit");
        }
        fs::remove_dir_all(&home).ok();
    }
}

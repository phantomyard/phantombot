//! The program half of `phantombot migrate` (S-last b, app/PLAN.md): back the
//! old program up, create the permanent `phantombot` alias, prove the alias
//! runs the new binary, and unwind to the old install on ANY failure.
//!
//! Order (each step proven before the next one touches the install dir):
//!
//!   1. detect the install (read-only, `migrate::detect`)
//!   2. back the old program up and hash the copy (`migrate::backup`)
//!   3. move the old program out of the install dir (into its backup folder
//!      when the filesystem allows, else remove after the verified copy)
//!   4. create the `phantombot` alias beside the new binary (`migrate::alias`)
//!   5. verify the alias resolves to the new binary, and — when asked to
//!      probe — that running it prints a version
//!
//! A failure at step 4 or 5 removes the alias and puts the old program back,
//! so the host is left exactly as it was. The backup folder is kept either
//! way; nothing here removes it.
//!
//! The PhantomChat Electron profile is NOT touched by this module: its
//! removal waits for the hand-over proof the Electron update writes.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::alias::{alias_path, ensure_alias, is_alias_of, AliasError, AliasState};
use super::backup::{
    backup_program, migrate_backups_root, restore_program_backup, verify_program_backup,
    BackupError, ProgramBackup,
};
use super::detect::{detect, Inventory, OldProgram, Roots};

/// What the program migration did, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Nothing to do, with the reason.
    NoOp(String),
    /// The old program was copied into the backups folder (`backup_dir`,
    /// `sha256`).
    BackedUp { backup_dir: PathBuf, sha256: String },
    /// The old program was taken out of the install dir.
    Retired { path: PathBuf },
    /// The `phantombot` alias now points at the new binary.
    AliasEnsured { state: AliasState },
    /// The alias was checked: it resolves to `resolved`, and when probed
    /// `--version` printed `version`.
    Verified {
        resolved: PathBuf,
        version: Option<String>,
    },
}

/// A failed program migration. With the exception of `NewBinaryMissing` and
/// `ForeignLink` (refused before anything changed) the old install has been
/// put back when this is returned.
#[derive(Debug)]
pub enum MigrateError {
    /// `phantomyard-ai` is not installed: nothing can be switched to.
    NewBinaryMissing(PathBuf),
    /// A symlink at the `phantombot` path points at another live program.
    /// Never overwritten.
    ForeignLink(PathBuf),
    Backup(BackupError),
    Io(PathBuf, io::Error),
    Alias(AliasError),
    /// The alias does not resolve to the new binary.
    AliasMismatch {
        resolved: PathBuf,
        expected: PathBuf,
    },
    /// Running `phantombot --version` through the alias failed.
    ProbeFailed {
        detail: String,
    },
    /// The old program could not be put back after a failure (the backup is
    /// named so the user can restore it by hand).
    UnwindFailed {
        cause: Box<MigrateError>,
        backup_dir: PathBuf,
        detail: String,
    },
}

impl std::fmt::Display for MigrateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MigrateError::NewBinaryMissing(p) => {
                write!(f, "phantomyard-ai is not installed at {}", p.display())
            }
            MigrateError::ForeignLink(p) => {
                write!(
                    f,
                    "phantombot is a symlink to another program ({})",
                    p.display()
                )
            }
            MigrateError::Backup(e) => write!(f, "backup failed: {e}"),
            MigrateError::Io(p, e) => write!(f, "{}: {e}", p.display()),
            MigrateError::Alias(e) => write!(f, "alias failed: {e}"),
            MigrateError::AliasMismatch { resolved, expected } => write!(
                f,
                "phantombot resolves to {} instead of {}",
                resolved.display(),
                expected.display()
            ),
            MigrateError::ProbeFailed { detail } => {
                write!(f, "phantombot --version failed: {detail}")
            }
            MigrateError::UnwindFailed {
                cause,
                backup_dir,
                detail,
            } => write!(
                f,
                "{cause}; restoring the old program ALSO failed ({detail}) — the backup is at {}",
                backup_dir.display()
            ),
        }
    }
}

impl std::error::Error for MigrateError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MigrateOptions {
    /// Run `phantombot --version` through the new alias as the final proof.
    pub probe: bool,
}

impl Default for MigrateOptions {
    fn default() -> Self {
        Self { probe: true }
    }
}

/// A completed (or refused) program migration.
#[derive(Debug)]
pub struct MigrateReport {
    pub inventory: Inventory,
    pub steps: Vec<Step>,
}

fn canonical_or_self(p: &Path) -> PathBuf {
    fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// Run the program migration for `roots`. `stamp`/`created` name the backup
/// folder and its manifest; production passes the clock, tests a fixed value.
pub fn migrate_program(
    roots: &Roots,
    opts: MigrateOptions,
    stamp: &str,
    created: &str,
) -> Result<MigrateReport, MigrateError> {
    let inventory = detect(roots);
    let mut steps = Vec::new();
    let new_binary = roots.new_binary_path();

    match &inventory.old_program {
        OldProgram::IsAlias => {
            steps.push(Step::NoOp("phantombot is already the alias".to_string()));
            Ok(MigrateReport { inventory, steps })
        }
        OldProgram::ForeignLink(target) => Err(MigrateError::ForeignLink(target.clone())),
        OldProgram::Missing => {
            // Nothing old to retire, but the permanent alias is the
            // migration's job too. Without the new binary there is nothing
            // to point it at.
            if !new_binary.is_file() {
                steps.push(Step::NoOp(
                    "no old phantombot and phantomyard-ai is not installed".to_string(),
                ));
                return Ok(MigrateReport { inventory, steps });
            }
            let state = ensure_alias(&new_binary).map_err(MigrateError::Alias)?;
            steps.push(Step::AliasEnsured { state });
            verify_alias(&new_binary, opts.probe, &mut steps)?;
            Ok(MigrateReport { inventory, steps })
        }
        OldProgram::Program(old_path) => {
            if !new_binary.is_file() {
                return Err(MigrateError::NewBinaryMissing(new_binary));
            }
            let old_path = old_path.clone();
            let backup = backup_program(&old_path, &migrate_backups_root(roots), stamp, created)
                .map_err(MigrateError::Backup)?;
            verify_program_backup(&backup).map_err(MigrateError::Backup)?;
            steps.push(Step::BackedUp {
                backup_dir: backup.dir.clone(),
                sha256: backup.sha256.clone(),
            });

            retire_old_program(&old_path, &backup)?;
            steps.push(Step::Retired {
                path: old_path.clone(),
            });

            // From here on any failure has to put the old install back. Only
            // an alias this run made (created, or repaired from a dangling
            // link) is removed again — one that was already ours stays.
            let mut alias_created = false;
            let outcome = (|| -> Result<(), MigrateError> {
                let state = ensure_alias(&new_binary).map_err(MigrateError::Alias)?;
                if state != AliasState::Present {
                    alias_created = true;
                }
                steps.push(Step::AliasEnsured { state });
                verify_alias(&new_binary, opts.probe, &mut steps)?;
                Ok(())
            })();

            if let Err(cause) = outcome {
                return Err(unwind(&backup, &new_binary, alias_created, cause));
            }
            Ok(MigrateReport { inventory, steps })
        }
    }
}

/// Take the old program out of the install dir. Prefers an atomic rename into
/// its backup folder (same filesystem), else removes it — the backup copy is
/// already verified in both cases.
fn retire_old_program(old_path: &Path, backup: &ProgramBackup) -> Result<(), MigrateError> {
    let moved_path = backup.dir.join(&backup.file_name);
    match fs::rename(old_path, &moved_path) {
        Ok(()) => {
            // The renamed file IS the backup record now.
            let moved = ProgramBackup {
                program_path: moved_path.clone(),
                ..backup.clone()
            };
            if verify_program_backup(&moved).is_err() {
                // Put it back; a damaged backup must never replace the program.
                let _ = fs::rename(&moved_path, old_path);
                return Err(MigrateError::Backup(BackupError::DigestMismatch {
                    expected: backup.sha256.clone(),
                    found: "moved backup failed verification".to_string(),
                }));
            }
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
            // Different filesystem: the verified copy already exists in the
            // backups folder, so removing the original is safe.
            fs::remove_file(old_path).map_err(|err| MigrateError::Io(old_path.to_path_buf(), err))
        }
        Err(e) => Err(MigrateError::Io(old_path.to_path_buf(), e)),
    }
}

/// Check the alias resolves to `new_binary`, then (optionally) run it.
fn verify_alias(
    new_binary: &Path,
    probe: bool,
    steps: &mut Vec<Step>,
) -> Result<Option<String>, MigrateError> {
    let link = alias_path(new_binary);
    // On unix the alias is a symlink that has to resolve to the binary. On
    // Windows it is a hard link to the console launcher, so its canonical path
    // is the alias itself — the identity check (not a path compare) is what
    // can pass there.
    if !is_alias_of(new_binary) {
        return Err(MigrateError::AliasMismatch {
            resolved: canonical_or_self(&link),
            expected: canonical_or_self(new_binary),
        });
    }
    let resolved = canonical_or_self(&link);
    let version = if probe {
        let out = Command::new(&link).arg("--version").output().map_err(|e| {
            MigrateError::ProbeFailed {
                detail: format!("{}: {e}", link.display()),
            }
        })?;
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !out.status.success() || stdout.is_empty() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(MigrateError::ProbeFailed {
                detail: format!(
                    "exit {:?}, stdout {:?}, stderr {:?}",
                    out.status.code(),
                    stdout,
                    stderr
                ),
            });
        }
        Some(stdout)
    } else {
        None
    };
    steps.push(Step::Verified {
        resolved,
        version: version.clone(),
    });
    Ok(version)
}

/// Put the old install back after a failed switch: remove the alias WE made
/// (only when it is ours — a foreign program that made `ensure_alias` refuse,
/// or an alias that was already in place, is left alone) and restore the
/// backed-up program.
fn unwind(
    backup: &ProgramBackup,
    new_binary: &Path,
    alias_created: bool,
    cause: MigrateError,
) -> MigrateError {
    if alias_created && is_alias_of(new_binary) {
        let _ = fs::remove_file(alias_path(new_binary));
    }
    match restore_program_backup(backup) {
        Ok(()) => cause,
        Err(e) => MigrateError::UnwindFailed {
            cause: Box::new(cause),
            backup_dir: backup.dir.clone(),
            detail: e.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_home(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "phm-migrate-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_bin(path: &Path, body: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    const STAMP: &str = "20261221T220000Z";
    const CREATED: &str = "2026-12-21T22:00:00.000Z";

    #[test]
    fn fresh_host_without_new_binary_is_a_noop() {
        let home = temp_home("fresh");
        let roots = Roots::under(&home);
        let rep = migrate_program(&roots, MigrateOptions { probe: false }, STAMP, CREATED).unwrap();
        assert!(matches!(&rep.steps[0], Step::NoOp(_)));
        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn old_program_is_backed_up_retired_and_aliased() {
        let home = temp_home("old");
        let roots = Roots::under(&home);
        write_bin(&roots.old_binary_path(), "OLD-PROGRAM");
        write_bin(&roots.new_binary_path(), "NEW-PROGRAM");
        let rep = migrate_program(&roots, MigrateOptions { probe: false }, STAMP, CREATED).unwrap();
        let backed = rep
            .steps
            .iter()
            .find_map(|s| match s {
                Step::BackedUp { backup_dir, sha256 } => Some((backup_dir.clone(), sha256.clone())),
                _ => None,
            })
            .expect("backed up");
        assert!(backed.0.join("phantombot").is_file());
        assert!(backed.0.join("manifest.json").is_file());
        assert!(rep.steps.iter().any(|s| matches!(s, Step::Retired { .. })));
        assert!(rep.steps.iter().any(|s| matches!(
            s,
            Step::AliasEnsured {
                state: AliasState::Created
            }
        )));
        let link = roots.old_binary_path();
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            fs::canonicalize(&link).unwrap(),
            fs::canonicalize(roots.new_binary_path()).unwrap()
        );
        // A second run is a no-op: the alias is already ours.
        let again =
            migrate_program(&roots, MigrateOptions { probe: false }, "S2", CREATED).unwrap();
        assert!(matches!(&again.steps[0], Step::NoOp(_)));
        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn old_program_is_never_touched_when_the_new_binary_is_missing() {
        let home = temp_home("nonew");
        let roots = Roots::under(&home);
        write_bin(&roots.old_binary_path(), "OLD-PROGRAM");
        let err =
            migrate_program(&roots, MigrateOptions { probe: false }, STAMP, CREATED).unwrap_err();
        assert!(matches!(err, MigrateError::NewBinaryMissing(_)));
        assert_eq!(
            fs::read_to_string(roots.old_binary_path()).unwrap(),
            "OLD-PROGRAM"
        );
        assert!(!migrate_backups_root(&roots).exists());
        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn a_foreign_symlink_is_refused_without_a_backup() {
        let home = temp_home("foreign");
        let roots = Roots::under(&home);
        write_bin(&roots.new_binary_path(), "NEW");
        let other = home.join("other-program");
        write_bin(&other, "OTHER");
        #[cfg(unix)]
        {
            fs::create_dir_all(&roots.old_install_dir).unwrap();
            std::os::unix::fs::symlink(&other, roots.old_binary_path()).unwrap();
            let err = migrate_program(&roots, MigrateOptions { probe: false }, STAMP, CREATED)
                .unwrap_err();
            assert!(matches!(err, MigrateError::ForeignLink(_)));
            assert_eq!(
                fs::canonicalize(roots.old_binary_path()).unwrap(),
                fs::canonicalize(&other).unwrap()
            );
            assert!(!migrate_backups_root(&roots).exists());
        }
        fs::remove_dir_all(&home).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_failing_probe_puts_the_old_program_back() {
        let home = temp_home("probe");
        let roots = Roots::under(&home);
        write_bin(&roots.old_binary_path(), "OLD-PROGRAM");
        // A new binary that exits non-zero on --version.
        write_bin(
            &roots.new_binary_path(),
            "#!/bin/sh\necho nope >&2\nexit 3\n",
        );
        let err =
            migrate_program(&roots, MigrateOptions { probe: true }, STAMP, CREATED).unwrap_err();
        assert!(matches!(err, MigrateError::ProbeFailed { .. }), "{err}");
        // Old install restored, alias gone, backup kept.
        assert_eq!(
            fs::read_to_string(roots.old_binary_path()).unwrap(),
            "OLD-PROGRAM"
        );
        assert!(fs::symlink_metadata(roots.old_binary_path())
            .unwrap()
            .file_type()
            .is_file());
        let bb = migrate_backups_root(&roots).join(format!("migrate-{STAMP}"));
        assert!(bb.join("manifest.json").is_file());
        fs::remove_dir_all(&home).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_passing_probe_records_the_version() {
        let home = temp_home("okprobe");
        let roots = Roots::under(&home);
        write_bin(&roots.old_binary_path(), "OLD-PROGRAM");
        write_bin(
            &roots.new_binary_path(),
            "#!/bin/sh\necho phantomyard-ai 1.2.3\n",
        );
        let rep = migrate_program(&roots, MigrateOptions { probe: true }, STAMP, CREATED).unwrap();
        let verified = rep
            .steps
            .iter()
            .find_map(|s| match s {
                Step::Verified { version, .. } => Some(version.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(verified.as_deref(), Some("phantomyard-ai 1.2.3"));
        fs::remove_dir_all(&home).ok();
    }

    /// The installed Windows layout: the old program in its own folder and the
    /// app in a different one. On unix the same split is exercised by giving
    /// the two binaries different dirs — the alias sits beside the NEW binary,
    /// never beside the old program.
    #[test]
    fn separate_old_and_app_install_dirs_migrate_cleanly() {
        let home = temp_home("split");
        let mut roots = Roots::under(&home);
        roots.old_install_dir = home.join("Programs").join("phantombot");
        roots.app_install_dir = home.join("Phantomyard Desktop");
        write_bin(&roots.old_binary_path(), "OLD-PROGRAM");
        write_bin(&roots.new_binary_path(), "NEW-PROGRAM");
        let rep = migrate_program(&roots, MigrateOptions { probe: false }, STAMP, CREATED).unwrap();
        // The old program is gone from its own dir (retired into the backup).
        assert!(fs::symlink_metadata(roots.old_binary_path()).is_err());
        assert!(rep.steps.iter().any(|s| matches!(s, Step::Retired { .. })));
        #[cfg(unix)]
        {
            let alias = alias_path(&roots.new_binary_path());
            assert_eq!(alias, roots.app_install_dir.join("phantombot"));
            assert_eq!(
                fs::canonicalize(&alias).unwrap(),
                fs::canonicalize(roots.new_binary_path()).unwrap()
            );
        }
        fs::remove_dir_all(&home).ok();
    }

    /// A foreign program sitting at the alias path makes `ensure_alias` refuse;
    /// unwind must leave it — and its target — alone, and put the old program
    /// back. (On Windows that is the foreign `<app dir>\bin\phantombot.com`;
    /// on unix the same shape is a live symlink at the alias path.)
    #[cfg(unix)]
    #[test]
    fn unwind_never_deletes_a_foreign_program_at_the_alias_path() {
        let home = temp_home("foreignalias");
        let mut roots = Roots::under(&home);
        roots.old_install_dir = home.join("Programs").join("phantombot");
        roots.app_install_dir = home.join("Phantomyard Desktop");
        write_bin(&roots.old_binary_path(), "OLD-PROGRAM");
        write_bin(&roots.new_binary_path(), "NEW-PROGRAM");
        let other = home.join("other-program");
        write_bin(&other, "OTHER");
        let alias = alias_path(&roots.new_binary_path());
        fs::create_dir_all(alias.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&other, &alias).unwrap();

        let err =
            migrate_program(&roots, MigrateOptions { probe: false }, STAMP, CREATED).unwrap_err();
        assert!(
            matches!(err, MigrateError::Alias(AliasError::Conflict(_))),
            "{err}"
        );
        // The foreign program and its link are untouched.
        assert_eq!(
            fs::canonicalize(&alias).unwrap(),
            fs::canonicalize(&other).unwrap()
        );
        assert_eq!(fs::read_to_string(&other).unwrap(), "OTHER");
        // And the old install is back exactly as it was.
        assert_eq!(
            fs::read_to_string(roots.old_binary_path()).unwrap(),
            "OLD-PROGRAM"
        );
        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn missing_alias_with_new_binary_is_created() {
        let home = temp_home("aliasonly");
        let roots = Roots::under(&home);
        write_bin(&roots.new_binary_path(), "NEW");
        let rep = migrate_program(&roots, MigrateOptions { probe: false }, STAMP, CREATED).unwrap();
        assert!(rep.steps.iter().any(|s| matches!(
            s,
            Step::AliasEnsured {
                state: AliasState::Created
            }
        )));
        #[cfg(unix)]
        assert!(
            fs::canonicalize(roots.old_binary_path()).unwrap()
                == fs::canonicalize(roots.new_binary_path()).unwrap()
        );
        fs::remove_dir_all(&home).ok();
    }
}

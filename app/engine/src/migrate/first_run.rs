//! First run of the Rust binary under the legacy `phantombot` name (item 15,
//! R9 row of app/PLAN.md).
//!
//! A Preview host on the last TypeScript release runs its TypeScript
//! `phantombot update`, which swaps the Rust payload in at the `phantombot`
//! path and leaves no `phantomyard-ai` beside it. The R9 row: "its first run
//! goes through S-last's migrate". So the first time this binary runs under
//! the `phantombot` name with no `phantomyard-ai` beside it, it:
//!
//!   1. installs itself as `phantomyard-ai` in the same folder,
//!   2. runs `migrate_program` only — the program migration (back up and
//!      retire the old `phantombot`, create and prove the permanent
//!      `phantombot` alias). Never the PhantomChat hand-over: that one removes
//!      the Electron app, and a host that merely ran `phantombot tick` has not
//!      asked for that. `phantombot migrate` remains the manual full run.
//!
//! The hook is best-effort and never changes the command's exit code or its
//! stdout (scripts parse stdout, e.g. `phantombot --version`): everything it
//! has to say goes to stderr.
//!
//! After a successful migration the hook replaces the process with the
//! installed `phantomyard-ai` under the original argv: retirement renames the
//! running `phantombot` into the backup folder, so on Linux `current_exe()`
//! for the rest of this invocation — and every unit, MCP proxy or tick
//! command rendered from it — would be the backup copy, not the install.
//!
//! Guards:
//!   - a lock file under the state dir ([`LOCK_FILE_NAME`]) keeps two
//!     simultaneous starts (a service and a timer firing together) from
//!     racing the same migration; the loser continues its command untouched;
//!   - a failed attempt writes a marker ([`FAILED_MARKER_NAME`]) and removes
//!     the copy it just placed, so the host is left exactly as it was and
//!     later invocations do not retry the failed migration on every start.
//!     Delete the marker (named in the failure line) to try again.
//!
//! Unix only for now: the Windows layout (old program in
//! `%LOCALAPPDATA%\Programs\phantombot`, app in its own folder, console
//! launcher hard links) is item 15 point 4 and lands on its own.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::backup::{migrate_backups_root, MANIFEST_NAME};
use super::cli::stamp_and_created;
use super::detect::{Roots, NEW_BINARY_NAME};
use super::execute::{migrate_program, MigrateOptions, Step};

/// Lock file (under the state dir) held while a first run migrates.
pub const LOCK_FILE_NAME: &str = "first-run.lock";

/// Marker (under the state dir) written when a first run failed: the hook
/// skips every later invocation while it exists.
pub const FAILED_MARKER_NAME: &str = "first-run.failed";

/// Set across the re-exec, so a process never re-executes itself twice (a
/// failed run whose marker could not be written would otherwise loop).
const REEXEC_GUARD: &str = "PHANTOMBOT_FIRST_RUN_REEXEC";

/// How long a process that started during another process's migration waits
/// for it before it carries on.
const MIGRATION_WAIT: std::time::Duration = std::time::Duration::from_secs(120);

/// Why the hook did nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotRequired {
    /// Not called as `phantombot`, or the running executable is not a shipped
    /// `phantombot` (the desktop app, `phantomyard-ai`, a `bun`/dev run, ...).
    NotTheLegacyName,
    /// The executable already is `phantomyard-ai` (`phantombot` is its alias).
    AlreadyMigrated,
    /// `phantomyard-ai` is already installed beside the executable.
    NewBinaryPresent,
    /// A previous first run failed; its marker is still on disk.
    PreviouslyFailed(String),
    /// Windows: the first-run path there is item 15 point 4.
    UnsupportedPlatform,
}

/// What the hook did.
#[derive(Debug, PartialEq, Eq)]
pub enum FirstRunOutcome {
    NotRequired(NotRequired),
    /// Another process holds the lock and is running the migration.
    Busy,
    /// Installed itself as `phantomyard-ai` and migrated the program.
    Migrated {
        steps: Vec<Step>,
        backup_dir: Option<PathBuf>,
    },
    /// Install or migration failed; the marker was written and the copy this
    /// run placed was removed.
    Failed(String),
}

/// Everything the hook reads from the process, injected so tests never touch
/// the real home or the real executable.
#[derive(Debug, Clone)]
pub struct FirstRunArgs<'a> {
    /// `argv[0]` as the process was invoked.
    pub argv0: &'a str,
    /// The running executable (`current_exe()` in production).
    pub exe: &'a Path,
    /// Filesystem roots (`Roots::from_env()` in production).
    pub roots: &'a Roots,
    pub now: SystemTime,
}

/// Whether `exe` is the legacy `phantombot` program file itself: basename
/// `phantombot` / `phantombot.exe`, and not a cargo build artefact.
fn exe_is_legacy_phantombot(exe: &Path) -> bool {
    let path = exe.to_string_lossy();
    if crate::binary_identity::is_dev_build_artifact(&path) {
        return false;
    }
    let base = exe
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let stem = base.strip_suffix(".exe").unwrap_or(&base);
    stem == "phantombot"
}

/// Whether `exe` already is the new binary (the migration resolved the
/// `phantombot` alias symlink to it).
fn exe_is_new_binary(exe: &Path) -> bool {
    let base = exe
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let stem = base.strip_suffix(".exe").unwrap_or(&base);
    stem == crate::migrate::alias::TARGET_NAME
}

/// The roots with the install folder pinned to the executable's own folder:
/// the migration retires and replaces the `phantombot` that is actually
/// running, whatever folder the host installed it in.
fn install_roots(roots: &Roots, exe: &Path) -> Roots {
    let mut r = roots.clone();
    if let Some(dir) = exe.parent().filter(|p| !p.as_os_str().is_empty()) {
        r.old_install_dir = dir.to_path_buf();
        r.app_install_dir = dir.to_path_buf();
    }
    r
}

/// The marker's failure text, when a failed run is recorded.
fn read_failed_marker(roots: &Roots) -> Option<String> {
    let marker = roots.app_state_dir().join(FAILED_MARKER_NAME);
    let text = std::fs::read_to_string(marker).ok()?;
    let why = text.trim().to_string();
    Some(if why.is_empty() {
        "first run failed earlier".to_string()
    } else {
        why
    })
}

/// The trigger, without touching anything: `Ok` means this run is the first
/// run and should migrate.
fn check_trigger(argv0: &str, exe: &Path, roots: &Roots) -> Result<(), NotRequired> {
    if exe_is_new_binary(exe) {
        return Err(NotRequired::AlreadyMigrated);
    }
    if !crate::call_name::is_phantombot_alias(argv0) || !exe_is_legacy_phantombot(exe) {
        return Err(NotRequired::NotTheLegacyName);
    }
    if roots.new_binary_path().exists() {
        return Err(NotRequired::NewBinaryPresent);
    }
    if let Some(why) = read_failed_marker(roots) {
        return Err(NotRequired::PreviouslyFailed(why));
    }
    Ok(())
}

/// Copy the running executable to `dest`, executable (0755), through a
/// sibling temp file and a rename so a half-copied binary never sits at the
/// `phantomyard-ai` path.
#[cfg(unix)]
fn install_self(exe: &Path, dest: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(
        ".{NEW_BINARY_NAME}.first-run-{}",
        std::process::id()
    ));
    let out = std::fs::copy(exe, &tmp).and_then(|_| {
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
        std::fs::rename(&tmp, dest)
    });
    if out.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    out
}

/// Record the failure and report it.
fn failed(roots: &Roots, error: String) -> FirstRunOutcome {
    let marker = roots.app_state_dir().join(FAILED_MARKER_NAME);
    if let Some(parent) = marker.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&marker, format!("{error}\n"));
    FirstRunOutcome::Failed(error)
}

/// Run the hook. Never panics, never touches stdout.
#[cfg(unix)]
pub fn run_first_run(args: &FirstRunArgs) -> FirstRunOutcome {
    let roots = install_roots(args.roots, args.exe);
    if let Err(why) = check_trigger(args.argv0, args.exe, &roots) {
        return FirstRunOutcome::NotRequired(why);
    }
    let lock_path = args.roots.app_state_dir().join(LOCK_FILE_NAME);
    let _lock = match crate::run_lock::acquire_run_lock(&lock_path) {
        Ok(l) => l,
        Err(_) => return FirstRunOutcome::Busy,
    };
    // Another process may have finished the migration while we waited here.
    if let Err(why) = check_trigger(args.argv0, args.exe, &roots) {
        return FirstRunOutcome::NotRequired(why);
    }

    let new_binary = roots.new_binary_path();
    if let Err(e) = install_self(args.exe, &new_binary) {
        return failed(
            args.roots,
            format!(
                "could not install {} at {}: {e}",
                NEW_BINARY_NAME,
                new_binary.display()
            ),
        );
    }

    let (stamp, created) = stamp_and_created(args.now);
    match migrate_program(&roots, MigrateOptions::default(), &stamp, &created) {
        Ok(report) => {
            let backup_dir = report.steps.iter().find_map(|s| match s {
                Step::BackedUp { backup_dir, .. } => Some(backup_dir.clone()),
                _ => None,
            });
            FirstRunOutcome::Migrated {
                steps: report.steps,
                backup_dir,
            }
        }
        Err(e) => {
            // Leave the host exactly as it was: the copy this run placed goes
            // again (migrate_program's own unwind restored the old program).
            let _ = std::fs::remove_file(&new_binary);
            failed(args.roots, e.to_string())
        }
    }
}

#[cfg(not(unix))]
pub fn run_first_run(_args: &FirstRunArgs) -> FirstRunOutcome {
    FirstRunOutcome::NotRequired(NotRequired::UnsupportedPlatform)
}

/// The one stderr line the hook prints, or `None` when there is nothing to
/// say (not a first run, already done, or another process is doing it).
pub fn outcome_line(args: &FirstRunArgs, outcome: &FirstRunOutcome) -> Option<String> {
    match outcome {
        FirstRunOutcome::NotRequired(_) | FirstRunOutcome::Busy => None,
        FirstRunOutcome::Migrated { steps, backup_dir } => {
            let installed = install_roots(args.roots, args.exe).new_binary_path();
            let mut line = format!(
                "phantombot: first run — installed {} and migrated the phantombot install; phantombot is now the permanent alias\n",
                installed.display()
            );
            if let Some(b) = backup_dir {
                line.push_str(&format!(
                    "phantombot: the old program is backed up at {}\n",
                    b.display()
                ));
            }
            if steps.iter().any(|s| matches!(s, Step::NoOp(_))) {
                line.push_str("phantombot: (migrate reported nothing to do)\n");
            }
            Some(line)
        }
        FirstRunOutcome::Failed(error) => Some(format!(
            "phantombot: first-run migration failed: {error}\nphantombot: continuing as before; delete {} to try again\n",
            args.roots.app_state_dir().join(FAILED_MARKER_NAME).display()
        )),
    }
}

/// What the launch hook asks `run_native` to do with this process.
#[derive(Debug, PartialEq, Eq)]
pub enum LaunchHook {
    /// Carry on in this process.
    Continue,
    /// Print this line to stderr, then carry on.
    Line(String),
    /// Print this line to stderr, then replace this process with the
    /// installed `phantomyard-ai` under the original argv: the migration
    /// renamed the running `phantombot` into the backup folder, so
    /// `current_exe()` for the rest of this invocation would be the backup
    /// copy, not the install.
    Reexec { line: String, installed: PathBuf },
}

/// The hook's decision: run the first run and turn its outcome into what
/// `run_native` does next. `installed` is the `phantomyard-ai` path resolved
/// before the migration, because `current_exe()` moves to the backup copy
/// once the old program is retired.
fn launch_hook(args: &FirstRunArgs, installed: PathBuf) -> LaunchHook {
    let outcome = run_first_run(args);
    if matches!(
        outcome,
        FirstRunOutcome::Busy | FirstRunOutcome::NotRequired(NotRequired::NewBinaryPresent)
    ) {
        wait_for_migration(args.roots, MIGRATION_WAIT);
    }
    let line = outcome_line(args, &outcome);
    match (outcome, line) {
        (FirstRunOutcome::Migrated { .. }, Some(line)) => LaunchHook::Reexec { line, installed },
        (_, Some(line)) => LaunchHook::Line(line),
        (_, None) => LaunchHook::Continue,
    }
}

/// Wait until no migration holds the lock (bounded by `limit`). A lock file
/// that cannot be opened (a read-only home, as in a sandboxed turn) also fails
/// to lock, but nobody holds it: do not wait for that.
fn wait_for_migration(roots: &Roots, limit: std::time::Duration) {
    let lock_path = roots.app_state_dir().join(LOCK_FILE_NAME);
    let openable = || {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .is_ok()
    };
    let until = std::time::Instant::now() + limit;
    while crate::run_lock::acquire_run_lock(&lock_path).is_err()
        && openable()
        && std::time::Instant::now() < until
    {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Where the retired program `exe` was installed, from its backup's
/// manifest; `None` when `exe` is not in the migration's backups folder.
fn retired_from(exe: &Path, roots: &Roots) -> Option<PathBuf> {
    if !exe.starts_with(migrate_backups_root(roots)) {
        return None;
    }
    let manifest = std::fs::read_to_string(exe.parent()?.join(MANIFEST_NAME)).ok()?;
    let manifest: serde_json::Value = serde_json::from_str(&manifest).ok()?;
    Some(PathBuf::from(manifest.get("source")?.as_str()?))
}

/// The hook for a process that already runs from the backups folder. Started
/// there on purpose (`argv0` names it): run it as it is. Otherwise it was
/// started from the install folder and renamed before it read its own path:
/// continue as whatever is installed there now. Never migrate the backup.
fn retired_hook(argv0: &str, exe: &Path, roots: &Roots) -> LaunchHook {
    let on_purpose =
        argv0.contains('/') && std::fs::canonicalize(argv0).ok() == std::fs::canonicalize(exe).ok();
    match retired_from(exe, roots) {
        Some(installed) if !on_purpose => {
            wait_for_migration(roots, MIGRATION_WAIT);
            LaunchHook::Reexec {
                line: String::new(),
                installed,
            }
        }
        _ => LaunchHook::Continue,
    }
}

/// `hook`, corrected for where this process's program file is now: when a
/// migration (ours or another process's, successful or rolled back) moved it,
/// continue as what sits at the install path, whatever the outcome was.
fn follow_the_move(hook: LaunchHook, exe: &Path, exe_now: Option<&Path>) -> LaunchHook {
    if exe_now == Some(exe) {
        return hook;
    }
    let line = match hook {
        LaunchHook::Reexec { .. } => return hook,
        LaunchHook::Line(line) => line,
        LaunchHook::Continue => String::new(),
    };
    LaunchHook::Reexec {
        line,
        installed: exe.to_path_buf(),
    }
}

/// The launch hook `run_native` calls: the process's own argv[0], executable
/// and roots.
pub fn run_on_launch() -> LaunchHook {
    if std::env::var_os(REEXEC_GUARD).is_some() {
        std::env::remove_var(REEXEC_GUARD);
        return LaunchHook::Continue;
    }
    let argv0 = std::env::args_os()
        .next()
        .and_then(|a| a.into_string().ok())
        .unwrap_or_default();
    let Ok(exe) = std::env::current_exe() else {
        return LaunchHook::Continue;
    };
    let roots = Roots::from_env();
    if exe.starts_with(migrate_backups_root(&roots)) {
        return retired_hook(&argv0, &exe, &roots);
    }
    let installed = install_roots(&roots, &exe).new_binary_path();
    let args = FirstRunArgs {
        argv0: &argv0,
        exe: &exe,
        roots: &roots,
        now: SystemTime::now(),
    };
    let hook = launch_hook(&args, installed);
    follow_the_move(hook, &exe, std::env::current_exe().ok().as_deref())
}

/// The command that replaces this process with the installed binary: the
/// installed path as the program, the original argv[0] kept (the legacy
/// `phantombot` name the host invoked), then the original arguments.
#[cfg(unix)]
fn reexec_command(
    installed: &Path,
    argv0: Option<&std::ffi::OsStr>,
    args: &[std::ffi::OsString],
) -> std::process::Command {
    use std::os::unix::process::CommandExt;
    let mut cmd = std::process::Command::new(installed);
    if let Some(a) = argv0 {
        cmd.arg0(a);
    }
    cmd.args(args).env(REEXEC_GUARD, "1");
    cmd
}

/// Replace this process with the installed binary, keeping the original
/// argv. Returns only when the exec failed: the caller prints the error and
/// carries on in this process.
#[cfg(unix)]
pub fn reexec_installed(installed: &Path) -> std::io::Error {
    use std::os::unix::process::CommandExt;
    let mut argv = std::env::args_os();
    let argv0 = argv.next();
    let rest: Vec<std::ffi::OsString> = argv.collect();
    reexec_command(installed, argv0.as_deref(), &rest).exec()
}

/// Windows: the first-run path there is item 15 point 4, so nothing ever
/// asks for the re-exec.
#[cfg(not(unix))]
pub fn reexec_installed(_installed: &Path) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::Unsupported, "re-exec is Unix only")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{Duration, UNIX_EPOCH};

    fn temp_home(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "phm-first-run-{tag}-{}-{}",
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

    fn now() -> SystemTime {
        UNIX_EPOCH + Duration::from_millis(1_797_876_000_000)
    }

    /// A legacy host: the Rust payload sits at `phantombot` (regular file),
    /// no `phantomyard-ai` beside it.
    fn legacy_host(tag: &str) -> (PathBuf, Roots, PathBuf) {
        let home = temp_home(tag);
        let roots = Roots::under(&home);
        let old = roots.old_binary_path();
        // A fake new binary that answers --version like the real one: the
        // hook copies THIS file ("itself") to phantomyard-ai.
        write_bin(&old, "#!/bin/sh\necho 1.1.560\n");
        (home, roots, old)
    }

    fn args<'a>(roots: &'a Roots, exe: &'a Path) -> FirstRunArgs<'a> {
        FirstRunArgs {
            argv0: "/home/x/.local/bin/phantombot",
            exe,
            roots,
            now: now(),
        }
    }

    #[test]
    fn the_trigger_requires_the_legacy_name_and_no_new_binary() {
        let home = temp_home("trigger");
        let roots = Roots::under(&home);
        let exe = roots.old_binary_path();
        write_bin(&exe, "x");

        assert_eq!(check_trigger("phantombot", &exe, &roots), Ok(()));
        assert_eq!(
            check_trigger("/usr/local/bin/PHANTOMBOT", &exe, &roots),
            Ok(())
        );
        // Not called as phantombot.
        assert_eq!(
            check_trigger("phantomyard-ai", &exe, &roots),
            Err(NotRequired::NotTheLegacyName)
        );
        assert_eq!(
            check_trigger("bun", &exe, &roots),
            Err(NotRequired::NotTheLegacyName)
        );
        // Called phantombot but the resolved executable is something else.
        let other = home.join("bun");
        write_bin(&other, "x");
        assert_eq!(
            check_trigger("phantombot", &other, &roots),
            Err(NotRequired::NotTheLegacyName)
        );
        // phantomyard-ai already beside it.
        write_bin(&roots.new_binary_path(), "x");
        assert_eq!(
            check_trigger("phantombot", &exe, &roots),
            Err(NotRequired::NewBinaryPresent)
        );
    }

    #[test]
    fn a_migrated_alias_is_never_a_first_run_again() {
        let home = temp_home("migrated");
        let roots = Roots::under(&home);
        let new_binary = roots.new_binary_path();
        write_bin(&new_binary, "x");
        let alias = roots.old_binary_path();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&new_binary, &alias).unwrap();
        // current_exe() of a run through the alias resolves to phantomyard-ai.
        assert_eq!(
            check_trigger("phantombot", &new_binary, &roots),
            Err(NotRequired::AlreadyMigrated)
        );
        assert_eq!(
            check_trigger("phantomyard-ai", &new_binary, &roots),
            Err(NotRequired::AlreadyMigrated)
        );
    }

    #[test]
    fn a_dev_build_artefact_named_phantombot_never_migrates() {
        let home = temp_home("dev");
        let roots = Roots::under(&home);
        let exe = home.join("target").join("debug").join("phantombot");
        write_bin(&exe, "x");
        assert_eq!(
            check_trigger("phantombot", &exe, &roots),
            Err(NotRequired::NotTheLegacyName)
        );
    }

    #[test]
    fn first_run_installs_itself_and_migrates_the_program_only() {
        let (_home, roots, old) = legacy_host("run");
        let original = fs::read(&old).unwrap();
        // A PhantomChat Electron profile: the first run runs migrate_program
        // ONLY, so this profile must stay even though its hand-over receipt is
        // absent (the full `phantombot migrate` would keep it too, but a
        // proven one would be removed — prove it is never reached).
        let profile = roots.phantomchat_user_data_dir();
        fs::create_dir_all(&profile).unwrap();
        fs::write(profile.join("Preferences"), "{}").unwrap();
        fs::write(profile.join("decision-model.json"), "{}").unwrap();

        let a = args(&roots, &old);
        let outcome = run_first_run(&a);
        assert!(
            matches!(outcome, FirstRunOutcome::Migrated { .. }),
            "{outcome:?}"
        );

        // Installed itself as phantomyard-ai, byte for byte, executable.
        let new_binary = roots.new_binary_path();
        assert_eq!(fs::read(&new_binary).unwrap(), original);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&new_binary).unwrap().permissions().mode() & 0o777,
            0o755
        );

        // `phantombot` is now the alias: a symlink to phantomyard-ai.
        let alias = roots.old_binary_path();
        assert!(fs::symlink_metadata(&alias)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            fs::canonicalize(&alias).unwrap(),
            fs::canonicalize(&new_binary).unwrap()
        );

        // The hand-over step did NOT run: the profile is untouched.
        assert!(profile.is_dir(), "migrate_program only — no hand-over");
        // No failure marker.
        assert!(!roots.app_state_dir().join(FAILED_MARKER_NAME).exists());

        // The outcome line names the install and the backup.
        let line = outcome_line(&a, &outcome).unwrap();
        assert!(line.contains("first run"), "{line}");
        assert!(
            line.contains(new_binary.to_string_lossy().as_ref()),
            "{line}"
        );
        assert!(line.contains("backed up at"), "{line}");

        // A second run through the alias is a no-op.
        let again = run_first_run(&args(&roots, &new_binary));
        assert_eq!(
            again,
            FirstRunOutcome::NotRequired(NotRequired::AlreadyMigrated)
        );
        assert_eq!(outcome_line(&a, &again), None);
    }

    #[test]
    fn a_failed_run_writes_the_marker_leaves_no_copy_and_is_not_retried() {
        let (_home, roots, old) = legacy_host("fail");
        // Make the migration fail: the --version probe runs
        // `phantombot --version` through the alias, and the fake binary
        // exits 1.
        write_bin(&old, "#!/bin/sh\nexit 1\n");

        let a = args(&roots, &old);
        let outcome = run_first_run(&a);
        let FirstRunOutcome::Failed(err) = &outcome else {
            panic!("expected Failed, got {outcome:?}");
        };
        assert!(err.contains("--version"), "{err}");

        // The host is as it was: old program back in place, no phantomyard-ai.
        assert!(!roots.new_binary_path().exists());
        assert_eq!(fs::read_to_string(&old).unwrap(), "#!/bin/sh\nexit 1\n");
        assert!(!fs::symlink_metadata(&old).unwrap().file_type().is_symlink());

        // The marker records the failure and the line names it.
        let marker = roots.app_state_dir().join(FAILED_MARKER_NAME);
        assert!(marker.is_file());
        let line = outcome_line(&a, &outcome).unwrap();
        assert!(line.contains("first-run migration failed"), "{line}");
        assert!(line.contains(marker.to_string_lossy().as_ref()), "{line}");

        // A later invocation does not retry: fix the binary on disk and check
        // it is left alone.
        write_bin(&old, "#!/bin/sh\necho 1.1.560\n");
        let again = run_first_run(&args(&roots, &old));
        assert!(
            matches!(
                again,
                FirstRunOutcome::NotRequired(NotRequired::PreviouslyFailed(_))
            ),
            "{again:?}"
        );
        assert!(!roots.new_binary_path().exists());
        assert_eq!(outcome_line(&a, &again), None);

        // Clearing the marker allows the retry, which now succeeds.
        fs::remove_file(&marker).unwrap();
        let retry = run_first_run(&args(&roots, &old));
        assert!(
            matches!(retry, FirstRunOutcome::Migrated { .. }),
            "{retry:?}"
        );
    }

    #[test]
    fn another_process_holding_the_lock_makes_the_first_run_skip() {
        let (_home, roots, old) = legacy_host("busy");
        let lock_path = roots.app_state_dir().join(LOCK_FILE_NAME);
        let _held = crate::run_lock::acquire_run_lock(&lock_path).unwrap();

        let outcome = run_first_run(&args(&roots, &old));
        assert_eq!(outcome, FirstRunOutcome::Busy);
        // Nothing was installed or changed.
        assert!(!roots.new_binary_path().exists());
        assert_eq!(
            fs::read_to_string(&old).unwrap(),
            "#!/bin/sh\necho 1.1.560\n"
        );
        assert!(!roots.app_state_dir().join(FAILED_MARKER_NAME).exists());

        drop(_held);
        let outcome = run_first_run(&args(&roots, &old));
        assert!(
            matches!(outcome, FirstRunOutcome::Migrated { .. }),
            "{outcome:?}"
        );
    }

    #[test]
    fn a_successful_migration_asks_for_a_reexec_of_the_installed_binary() {
        let (_home, roots, old) = legacy_host("hook");
        let a = args(&roots, &old);
        let installed = roots.new_binary_path();
        let hook = launch_hook(&a, installed.clone());
        let LaunchHook::Reexec { line, installed } = &hook else {
            panic!("expected Reexec, got {hook:?}");
        };
        // The program to run is the copied phantomyard-ai, not the backup.
        assert_eq!(installed, &roots.new_binary_path());
        assert!(line.contains("first run"), "{line}");
        assert!(
            line.contains(roots.new_binary_path().to_string_lossy().as_ref()),
            "{line}"
        );
    }

    /// The child half of `the_reexec_runs_the_installed_binary_as_current_exe`:
    /// no-op unless the parent spawned it with `PHM_FIRST_RUN_REEXEC_TARGET`.
    #[test]
    fn reexec_probe_child() {
        let Some(target) = std::env::var_os("PHM_FIRST_RUN_REEXEC_TARGET") else {
            return;
        };
        let exe = std::env::current_exe().unwrap();
        if exe.as_os_str() == target.as_os_str() {
            // The exec landed on the installed binary.
            println!("PROBE exe={}", exe.display());
            println!(
                "PROBE argv0={}",
                std::env::args().next().unwrap_or_default()
            );
            return;
        }
        let err = reexec_installed(Path::new(&target));
        panic!("exec failed: {err}");
    }

    #[cfg(unix)]
    #[test]
    fn the_reexec_runs_the_installed_binary_as_current_exe() {
        let (_home, roots, old) = legacy_host("reexec");
        let installed = roots.new_binary_path();
        fs::create_dir_all(installed.parent().unwrap()).unwrap();
        // A copy of this test binary stands in for the installed
        // phantomyard-ai so the re-exec'd process runs the probe test and
        // prints the path it resolved to.
        fs::copy(std::env::current_exe().unwrap(), &installed).unwrap();
        use std::os::unix::process::CommandExt;
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .arg0(&old)
            .args(["reexec_probe_child", "--nocapture", "--test-threads=1"])
            .env("PHM_FIRST_RUN_REEXEC_TARGET", &installed)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "{stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            stdout.contains(&format!("PROBE exe={}", installed.display())),
            "{stdout}"
        );
        assert!(
            stdout.contains(&format!("PROBE argv0={}", old.display())),
            "{stdout}"
        );
    }

    #[test]
    fn a_retired_program_continues_as_the_install_and_never_migrates_its_backup() {
        let (_home, roots, old) = legacy_host("retired");
        let FirstRunOutcome::Migrated {
            backup_dir: Some(backup),
            ..
        } = run_first_run(&args(&roots, &old))
        else {
            panic!("expected Migrated");
        };
        let retired = backup.join("phantombot");
        assert_eq!(
            retired_hook("phantombot", &retired, &roots),
            LaunchHook::Reexec {
                line: String::new(),
                installed: old.clone()
            }
        );
        // Run by hand from the backup folder: left alone.
        assert_eq!(
            retired_hook(&retired.to_string_lossy(), &retired, &roots),
            LaunchHook::Continue
        );
        assert!(!backup.join(NEW_BINARY_NAME).exists());
    }

    #[test]
    fn a_moved_program_continues_from_the_install_path_whatever_the_outcome() {
        let exe = Path::new("/h/.local/bin/phantombot");
        let moved = Path::new("/h/backups/migrate-x/phantombot");
        let reexec = |line: &str| LaunchHook::Reexec {
            line: line.to_string(),
            installed: exe.to_path_buf(),
        };
        // Another process migrated it; our own failed run rolled back.
        assert_eq!(
            follow_the_move(LaunchHook::Continue, exe, Some(moved)),
            reexec("")
        );
        assert_eq!(
            follow_the_move(LaunchHook::Line("failed".into()), exe, Some(moved)),
            reexec("failed")
        );
        // Not moved: nothing changes.
        assert_eq!(
            follow_the_move(LaunchHook::Continue, exe, Some(exe)),
            LaunchHook::Continue
        );
    }

    #[test]
    fn waits_for_a_held_lock_but_not_for_one_that_cannot_be_opened() {
        let limit = std::time::Duration::from_millis(600);
        let (_home, roots, _old) = legacy_host("wait");
        let lock_path = roots.app_state_dir().join(LOCK_FILE_NAME);
        let held = crate::run_lock::acquire_run_lock(&lock_path).ok();
        assert!(held.is_some());
        let start = std::time::Instant::now();
        wait_for_migration(&roots, limit);
        assert!(start.elapsed() >= limit);
        drop(held);

        // A folder at the lock path: opening it for writing always fails,
        // also for root, like a read-only home.
        let _ = std::fs::remove_file(&lock_path);
        std::fs::create_dir_all(&lock_path).unwrap();
        let start = std::time::Instant::now();
        wait_for_migration(&roots, limit);
        assert!(start.elapsed() < limit);
    }
}

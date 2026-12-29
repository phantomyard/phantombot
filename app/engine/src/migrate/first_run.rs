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
//! Windows has its own layout (item 15 point 4): the old program lives in
//! its own folder (`%LOCALAPPDATA%\Programs\phantombot`) and the app in
//! `%LOCALAPPDATA%\Phantomyard Desktop`, where the permanent `phantombot`
//! alias is `bin\phantombot.com`, a hard link to the console launcher
//! `bin\phantomyard-ai.com` (migrate::alias). The legacy update delivers only
//! the `.exe`, so the first run installs itself there as `phantomyard-ai.exe`,
//! hard-links the console launcher to it when none is installed (the
//! engine-only build is a console program itself), puts `<app dir>\bin` first
//! on the user PATH (a legacy entry ahead of it would shadow the console
//! launcher, and the hard link kept there below would not follow an update),
//! then migrates and re-execs the installed binary. Because the scheduled
//! tasks, the `/update` relaunch and any process started during the migration
//! all carry the old program's absolute path, the old path is kept alive as a
//! hard link to the installed binary and every served persona's tasks are
//! moved onto the install before the re-exec.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::backup::{migrate_backups_root, MANIFEST_NAME};
use super::cli::stamp_and_created;
use super::detect::{Roots, NEW_BINARY_NAME, OLD_BINARY_NAME};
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
        /// Windows: the user PATH could not be updated, so `phantombot` may
        /// not resolve in a new shell until `<app dir>\bin` is added by hand.
        path_warning: Option<String>,
        /// Windows: the old program path could not be kept alive as a hard
        /// link to the install, or some scheduled tasks could not be pointed
        /// at the installed binary.
        task_warning: Option<String>,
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

/// Whether `exe` already is the new binary, called by its own name or through
/// the `phantombot` alias.
///
/// The alias has to be resolved here: Linux's `current_exe()` returns the
/// symlink's target, but macOS returns the path the process was started with,
/// `.../phantombot`. Unresolved, the migration's own `phantombot --version`
/// proof looked like one more legacy program and waited for the lock its
/// parent held, so every first run on a Mac stalled for [`MIGRATION_WAIT`] and
/// the updater's 60 s signature check timed out and rolled the signing back.
fn exe_is_new_binary(exe: &Path) -> bool {
    if named_new_binary(exe) {
        return true;
    }
    cfg!(unix) && std::fs::canonicalize(exe).is_ok_and(|real| named_new_binary(&real))
}

fn named_new_binary(exe: &Path) -> bool {
    let base = exe
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let stem = base.strip_suffix(".exe").unwrap_or(&base);
    stem == crate::migrate::alias::TARGET_NAME
}

/// The roots with the install folders pinned to the executable: the old
/// program is the running executable's own folder, wherever the host
/// installed it. On unix that is also where the single binary goes
/// (`~/.local/bin`); on Windows the app keeps its own folder
/// (`%LOCALAPPDATA%\Phantomyard Desktop`, with `bin\` for the console
/// launcher and the alias), so `app_install_dir` is left as resolved.
fn install_roots(roots: &Roots, exe: &Path) -> Roots {
    install_roots_for(roots, exe, cfg!(unix))
}

fn install_roots_for(roots: &Roots, exe: &Path, one_folder: bool) -> Roots {
    let mut r = roots.clone();
    if let Some(dir) = exe.parent().filter(|p| !p.as_os_str().is_empty()) {
        r.old_install_dir = dir.to_path_buf();
        if one_folder {
            r.app_install_dir = dir.to_path_buf();
        }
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
    let new_binary = roots.new_binary_path();
    if new_binary.exists()
        && !new_binary.is_symlink()
        && !(cfg!(target_os = "macos") && was_put_back(exe, roots))
    {
        return Err(NotRequired::NewBinaryPresent);
    }
    if let Some(why) = read_failed_marker(roots) {
        return Err(NotRequired::PreviouslyFailed(why));
    }
    Ok(())
}

/// Whether the regular file at `exe` came back after a finished migration had
/// retired the program there and left the alias: a backup manifest names this
/// very path as its source.
///
/// On macOS the 1.1.563 first run did that to every host updated from an older
/// release: the migration finished, but the updater's signature check had timed
/// out and it restored its unsigned copy over the alias (see
/// [`exe_is_new_binary`]). Such a host runs the unsigned copy and keeps the
/// signed `phantomyard-ai` unused beside it, so later updates would leave that
/// one behind. The first run therefore goes again and puts the alias back.
///
/// Asked on macOS only: on Linux a live service's `current_exe()` follows its
/// renamed file into the backups folder, and `/update` would then replace the
/// backup.
fn was_put_back(exe: &Path, roots: &Roots) -> bool {
    std::fs::symlink_metadata(exe).is_ok_and(|m| m.is_file())
        && std::fs::read_dir(migrate_backups_root(roots))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| retired_from(&e.path().join(OLD_BINARY_NAME), roots))
            .any(|source| source == exe)
}

/// The `phantomyard-ai` that was already installed, set aside while a repeated
/// first run replaces it.
struct SetAside {
    at: PathBuf,
    dest: PathBuf,
}

impl SetAside {
    fn restore(self) {
        let _ = std::fs::rename(&self.at, &self.dest);
    }
    fn discard(self) {
        let _ = std::fs::remove_file(&self.at);
    }
}

/// What [`place_binary`] did at the `phantomyard-ai` path.
enum Placed {
    /// Nothing was there: this run's copy goes again when the migration fails.
    New,
    /// An installed one was replaced by this newer program.
    Replaced(SetAside),
    /// The installed one is at least as new as this program (a rolled-back
    /// signing restores the older, unsigned copy), so it stays.
    Kept,
}

impl Placed {
    fn undo(self, dest: &Path) {
        match self {
            Placed::New => {
                let _ = std::fs::remove_file(dest);
            }
            Placed::Replaced(old) => old.restore(),
            Placed::Kept => {}
        }
    }
    fn commit(self) {
        if let Placed::Replaced(old) = self {
            old.discard();
        }
    }
}

/// Put the running program at `dest`, never losing one already there.
fn place_binary(exe: &Path, dest: &Path) -> std::io::Result<Placed> {
    if dest.is_symlink() {
        // The desktop app's command (desktop/command_links.rs), not a program:
        // this folder is about to hold the real one.
        std::fs::remove_file(dest)?;
    }
    if !dest.exists() {
        return install_self(exe, dest).map(|()| Placed::New);
    }
    let written = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified());
    if written(exe)? <= written(dest)? {
        return Ok(Placed::Kept);
    }
    // A hard link, not a rename: `dest` is never missing while the copy runs.
    let at = dest.with_file_name(format!(
        ".{NEW_BINARY_NAME}.before-first-run-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&at);
    std::fs::hard_link(dest, &at)?;
    let aside = SetAside {
        at,
        dest: dest.to_path_buf(),
    };
    match install_self(exe, dest) {
        Ok(()) => Ok(Placed::Replaced(aside)),
        Err(e) => {
            aside.discard();
            Err(e)
        }
    }
}

/// Copy the running executable to `dest`, executable (0755) on unix, through
/// a sibling temp file and a rename so a half-copied binary never sits at the
/// `phantomyard-ai` path. Creates the destination folder (on Windows the app
/// folder need not exist yet).
fn install_self(exe: &Path, dest: &Path) -> std::io::Result<()> {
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
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
        }
        std::fs::rename(&tmp, dest)
    });
    if out.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    out
}

/// Windows: the permanent `phantombot.com` alias is a hard link to the console
/// launcher `<app dir>\bin\phantomyard-ai.com` (migrate::alias), and the
/// legacy update delivers only the `.exe`. The engine-only build is a console
/// program itself, so the launcher is the installed binary under the `.com`
/// name — cmd and PowerShell try `.com` before `.exe` and wait for it. Never
/// overwrites a launcher already there (a desktop install's console launcher
/// is a different program). Returns whether this run created it.
#[cfg(windows)]
fn install_console_launcher(installed: &Path) -> Result<bool, String> {
    let launcher = super::alias::console_launcher_path(installed);
    if std::fs::symlink_metadata(&launcher).is_ok() {
        return Ok(false);
    }
    if let Some(parent) = launcher.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    std::fs::hard_link(installed, &launcher).map_err(|e| format!("{}: {e}", launcher.display()))?;
    Ok(true)
}

/// Windows: keep the old `phantombot.exe` path pointing at the installed
/// binary. The four scheduled tasks were registered with that absolute path
/// (`build_launcher_arguments`), the relaunch scheduled after `/update`
/// captures it, and a process that started during the migration still carries
/// it — so once the old program is retired the path must not disappear. A hard
/// link needs no admin rights. Returns whether the path was created here; an
/// existing file at the path is left alone.
#[cfg(windows)]
fn link_old_program_path(installed: &Path, old: &Path) -> Result<bool, String> {
    if std::fs::symlink_metadata(old).is_ok() {
        return Ok(false);
    }
    if let Some(parent) = old.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    std::fs::hard_link(installed, old).map_err(|e| format!("{}: {e}", old.display()))?;
    Ok(true)
}

/// Unix: `phantombot` is the alias symlink migrate_program just put in place.
#[cfg(not(windows))]
fn link_old_program_path(_installed: &Path, _old: &Path) -> Result<bool, String> {
    Ok(false)
}

/// Windows: move every served persona's scheduled tasks onto the installed
/// binary, after the old path hard link is in place (a password-mode task
/// whose patch call is refused keeps working through that link and is
/// reported in `task_warning`). Returns the task names that failed.
#[cfg(windows)]
fn move_scheduled_tasks(
    roots: &Roots,
    installed: &Path,
    schtasks: &mut dyn crate::services::task_scheduler::SchtasksRunner,
) -> Vec<String> {
    use crate::services::task_scheduler;
    let mut personas: Vec<String> = Vec::new();
    if let Ok(cfg) = crate::config::load(None) {
        personas.extend(crate::maintenance_heal::served_personas(
            &cfg.default_persona,
            cfg.autostart_personas.as_deref().unwrap_or(&[]),
        ));
    }
    personas.extend(task_scheduler::personas_with_tasks_in(
        &roots.app_data_dir(),
    ));
    personas.sort();
    personas.dedup();
    if personas.is_empty() {
        return Vec::new();
    }
    task_scheduler::move_tasks_to_bin_in(
        &roots.app_data_dir(),
        &roots.home,
        &personas,
        &installed.display().to_string(),
        None,
        None,
        None,
        schtasks,
    )
}

#[cfg(not(windows))]
fn move_scheduled_tasks(
    _roots: &Roots,
    _installed: &Path,
    _schtasks: &mut dyn crate::services::task_scheduler::SchtasksRunner,
) -> Vec<String> {
    Vec::new()
}

/// Unix has no console launcher: the alias is a symlink beside the binary.
#[cfg(not(windows))]
fn install_console_launcher(_installed: &Path) -> Result<bool, String> {
    Ok(false)
}

/// Remove the Windows console launcher a failed first run created.
#[cfg(windows)]
fn remove_console_launcher(installed: &Path) {
    let launcher = super::alias::console_launcher_path(installed);
    if std::fs::symlink_metadata(&launcher).is_ok() {
        let _ = std::fs::remove_file(launcher);
    }
}

#[cfg(not(windows))]
fn remove_console_launcher(_installed: &Path) {}

/// Windows: put `<app dir>\bin` — the console launcher and the `phantombot`
/// alias — first on the user PATH, exactly as the desktop installer's NSIS
/// hook does (app/src-tauri/windows/hooks.nsh): read the value unexpanded,
/// drop entries naming the same folder, put the bin folder first, write
/// REG_EXPAND_SZ, and tell Explorer windows the environment changed. The bin
/// folder has to lead: a typed `phantombot` resolving to the legacy hard link
/// would run the old build after an update (a hard link does not follow the
/// swap). Other folders on the PATH, including the old one, are kept — it may
/// be a shared tools folder. Best effort: None when it worked.
#[cfg(windows)]
fn ensure_bin_on_user_path(bin_dir: &Path) -> Option<String> {
    const HEAD: &str = r#"$ErrorActionPreference = 'Stop'
$d = $env:PHANTOMYARD_BIN.TrimEnd('\')
$k = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment')
$v = [string]$k.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
"#;
    const TAIL: &str = r#"$k.SetValue('Path', $out, [Microsoft.Win32.RegistryValueKind]::ExpandString)
try {
  Add-Type -Namespace Phantomyard -Name Native -MemberDefinition '[DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)] public static extern IntPtr SendMessageTimeout(IntPtr hWnd, uint Msg, IntPtr wParam, string lParam, uint fuFlags, uint uTimeout, out IntPtr lpdwResult);'
  $r = [IntPtr]::Zero
  [void][Phantomyard.Native]::SendMessageTimeout([IntPtr]0xffff, 0x001A, [IntPtr]::Zero, 'Environment', 2, 5000, [ref]$r)
} catch {}
"#;
    let script = [HEAD, PATH_REWRITE, TAIL].concat();
    let script_path = std::env::temp_dir().join(format!(
        "phantomyard-first-run-path-{}.ps1",
        std::process::id()
    ));
    let out = std::fs::write(&script_path, script)
        .map_err(|e| format!("{}: {e}", script_path.display()))
        .and_then(|_| {
            let out = std::process::Command::new("powershell")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-File",
                ])
                .arg(&script_path)
                .env("PHANTOMYARD_BIN", bin_dir)
                .output()
                .map_err(|e| e.to_string())?;
            if out.status.success() {
                Ok(())
            } else {
                Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
            }
        });
    let _ = std::fs::remove_file(&script_path);
    out.err()
}

/// The PowerShell that rewrites `$v` (a user PATH value) into `$out`: drop
/// every entry naming `$d` (the bin folder), then put `$d` first. Shared by
/// the script above and its test.
#[cfg(windows)]
const PATH_REWRITE: &str = r#"$p = @($v -split ';' | Where-Object { $_ -and ($_.TrimEnd('\') -ine $d) })
$p = @($d) + $p
$out = $p -join ';'
"#;

/// Unix: the alias sits beside the binary, on the PATH it was installed from.
#[cfg(not(windows))]
fn ensure_bin_on_user_path(_bin_dir: &Path) -> Option<String> {
    None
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

/// The folder the `phantombot` alias lives in: the binary's own folder on
/// unix; the Windows console-launcher folder (`<app dir>\bin`), which the
/// desktop installer puts on PATH.
#[cfg(windows)]
fn alias_dir(installed: &Path) -> PathBuf {
    super::alias::console_launcher_path(installed)
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default()
}

#[cfg(not(windows))]
fn alias_dir(installed: &Path) -> PathBuf {
    installed
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default()
}

/// Run the hook. Never panics, never touches stdout.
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
    let placed = match place_binary(args.exe, &new_binary) {
        Ok(placed) => placed,
        Err(e) => {
            return failed(
                args.roots,
                format!(
                    "could not install {} at {}: {e}",
                    NEW_BINARY_NAME,
                    new_binary.display()
                ),
            )
        }
    };
    let launcher_created = match install_console_launcher(&new_binary) {
        Ok(created) => created,
        Err(e) => {
            placed.undo(&new_binary);
            return failed(
                args.roots,
                format!("could not install the phantombot console launcher: {e}"),
            );
        }
    };

    let (stamp, created) = stamp_and_created(args.now);
    match migrate_program(&roots, MigrateOptions::default(), &stamp, &created) {
        Ok(report) => {
            placed.commit();
            let backup_dir = report.steps.iter().find_map(|s| match s {
                Step::BackedUp { backup_dir, .. } => Some(backup_dir.clone()),
                _ => None,
            });
            // Windows: the scheduled tasks, the `/update` relaunch and any
            // process started during the migration name the old program path,
            // which the migration just retired. Keep that path alive as a hard
            // link to the install, then move every persona's tasks onto it.
            let mut warnings: Vec<String> = Vec::new();
            if let Err(e) = link_old_program_path(&new_binary, &roots.old_binary_path()) {
                warnings.push(format!(
                    "could not keep the old phantombot path working: {e}"
                ));
            }
            // Only now the slow step (PowerShell): the one-shot `/update`
            // relaunch may fire at any moment and needs the old path.
            let path_warning = ensure_bin_on_user_path(&alias_dir(&new_binary));
            let mut schtasks = crate::services::task_scheduler::ProcessSchtasksRunner;
            let failed_tasks = move_scheduled_tasks(&roots, &new_binary, &mut schtasks);
            if !failed_tasks.is_empty() {
                warnings.push(format!(
                    "could not move scheduled task(s) to the install: {}",
                    failed_tasks.join(", ")
                ));
            }
            let task_warning = if warnings.is_empty() {
                None
            } else {
                Some(warnings.join("; "))
            };
            FirstRunOutcome::Migrated {
                steps: report.steps,
                backup_dir,
                path_warning,
                task_warning,
            }
        }
        Err(e) => {
            // Leave the host exactly as it was: the copy this run placed goes
            // again (migrate_program's own unwind restored the old program).
            placed.undo(&new_binary);
            if launcher_created {
                remove_console_launcher(&new_binary);
            }
            failed(args.roots, e.to_string())
        }
    }
}

/// The one stderr line the hook prints, or `None` when there is nothing to
/// say (not a first run, already done, or another process is doing it).
pub fn outcome_line(args: &FirstRunArgs, outcome: &FirstRunOutcome) -> Option<String> {
    match outcome {
        FirstRunOutcome::NotRequired(_) | FirstRunOutcome::Busy => None,
        FirstRunOutcome::Migrated {
            steps,
            backup_dir,
            path_warning,
            task_warning,
        } => {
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
            if let Some(w) = path_warning {
                line.push_str(&format!(
                    "phantombot: could not add {} to your PATH: {w}; add it by hand to keep calling phantombot\n",
                    alias_dir(&installed).display()
                ));
            }
            if let Some(w) = task_warning {
                line.push_str(&format!("phantombot: {w}\n"));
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
    let on_purpose = (argv0.contains('/') || argv0.contains('\\'))
        && std::fs::canonicalize(argv0).ok() == std::fs::canonicalize(exe).ok();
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

/// Windows: whether `exe` is the old program path a migration retired and kept
/// alive as a hard link to the install. A process started there must continue
/// as the installed binary: `run` and `heartbeat` heal the scheduled tasks to
/// their own path, which would move them back here, and `phantombot update`
/// replaces the installed file while this link keeps the old version.
///
/// Not for a program no migration retired (a desktop install next to an old
/// phantombot), nor for one written after the install (`install.ps1` run
/// again): that one is newer than the installed binary.
fn is_kept_old_path(exe: &Path, installed: &Path, roots: &Roots) -> bool {
    let written = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    let (Some(old), Some(new)) = (written(exe), written(installed)) else {
        return false;
    };
    let same = |a: &Path, b: &Path| {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    };
    old <= new
        && std::fs::read_dir(migrate_backups_root(roots))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| retired_from(&e.path().join(OLD_BINARY_NAME), roots))
            .any(|source| same(&source, exe))
}

/// `hook`, corrected for where this process's program file is now: when a
/// migration (ours or another process's, successful or rolled back) moved it,
/// continue as what sits at the install path, whatever the outcome was.
///
/// Windows: `current_exe()` keeps returning the load-time path even after the
/// program file was renamed away, so a process that lost the lock carries on
/// from a path that no longer exists — anything it starts via `current_exe()`
/// (tick wakes, the sandbox runner, MCP config, the tasks it heals) would
/// point at a missing file. When that path is gone and the install is there,
/// continue as the installed binary. The same holds for the old path a
/// migration kept alive as a hard link (see `is_kept_old_path`); a file no
/// migration retired, or one written after the install, is left alone. A
/// cargo dev build (`target\debug\…`) runs as itself even when the app is
/// installed beside it.
fn follow_the_move(
    hook: LaunchHook,
    exe: &Path,
    exe_now: Option<&Path>,
    installed: &Path,
    roots: &Roots,
) -> LaunchHook {
    let shipped = crate::binary_identity::is_phantombot_binary(&exe.to_string_lossy());
    let moved = exe_now != Some(exe)
        || (cfg!(windows)
            && shipped
            && installed.is_file()
            && (!exe.exists() || is_kept_old_path(exe, installed, roots)));
    if !moved {
        return hook;
    }
    let line = match hook {
        LaunchHook::Reexec { .. } => return hook,
        LaunchHook::Line(line) => line,
        LaunchHook::Continue => String::new(),
    };
    // On unix the alias sits at `exe`; on Windows the retired path is gone, so
    // the re-exec target is the installed binary.
    let target = if cfg!(windows) { installed } else { exe };
    LaunchHook::Reexec {
        line,
        installed: target.to_path_buf(),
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
    let hook = launch_hook(&args, installed.clone());
    follow_the_move(
        hook,
        &exe,
        std::env::current_exe().ok().as_deref(),
        &installed,
        &roots,
    )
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

/// Windows: run the installed binary in this process's place — same
/// arguments, inherited console and stdio — and exit with its code. Windows
/// has no `exec()`, so the parent waits so the shell (which is waiting on
/// this process) gets the command's real exit code. `survive_ctrl_c` keeps
/// the parent alive through Ctrl+C so it can pass that code on, as the
/// console launcher does. Returns only when the child could not start.
#[cfg(windows)]
pub fn reexec_installed(installed: &Path) -> std::io::Error {
    let mut argv = std::env::args_os();
    let _argv0 = argv.next();
    let rest: Vec<std::ffi::OsString> = argv.collect();
    phantomyard_ai_console::survive_ctrl_c();
    let status = match std::process::Command::new(installed)
        .args(&rest)
        .env(REEXEC_GUARD, "1")
        .status()
    {
        Ok(status) => status,
        Err(e) => return e,
    };
    std::process::exit(status.code().unwrap_or(1));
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

    #[cfg(unix)]
    const ALIAS_ARGV0: &str = "/home/x/.local/bin/phantombot";

    #[cfg(unix)]
    fn args<'a>(roots: &'a Roots, exe: &'a Path) -> FirstRunArgs<'a> {
        FirstRunArgs {
            argv0: ALIAS_ARGV0,
            exe,
            roots,
            now: now(),
        }
    }

    #[test]
    fn install_roots_pins_the_old_folder_and_only_unix_shares_the_app_folder() {
        let home = temp_home("roots");
        let roots = Roots::under(&home);
        let exe = home.join("custom").join("bin").join("phantombot");
        // unix: the single binary goes beside the running phantombot.
        let unix = install_roots_for(&roots, &exe, true);
        assert_eq!(unix.old_install_dir, exe.parent().unwrap());
        assert_eq!(unix.app_install_dir, exe.parent().unwrap());
        // Windows: the old program keeps its own folder (whatever folder it
        // runs from); the app keeps %LOCALAPPDATA%\Phantomyard Desktop.
        let win = install_roots_for(&roots, &exe, false);
        assert_eq!(win.old_install_dir, exe.parent().unwrap());
        assert_eq!(win.app_install_dir, roots.app_install_dir);
    }

    /// The Windows layout: the old program in its own folder, the app in
    /// `%LOCALAPPDATA%\Phantomyard Desktop` with the console launcher and the
    /// `phantombot` alias in `bin\`.
    #[cfg(windows)]
    fn windows_host(tag: &str) -> (PathBuf, Roots, PathBuf) {
        let home = temp_home(tag);
        let mut roots = Roots::under(&home);
        roots.old_install_dir = home.join("Programs").join("phantombot");
        roots.app_install_dir = home.join("Phantomyard Desktop");
        let old = roots.old_binary_path();
        write_bin(&old, "OLD-PHANTOMBOT");
        (home, roots, old)
    }

    #[cfg(windows)]
    #[test]
    fn windows_first_run_installs_into_the_app_folder_and_links_the_launcher() {
        let (_home, roots, old) = windows_host("winlayout");
        let before = fs::read(&old).unwrap();
        let fixed = install_roots(&roots, &old);
        let new_binary = fixed.new_binary_path();
        assert_eq!(new_binary, roots.app_install_dir.join("phantomyard-ai.exe"));

        install_self(&old, &new_binary).unwrap();
        assert_eq!(fs::read(&new_binary).unwrap(), before);

        let created = install_console_launcher(&new_binary).unwrap();
        assert!(created);
        let launcher = super::super::alias::console_launcher_path(&new_binary);
        assert_eq!(
            launcher,
            roots.app_install_dir.join("bin").join("phantomyard-ai.com")
        );
        // A launcher already there is left alone.
        assert!(!install_console_launcher(&new_binary).unwrap());

        // The migration then retires the old program and hard-links the alias
        // to the launcher.
        let (stamp, created_at) = stamp_and_created(now());
        migrate_program(&fixed, MigrateOptions { probe: false }, &stamp, &created_at).unwrap();
        assert!(fs::symlink_metadata(&old).is_err());
        assert!(super::super::alias::is_alias_of(&new_binary));
    }

    #[cfg(windows)]
    #[test]
    fn windows_console_launcher_never_overwrites_one_already_there() {
        let (_home, roots, old) = windows_host("winlauncher");
        let new_binary = install_roots(&roots, &old).new_binary_path();
        write_bin(&new_binary, "NEW");
        let launcher = super::super::alias::console_launcher_path(&new_binary);
        write_bin(&launcher, "DESKTOP-LAUNCHER");
        assert!(!install_console_launcher(&new_binary).unwrap());
        assert_eq!(fs::read_to_string(&launcher).unwrap(), "DESKTOP-LAUNCHER");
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

    #[cfg(unix)]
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

    #[cfg(unix)]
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

    #[cfg(unix)]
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

    /// macOS: `current_exe()` is the alias path itself, not its target. The
    /// migration's own `phantombot --version` proof runs that way while the
    /// parent holds the lock, so it must not wait for it.
    #[cfg(unix)]
    #[test]
    fn a_call_through_the_alias_never_waits_for_the_migration_that_proves_it() {
        let (_home, roots, old) = legacy_host("alias-path");
        let outcome = run_first_run(&args(&roots, &old));
        assert!(
            matches!(outcome, FirstRunOutcome::Migrated { .. }),
            "{outcome:?}"
        );
        assert!(fs::symlink_metadata(&old).unwrap().is_symlink());

        let lock_path = roots.app_state_dir().join(LOCK_FILE_NAME);
        let _held = crate::run_lock::acquire_run_lock(&lock_path).unwrap();
        let started = std::time::Instant::now();
        assert_eq!(
            check_trigger(ALIAS_ARGV0, &old, &roots),
            Err(NotRequired::AlreadyMigrated)
        );
        assert_eq!(
            launch_hook(&args(&roots, &old), roots.new_binary_path()),
            LaunchHook::Continue
        );
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    /// The desktop app was here first and linked its command into this folder.
    #[cfg(unix)]
    #[test]
    fn the_desktop_apps_command_does_not_stop_the_first_run() {
        let (home, roots, old) = legacy_host("app-link");
        let app = home.join("app-phantomyard-ai");
        write_bin(&app, "THE APP");
        let link = roots.new_binary_path();
        std::os::unix::fs::symlink(&app, &link).unwrap();
        let outcome = run_first_run(&args(&roots, &old));
        assert!(
            matches!(outcome, FirstRunOutcome::Migrated { .. }),
            "{outcome:?}"
        );
        assert!(!link.is_symlink());
        assert_eq!(fs::read_to_string(&app).unwrap(), "THE APP");
    }

    #[cfg(unix)]
    fn set_mtime(path: &Path, secs: u64) {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(secs))
            .unwrap();
    }

    /// A Mac whose updater restored its unsigned copy over the alias.
    #[cfg(unix)]
    fn put_back_host(tag: &str, body: &str) -> (PathBuf, Roots, PathBuf) {
        let (home, roots, old) = legacy_host(tag);
        assert!(!was_put_back(&old, &roots), "never migrated");
        run_first_run(&args(&roots, &old));
        assert!(!was_put_back(&old, &roots), "the alias is in place");
        fs::remove_file(&old).unwrap();
        write_bin(&old, body);
        assert!(was_put_back(&old, &roots));
        (home, roots, old)
    }

    #[cfg(unix)]
    #[test]
    fn a_program_put_back_over_the_alias_keeps_the_newer_install() {
        let (_home, roots, old) = put_back_host("put-back", "#!/bin/sh\necho unsigned\n");
        let new = roots.new_binary_path();
        set_mtime(&old, 1_000);
        set_mtime(&new, 1_001);
        assert!(matches!(place_binary(&old, &new).unwrap(), Placed::Kept));
        let signed = fs::read_to_string(&new).unwrap();
        if cfg!(target_os = "macos") {
            let outcome = run_first_run(&args(&roots, &old));
            assert!(
                matches!(outcome, FirstRunOutcome::Migrated { .. }),
                "{outcome:?}"
            );
            assert!(fs::symlink_metadata(&old).unwrap().is_symlink());
        } else {
            assert_eq!(
                run_first_run(&args(&roots, &old)),
                FirstRunOutcome::NotRequired(NotRequired::NewBinaryPresent)
            );
        }
        assert_eq!(fs::read_to_string(&new).unwrap(), signed);
    }

    #[cfg(unix)]
    #[test]
    fn a_newer_program_replaces_the_install_and_a_failure_puts_it_back() {
        let (_home, roots, old) = put_back_host("newer", "#!/bin/sh\necho 1.1.600\n");
        let new = roots.new_binary_path();
        let before = fs::read_to_string(&new).unwrap();
        set_mtime(&new, 1_000);
        set_mtime(&old, 1_001);
        let leftovers = || {
            fs::read_dir(new.parent().unwrap())
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with('.'))
                .count()
        };

        let placed = place_binary(&old, &new).unwrap();
        assert!(fs::read_to_string(&new).unwrap().contains("1.1.600"));
        placed.undo(&new);
        assert_eq!(fs::read_to_string(&new).unwrap(), before);
        assert_eq!(leftovers(), 0);

        place_binary(&old, &new).unwrap().commit();
        assert!(fs::read_to_string(&new).unwrap().contains("1.1.600"));
        assert_eq!(leftovers(), 0);
    }

    #[cfg(unix)]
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

    #[cfg(unix)]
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
        let installed = Path::new("/h/.local/bin/phantomyard-ai");
        let moved = Path::new("/h/backups/migrate-x/phantombot");
        let roots = Roots::under(Path::new("/h"));
        let target = if cfg!(windows) { installed } else { exe };
        let reexec = |line: &str| LaunchHook::Reexec {
            line: line.to_string(),
            installed: target.to_path_buf(),
        };
        // Another process migrated it; our own failed run rolled back.
        assert_eq!(
            follow_the_move(LaunchHook::Continue, exe, Some(moved), installed, &roots),
            reexec("")
        );
        assert_eq!(
            follow_the_move(
                LaunchHook::Line("failed".into()),
                exe,
                Some(moved),
                installed,
                &roots
            ),
            reexec("failed")
        );
        // Not moved: nothing changes.
        assert_eq!(
            follow_the_move(LaunchHook::Continue, exe, Some(exe), installed, &roots),
            LaunchHook::Continue
        );
    }

    #[test]
    fn a_windows_process_on_a_retired_path_continues_from_the_installed_binary() {
        let home = temp_home("follow");
        let old = home
            .join("Programs")
            .join("phantombot")
            .join("phantombot.exe");
        let installed = home.join("Phantomyard Desktop").join("phantomyard-ai.exe");
        write_bin(&installed, "NEW");
        // Windows keeps current_exe() at the load-time path after the rename,
        // so the move shows up as the path being gone.
        let got = follow_the_move(
            LaunchHook::Continue,
            &old,
            Some(&old),
            &installed,
            &Roots::under(&home),
        );
        if cfg!(windows) {
            assert_eq!(
                got,
                LaunchHook::Reexec {
                    line: String::new(),
                    installed: installed.clone(),
                }
            );
        } else {
            assert_eq!(got, LaunchHook::Continue);
        }
    }

    #[test]
    fn the_kept_old_path_continues_as_the_install_but_a_newer_or_foreign_file_does_not() {
        let home = temp_home("kept");
        let roots = Roots::under(&home);
        let old = home
            .join("Programs")
            .join("phantombot")
            .join(OLD_BINARY_NAME);
        let installed = home.join("Phantomyard Desktop").join(NEW_BINARY_NAME);
        write_bin(&old, "TS");
        // No migration retired this path: a desktop install beside it.
        write_bin(&installed, "V1");
        assert!(!is_kept_old_path(&old, &installed, &roots));

        super::super::backup::backup_program(&old, &migrate_backups_root(&roots), "S1", "now")
            .unwrap();
        fs::remove_file(&old).unwrap();
        fs::hard_link(&installed, &old).unwrap();
        assert!(is_kept_old_path(&old, &installed, &roots));
        let hook = follow_the_move(LaunchHook::Continue, &old, Some(&old), &installed, &roots);
        if cfg!(windows) {
            assert_eq!(
                hook,
                LaunchHook::Reexec {
                    line: String::new(),
                    installed: installed.clone(),
                }
            );
        } else {
            assert_eq!(hook, LaunchHook::Continue);
        }

        // `phantombot update` replaced the install; the link kept V1.
        let set = |p: &Path, secs: u64| {
            fs::File::options()
                .write(true)
                .open(p)
                .unwrap()
                .set_modified(UNIX_EPOCH + Duration::from_secs(secs))
                .unwrap()
        };
        fs::remove_file(&installed).unwrap();
        write_bin(&installed, "V2");
        set(&old, 1_000);
        set(&installed, 2_000);
        assert!(is_kept_old_path(&old, &installed, &roots));

        // `install.ps1` run again wrote a newer program at the old path.
        fs::remove_file(&old).unwrap();
        write_bin(&old, "V3");
        set(&old, 3_000);
        assert!(!is_kept_old_path(&old, &installed, &roots));
    }

    #[test]
    fn a_dev_build_on_a_windows_path_never_follows_the_install() {
        // `cargo run --bin phantomyard-native` runs target\debug\phantomyard-native.exe;
        // with the app installed beside it in %LOCALAPPDATA%\Phantomyard Desktop,
        // the kept-old-path clause must not re-exec a branch build as the install.
        let home = temp_home("devbuild");
        let roots = Roots::under(&home);
        let exe = home
            .join("target")
            .join("debug")
            .join("phantomyard-native.exe");
        let installed = home.join("Phantomyard Desktop").join("phantomyard-ai.exe");
        write_bin(&exe, "DEV");
        write_bin(&installed, "NEW");
        assert_eq!(
            follow_the_move(LaunchHook::Continue, &exe, Some(&exe), &installed, &roots),
            LaunchHook::Continue
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_first_run_keeps_the_old_path_alive_as_a_hard_link() {
        let (_home, roots, old) = windows_host("oldlink");
        let fixed = install_roots(&roots, &old);
        let new_binary = fixed.new_binary_path();
        install_self(&old, &new_binary).unwrap();
        install_console_launcher(&new_binary).unwrap();
        let (stamp, created_at) = stamp_and_created(now());
        migrate_program(&fixed, MigrateOptions { probe: false }, &stamp, &created_at).unwrap();
        // The migration retired the old program: the path is gone.
        assert!(fs::symlink_metadata(&old).is_err());
        // Linking the install back keeps every task and relaunch on the old
        // path working.
        assert!(link_old_program_path(&new_binary, &old).unwrap());
        assert_eq!(fs::read(&old).unwrap(), fs::read(&new_binary).unwrap());
        // Already there: left alone.
        assert!(!link_old_program_path(&new_binary, &old).unwrap());
    }

    #[cfg(windows)]
    #[test]
    fn windows_user_path_puts_the_bin_folder_first() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("Phantomyard Desktop").join("bin");
        let old = dir.path().join("Programs").join("phantombot");
        let v = format!(
            r"C:\Windows\System32;{}\;{};C:\Tools",
            old.display(),
            bin.display()
        );
        let script = [
            "$ErrorActionPreference = 'Stop'\n",
            "$d = $env:PHANTOMYARD_BIN.TrimEnd('\\')\n",
            "$v = $env:PHANTOMYARD_PATH\n",
            PATH_REWRITE,
            "[Console]::Out.Write($out)\n",
        ]
        .concat();
        let script_path = dir.path().join("path.ps1");
        fs::write(&script_path, script).unwrap();
        let out = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(&script_path)
            .env("PHANTOMYARD_BIN", &bin)
            .env("PHANTOMYARD_PATH", &v)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        // The bin folder leads; the rest, including the old one, stays in order.
        let entries: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .split(';')
            .map(str::to_string)
            .collect();
        assert_eq!(
            entries,
            vec![
                bin.display().to_string(),
                r"C:\Windows\System32".to_string(),
                format!("{}\\", old.display()),
                r"C:\Tools".to_string(),
            ]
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

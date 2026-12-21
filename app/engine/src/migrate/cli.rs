//! `phantombot migrate` — the CLI entry for S-last b (app/PLAN.md): switch an
//! existing phantombot install over to `phantomyard-ai` and leave the
//! permanent `phantombot` alias behind.
//!
//! Not routed yet: `run_native` only reaches this behind
//! `PHANTOMYARD_CONTRACT_ROUTE=migrate` until R9 (app/PLAN.md), and the root
//! help does not list `migrate` yet (the help text is a parity port of
//! TypeScript's until R9).
//!
//! Forms:
//!
//!   phantombot migrate            back up, retire the old program, create
//!                                 and prove the alias
//!   phantombot migrate --dry-run  print the inventory and exit; touches
//!                                 nothing
//!   --no-probe                    skip the `phantombot --version` probe
//!   --json                        machine-readable report on stdout
//!   --help                        this usage
//!
//! Exit codes: 0 done (including "nothing to do"), 1 the migration refused
//! or failed (the old install is left working), 2 bad usage.

use std::time::SystemTime;

use serde_json::{json, Value};

use super::alias::AliasState;
use super::detect::{detect, Inventory, OldProgram, Roots};
use super::execute::{migrate_program, MigrateOptions, Step};

pub const USAGE: &str = "\
Usage: phantombot migrate [options]

Switch an existing phantombot install over to phantomyard-ai and leave the
permanent `phantombot` alias behind. Persona stores, vaults, memory.sqlite,
tasks and chat keys are kept as they are; the old program is backed up and
removed only after the alias is proven to run the new binary.

Options:
  --dry-run   Print what is installed and exit without changing anything
  --no-probe  Do not run `phantombot --version` through the alias as the proof
  --json      Print the report as JSON
  --help      Show this help
";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CliOptions {
    pub dry_run: bool,
    pub json: bool,
    pub probe: bool,
}

impl CliOptions {
    fn from_flags(dry_run: bool, json: bool, no_probe: bool) -> Self {
        Self {
            dry_run,
            json,
            probe: !no_probe,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Run(CliOptions),
    Help,
    BadUsage(String),
}

pub fn parse_args(args: &[String]) -> Command {
    let mut dry_run = false;
    let mut json = false;
    let mut no_probe = false;
    let mut help = false;
    for a in args {
        match a.as_str() {
            "--dry-run" if !dry_run => dry_run = true,
            "--json" if !json => json = true,
            "--no-probe" if !no_probe => no_probe = true,
            "--help" | "-h" if !help => help = true,
            other => {
                return Command::BadUsage(format!(
                    "phantombot migrate: unexpected argument `{other}`"
                ))
            }
        }
    }
    if help {
        return Command::Help;
    }
    Command::Run(CliOptions::from_flags(dry_run, json, no_probe))
}

/// What the CLI produced: text for stdout/stderr and the exit code.
#[derive(Debug, PartialEq, Eq)]
pub struct Outcome {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Outcome {
    fn ok(stdout: String) -> Self {
        Self {
            code: 0,
            stdout,
            stderr: String::new(),
        }
    }

    fn fail(code: i32, message: String, stdout: String) -> Self {
        Self {
            code,
            stdout,
            stderr: format!("{message}\n"),
        }
    }
}

/// `phantombot migrate <args>` (without the leading `migrate`).
pub fn run(args: &[String]) -> Option<i32> {
    let roots = Roots::from_env();
    let outcome = execute(&roots, args, SystemTime::now());
    if !outcome.stdout.is_empty() {
        crate::vault::out(&outcome.stdout);
    }
    if !outcome.stderr.is_empty() {
        crate::vault::err(&outcome.stderr);
    }
    Some(outcome.code)
}

/// The whole command as a pure function of the roots and the clock, so a
/// test can drive it without touching the real home.
pub fn execute(roots: &Roots, args: &[String], now: SystemTime) -> Outcome {
    match parse_args(args) {
        Command::Help => Outcome::ok(USAGE.to_string()),
        Command::BadUsage(msg) => Outcome::fail(2, format!("{msg}\n\n{USAGE}"), String::new()),
        Command::Run(opts) => run_migration(roots, opts, now),
    }
}

fn run_migration(roots: &Roots, opts: CliOptions, now: SystemTime) -> Outcome {
    let inventory = detect(roots);

    if opts.dry_run {
        if opts.json {
            return Outcome::ok(format!(
                "{}\n",
                json!({
                    "ok": true,
                    "dryRun": true,
                    "inventory": inventory_json(&inventory),
                    "steps": [],
                })
            ));
        }
        return Outcome::ok(format!(
            "{}\n{}\n",
            inventory.summary(),
            if inventory.needs_migration() {
                "dry run: would back up and retire the old program, create the phantombot alias and verify it"
            } else {
                "dry run: nothing to migrate"
            }
        ));
    }

    let (stamp, created) = stamp_and_created(now);
    let exec_opts = MigrateOptions { probe: opts.probe };
    let result = migrate_program(roots, exec_opts, &stamp, &created);

    match result {
        Ok(report) => {
            if opts.json {
                let steps: Vec<Value> = report.steps.iter().map(step_json).collect();
                Outcome::ok(format!(
                    "{}\n",
                    json!({
                        "ok": true,
                        "dryRun": false,
                        "inventory": inventory_json(&report.inventory),
                        "steps": steps,
                    })
                ))
            } else {
                let mut text = String::new();
                for step in &report.steps {
                    text.push_str(&render_step(step));
                    text.push('\n');
                }
                text.push_str("migrate: done\n");
                Outcome::ok(text)
            }
        }
        Err(e) => {
            let message = format!("phantombot migrate: {e}");
            if opts.json {
                let stdout = format!(
                    "{}\n",
                    json!({
                        "ok": false,
                        "dryRun": false,
                        "inventory": inventory_json(&inventory),
                        "steps": [],
                        "error": e.to_string(),
                    })
                );
                Outcome::fail(1, message, stdout)
            } else {
                Outcome::fail(1, message, String::new())
            }
        }
    }
}

/// The backup folder stamp (`20261221T220000Z`) and manifest timestamp
/// (`2026-12-21T22:00:00.000Z`) for `now`.
fn stamp_and_created(now: SystemTime) -> (String, String) {
    let created = crate::memory::journal_render::now_iso(now);
    let mut stamp = String::new();
    for c in created.chars() {
        if c == '.' {
            break;
        }
        if c == '-' || c == ':' {
            continue;
        }
        stamp.push(c);
    }
    stamp.push('Z');
    (stamp, created)
}

fn render_step(step: &Step) -> String {
    match step {
        Step::NoOp(reason) => format!("nothing to do: {reason}"),
        Step::BackedUp { backup_dir, sha256 } => {
            format!(
                "backed up the old program to {} (sha256 {sha256})",
                backup_dir.display()
            )
        }
        Step::Retired { path } => format!("retired the old program at {}", path.display()),
        Step::AliasEnsured { state } => format!("alias phantombot: {}", alias_state_str(state)),
        Step::Verified { resolved, version } => match version {
            Some(v) => format!(
                "verified: phantombot resolves to {} and prints version {v}",
                resolved.display()
            ),
            None => format!(
                "verified: phantombot resolves to {} (version probe skipped)",
                resolved.display()
            ),
        },
    }
}

fn alias_state_str(state: &AliasState) -> &'static str {
    match state {
        AliasState::Created => "created",
        AliasState::Present => "present",
        AliasState::Repaired => "repaired",
    }
}

fn inventory_json(inv: &Inventory) -> Value {
    let old = match &inv.old_program {
        OldProgram::Missing => json!({"kind": "missing"}),
        OldProgram::IsAlias => json!({"kind": "alias"}),
        OldProgram::Program(p) => json!({"kind": "program", "path": p.display().to_string()}),
        OldProgram::ForeignLink(t) => json!({
            "kind": "foreignLink",
            "target": t.display().to_string(),
        }),
    };
    let new_binary = match &inv.new_binary {
        Some(p) => json!({"present": true, "path": p.display().to_string()}),
        None => json!({
            "present": false,
            "path": inv.roots.new_binary_path().display().to_string(),
        }),
    };
    json!({
        "roots": {
            "home": inv.roots.home.display().to_string(),
            "oldInstallDir": inv.roots.old_install_dir.display().to_string(),
            "appInstallDir": inv.roots.app_install_dir.display().to_string(),
            "configHome": inv.roots.config_home.display().to_string(),
            "dataHome": inv.roots.data_home.display().to_string(),
            "stateHome": inv.roots.state_home.display().to_string(),
        },
        "oldProgram": old,
        "newBinary": new_binary,
        "store": {
            "present": inv.store.present(),
            "config": inv.store.has_config,
            "memoryDb": inv.store.has_memory_db,
            "personas": inv.store.personas,
            "configDir": inv.store.config_dir.display().to_string(),
            "dataDir": inv.store.data_dir.display().to_string(),
            "stateDir": inv.store.state_dir.display().to_string(),
        },
        "phantomchat": {
            "present": inv.phantomchat.present(),
            "electronProfile": inv.phantomchat.electron_profile,
            "userData": inv.phantomchat.user_data.display().to_string(),
        },
        "needsMigration": inv.needs_migration(),
    })
}

fn step_json(step: &Step) -> Value {
    match step {
        Step::NoOp(reason) => json!({"step": "noOp", "reason": reason}),
        Step::BackedUp { backup_dir, sha256 } => json!({
            "step": "backedUp",
            "backupDir": backup_dir.display().to_string(),
            "sha256": sha256,
        }),
        Step::Retired { path } => json!({"step": "retired", "path": path.display().to_string()}),
        Step::AliasEnsured { state } => {
            json!({"step": "aliasEnsured", "state": alias_state_str(state)})
        }
        Step::Verified { resolved, version } => json!({
            "step": "verified",
            "resolved": resolved.display().to_string(),
            "version": version,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, UNIX_EPOCH};

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    fn temp_home(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "phm-migrate-cli-{tag}-{}-{}",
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

    #[test]
    fn parses_the_supported_flags_and_rejects_the_rest() {
        assert_eq!(
            parse_args(&s(&[])),
            Command::Run(CliOptions::from_flags(false, false, false))
        );
        assert_eq!(
            parse_args(&s(&["--dry-run", "--json"])),
            Command::Run(CliOptions::from_flags(true, true, false))
        );
        assert_eq!(
            parse_args(&s(&["--no-probe"])),
            Command::Run(CliOptions::from_flags(false, false, true))
        );
        assert_eq!(parse_args(&s(&["--help"])), Command::Help);
        assert!(matches!(
            parse_args(&s(&["--dry-run", "--dry-run"])),
            Command::BadUsage(_)
        ));
        assert!(matches!(parse_args(&s(&["extra"])), Command::BadUsage(_)));
    }

    #[test]
    fn stamp_matches_the_backup_folder_form() {
        let (stamp, created) = stamp_and_created(now());
        assert_eq!(created, "2026-12-21T18:00:00.000Z");
        assert_eq!(stamp, "20261221T180000Z");
    }

    #[test]
    fn dry_run_reports_the_inventory_and_touches_nothing() {
        let home = temp_home("dry");
        let roots = Roots::under(&home);
        write_bin(&roots.old_binary_path(), "old program");
        write_bin(&roots.new_binary_path(), "new program");

        let out = execute(&roots, &s(&["--dry-run"]), now());
        assert_eq!(out.code, 0, "{}", out.stderr);
        assert!(out.stdout.contains("old phantombot at"), "{}", out.stdout);
        assert!(out.stdout.contains("dry run: would"), "{}", out.stdout);
        // Nothing changed: the old program is still the regular file it was.
        assert_eq!(
            fs::read_to_string(roots.old_binary_path()).unwrap(),
            "old program"
        );
        assert!(!fs::symlink_metadata(roots.old_binary_path())
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[test]
    fn dry_run_json_has_the_inventory_shape() {
        let home = temp_home("dryjson");
        let roots = Roots::under(&home);
        write_bin(&roots.old_binary_path(), "old program");
        write_bin(&roots.new_binary_path(), "new program");

        let out = execute(&roots, &s(&["--dry-run", "--json"]), now());
        assert_eq!(out.code, 0, "{}", out.stderr);
        let v: Value = serde_json::from_str(&out.stdout).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["dryRun"], true);
        assert_eq!(v["inventory"]["oldProgram"]["kind"], "program");
        assert_eq!(v["inventory"]["newBinary"]["present"], true);
        assert_eq!(v["inventory"]["needsMigration"], true);
        assert_eq!(v["steps"], json!([]));
    }

    #[test]
    fn runs_the_migration_and_prints_each_step() {
        let home = temp_home("run");
        let roots = Roots::under(&home);
        write_bin(&roots.old_binary_path(), "old program");
        // A fake new binary that answers --version like the real one.
        write_bin(&roots.new_binary_path(), "#!/bin/sh\necho 1.1.560\n");

        let out = execute(&roots, &s(&[]), now());
        assert_eq!(out.code, 0, "{}", out.stderr);
        assert!(
            out.stdout.contains("backed up the old program"),
            "{}",
            out.stdout
        );
        assert!(
            out.stdout.contains("retired the old program"),
            "{}",
            out.stdout
        );
        assert!(
            out.stdout.contains("alias phantombot: created"),
            "{}",
            out.stdout
        );
        assert!(
            out.stdout.contains("prints version 1.1.560"),
            "{}",
            out.stdout
        );
        assert!(out.stdout.ends_with("migrate: done\n"), "{}", out.stdout);
        // The old program was replaced by the alias: the `phantombot` path is
        // now a symlink to the new binary.
        let alias = roots.new_binary_path().with_file_name("phantombot");
        assert_eq!(alias, roots.old_binary_path());
        assert!(fs::symlink_metadata(&alias)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            fs::canonicalize(&alias).unwrap(),
            fs::canonicalize(roots.new_binary_path()).unwrap()
        );
    }

    #[test]
    fn json_reports_the_steps_in_order() {
        let home = temp_home("json");
        let roots = Roots::under(&home);
        write_bin(&roots.old_binary_path(), "old program");
        write_bin(&roots.new_binary_path(), "#!/bin/sh\necho 1.1.560\n");

        let out = execute(&roots, &s(&["--json"]), now());
        assert_eq!(out.code, 0, "{}", out.stderr);
        let v: Value = serde_json::from_str(&out.stdout).unwrap();
        let steps = v["steps"].as_array().unwrap();
        let names: Vec<&str> = steps.iter().map(|s| s["step"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            vec!["backedUp", "retired", "aliasEnsured", "verified"]
        );
        assert_eq!(steps[3]["version"], "1.1.560");
    }

    #[test]
    fn no_probe_skips_the_version_check() {
        let home = temp_home("noprobe");
        let roots = Roots::under(&home);
        write_bin(&roots.old_binary_path(), "old program");
        write_bin(&roots.new_binary_path(), "#!/bin/sh\nexit 1\n");

        let out = execute(&roots, &s(&["--no-probe"]), now());
        assert_eq!(out.code, 0, "{}", out.stderr);
        assert!(
            out.stdout.contains("version probe skipped"),
            "{}",
            out.stdout
        );
    }

    #[test]
    fn a_failure_is_exit_1_with_the_error_on_stderr() {
        let home = temp_home("fail");
        let roots = Roots::under(&home);
        write_bin(&roots.old_binary_path(), "old program");
        // No new binary: refused before anything is touched.
        let out = execute(&roots, &s(&[]), now());
        assert_eq!(out.code, 1);
        assert!(
            out.stderr
                .contains("phantombot migrate: phantomyard-ai is not installed"),
            "{}",
            out.stderr
        );
        assert_eq!(
            fs::read_to_string(roots.old_binary_path()).unwrap(),
            "old program"
        );
    }

    #[test]
    fn a_failure_in_json_mode_keeps_the_report_on_stdout() {
        let home = temp_home("failjson");
        let roots = Roots::under(&home);
        write_bin(&roots.old_binary_path(), "old program");

        let out = execute(&roots, &s(&["--json"]), now());
        assert_eq!(out.code, 1);
        let v: Value = serde_json::from_str(&out.stdout).unwrap();
        assert_eq!(v["ok"], false);
        assert!(v["error"].as_str().unwrap().contains("not installed"));
    }

    #[test]
    fn help_is_exit_0_and_bad_usage_is_exit_2() {
        let home = temp_home("usage");
        let roots = Roots::under(&home);
        let help = execute(&roots, &s(&["--help"]), now());
        assert_eq!(help.code, 0);
        assert!(help.stdout.starts_with("Usage: phantombot migrate"));
        let bad = execute(&roots, &s(&["--nope"]), now());
        assert_eq!(bad.code, 2);
        assert!(
            bad.stderr.contains("unexpected argument `--nope`"),
            "{}",
            bad.stderr
        );
    }

    #[test]
    fn an_already_migrated_host_is_a_no_op() {
        let home = temp_home("noop");
        let roots = Roots::under(&home);
        write_bin(&roots.new_binary_path(), "new program");
        let alias = roots.new_binary_path().with_file_name("phantombot");
        #[cfg(unix)]
        std::os::unix::fs::symlink(roots.new_binary_path(), &alias).unwrap();

        let out = execute(&roots, &s(&["--dry-run"]), now());
        assert_eq!(out.code, 0, "{}", out.stderr);
        assert!(
            out.stdout.contains("phantombot is already the alias"),
            "{}",
            out.stdout
        );
    }

    // A foreign symlink is refused before anything is backed up or removed.
    #[test]
    fn a_foreign_link_is_refused() {
        let home = temp_home("foreign");
        let roots = Roots::under(&home);
        write_bin(&roots.new_binary_path(), "new program");
        let other = home.join("other-program");
        write_bin(&other, "other");
        let alias = roots.new_binary_path().with_file_name("phantombot");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&other, &alias).unwrap();

        let out = execute(&roots, &s(&[]), now());
        assert_eq!(out.code, 1);
        assert!(
            out.stderr.contains("symlink to another program"),
            "{}",
            out.stderr
        );
        assert!(fs::symlink_metadata(&other).is_ok());
    }
}

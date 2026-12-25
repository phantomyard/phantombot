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
use super::handover::{run_handover, verify_handover, HandoverOutcome, Proof};

pub const USAGE: &str = "\
Usage: phantombot migrate [options]

Switch an existing phantombot install over to phantomyard-ai and leave the
permanent `phantombot` alias behind. Persona stores, vaults, memory.sqlite,
tasks and chat keys are kept as they are; the old program is backed up and
removed only after the alias is proven to run the new binary.

The PhantomChat Electron app and its profile are removed only when its
hand-over receipt proves every stored key was handed to the persona vault;
otherwise both stay and the keys to re-enter are listed.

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
        let proof = verify_handover(roots);
        if opts.json {
            return Outcome::ok(format!(
                "{}\n",
                json!({
                    "ok": true,
                    "dryRun": true,
                    "inventory": inventory_json(&inventory),
                    "steps": [],
                    "handover": proof_json(&proof),
                })
            ));
        }
        let mut text = format!(
            "{}\n{}\n",
            inventory.summary(),
            if inventory.needs_migration() {
                "dry run: would back up and retire the old program, create the phantombot alias and verify it"
            } else {
                "dry run: nothing to migrate"
            }
        );
        if let Some(line) = dry_run_handover_line(&proof) {
            text.push_str(&line);
            text.push('\n');
        }
        return Outcome::ok(text);
    }

    let (stamp, created) = stamp_and_created(now);
    let exec_opts = MigrateOptions { probe: opts.probe };
    let result = migrate_program(roots, exec_opts, &stamp, &created);

    match result {
        Ok(report) => {
            // S-last c: the PhantomChat Electron profile is removed only when
            // the hand-over proof holds; a failed proof leaves it untouched.
            match run_handover(roots, &stamp, &created) {
                Ok(outcome) => {
                    if opts.json {
                        let steps: Vec<Value> = report.steps.iter().map(step_json).collect();
                        Outcome::ok(format!(
                            "{}\n",
                            json!({
                                "ok": true,
                                "dryRun": false,
                                "inventory": inventory_json(&report.inventory),
                                "steps": steps,
                                "handover": outcome_json(&outcome),
                            })
                        ))
                    } else {
                        let mut text = String::new();
                        for step in &report.steps {
                            text.push_str(&render_step(step));
                            text.push('\n');
                        }
                        if let Some(line) = render_handover(&outcome) {
                            text.push_str(&line);
                            text.push('\n');
                        }
                        text.push_str("migrate: done\n");
                        Outcome::ok(text)
                    }
                }
                Err(e) => {
                    let message = format!("phantombot migrate: {e}");
                    if opts.json {
                        let steps: Vec<Value> = report.steps.iter().map(step_json).collect();
                        let stdout = format!(
                            "{}\n",
                            json!({
                                "ok": false,
                                "dryRun": false,
                                "inventory": inventory_json(&report.inventory),
                                "steps": steps,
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
pub(crate) fn stamp_and_created(now: SystemTime) -> (String, String) {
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
            "appInstalls": super::handover::phantomchat_installs(&inv.roots)
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<String>>(),
        },
        "needsMigration": inv.needs_migration(),
    })
}

fn handled_key_json(k: &super::handover::HandedKey) -> Value {
    json!({"persona": k.persona, "name": k.name})
}

fn proof_json(proof: &Proof) -> Value {
    match proof {
        Proof::NothingToDo => json!({"state": "noProfile"}),
        Proof::Proven { keys } => json!({
            "state": "proven",
            "keys": keys.iter().map(handled_key_json).collect::<Vec<Value>>(),
        }),
        Proof::NotProven {
            reasons,
            keys_to_reenter,
        } => json!({
            "state": "notProven",
            "reasons": reasons,
            "keysToReenter": keys_to_reenter,
        }),
    }
}

fn outcome_json(outcome: &HandoverOutcome) -> Value {
    match outcome {
        HandoverOutcome::NoProfile => json!({"state": "noProfile"}),
        HandoverOutcome::Kept {
            reasons,
            keys_to_reenter,
        } => json!({
            "state": "kept",
            "reasons": reasons,
            "keysToReenter": keys_to_reenter,
        }),
        HandoverOutcome::StoreConflict { from, to } => json!({
            "state": "storeConflict",
            "from": from.display().to_string(),
            "to": to.display().to_string(),
        }),
        HandoverOutcome::Removed {
            backup_dir,
            files,
            bytes,
            keys,
            relocated,
            app_removed,
            app_left,
        } => json!({
            "state": "removed",
            "backupDir": backup_dir.display().to_string(),
            "files": files,
            "bytes": bytes,
            "keys": keys.iter().map(handled_key_json).collect::<Vec<Value>>(),
            "relocated": relocated.as_ref().map(|r| json!({
                "from": r.from.display().to_string(),
                "to": r.to.display().to_string(),
                "files": r.files,
                "bytes": r.bytes,
            })),
            "appRemoved": app_removed
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<String>>(),
            "appLeft": app_left
                .iter()
                .map(|(p, why)| json!({"path": p.display().to_string(), "reason": why}))
                .collect::<Vec<Value>>(),
        }),
    }
}

/// One dry-run line about the PhantomChat hand-over, or `None` when there is
/// no Electron profile on this host.
fn dry_run_handover_line(proof: &Proof) -> Option<String> {
    match proof {
        Proof::NothingToDo => None,
        Proof::Proven { keys } => Some(format!(
            "dry run: PhantomChat hand-over proven ({} key(s)) — would back up and remove the Electron profile",
            keys.len()
        )),
        Proof::NotProven {
            reasons,
            keys_to_reenter,
        } => Some(format!(
            "dry run: PhantomChat hand-over not proven ({}); the profile stays{}",
            reasons.join("; "),
            reenter_suffix(keys_to_reenter)
        )),
    }
}

fn reenter_suffix(keys: &[String]) -> String {
    if keys.is_empty() {
        String::new()
    } else {
        format!(" — re-enter: {}", keys.join(", "))
    }
}

/// The line the run prints for the hand-over step, or `None` when there is no
/// Electron profile to care about.
fn render_handover(outcome: &HandoverOutcome) -> Option<String> {
    match outcome {
        HandoverOutcome::NoProfile => None,
        HandoverOutcome::Kept {
            reasons,
            keys_to_reenter,
        } => Some(format!(
            "PhantomChat profile kept: hand-over not proven ({}); Electron stays installed{}",
            reasons.join("; "),
            reenter_suffix(keys_to_reenter)
        )),
        HandoverOutcome::StoreConflict { from, to } => Some(format!(
            "PhantomChat profile kept: the desktop persona store at {} was not moved because the new desktop engine root {} already exists — move or clear it and re-run migrate; nothing was removed",
            from.display(),
            to.display()
        )),
        HandoverOutcome::Removed {
            backup_dir,
            files,
            bytes,
            keys,
            relocated,
            app_removed,
            app_left,
        } => {
            let mut line = format!(
                "PhantomChat profile backed up to {} ({files} file(s), {bytes} bytes) and removed after proving {} key(s) were handed over",
                backup_dir.display(),
                keys.len()
            );
            if let Some(r) = relocated {
                line.push_str(&format!(
                    "\nmoved the desktop persona store from {} to {} ({} file(s), {} bytes, every copy verified)",
                    r.from.display(),
                    r.to.display(),
                    r.files,
                    r.bytes
                ));
            }
            for dir in app_removed {
                line.push_str(&format!(
                    "\nremoved the PhantomChat Electron app at {}",
                    dir.display()
                ));
            }
            for (dir, why) in app_left {
                line.push_str(&format!(
                    "\ncould not remove the PhantomChat Electron app at {}: {why}",
                    dir.display()
                ));
            }
            Some(line)
        }
    }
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

    // --- S-last c: the hand-over step wired into the run -----------------

    /// A persona vault in the desktop persona store inside the profile:
    /// `<userData>/phantombot/data/phantombot/personas/<persona>`.
    fn persona_vault(profile: &Path, persona: &str, rows: &[(&str, &str)]) {
        use crate::vault::store::Vault;
        const SECRET: [u8; 32] = [7u8; 32];
        let dir = profile
            .join("phantombot")
            .join("data")
            .join("phantombot")
            .join("personas")
            .join(persona);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("identity.json"),
            format!(
                "{{\"nsec\":\"{}\"}}",
                SECRET
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>()
            ),
        )
        .unwrap();
        let db = rusqlite::Connection::open(dir.join("vault.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE secrets (name TEXT PRIMARY KEY, nonce BLOB NOT NULL, \
             ciphertext BLOB NOT NULL, updated_at TEXT NOT NULL);",
        )
        .unwrap();
        drop(db);
        let vault = Vault::open_existing(&dir, &SECRET).unwrap();
        for (name, value) in rows {
            vault.set(name, value).unwrap();
        }
    }

    fn write_proven_handover(roots: &Roots) {
        use super::super::handover::{sha256_hex, DECISION_MODEL_FILE, HANDOVER_FILE};
        let profile = roots.phantomchat_user_data_dir();
        fs::create_dir_all(&profile).unwrap();
        fs::write(profile.join("Preferences"), "{}").unwrap();
        fs::write(
            profile.join(DECISION_MODEL_FILE),
            "{\"key\":\"ZW5jcnlwdGVk\"}",
        )
        .unwrap();
        persona_vault(&profile, "robbie", &[("PHANTOMBOT_JEV_API_KEY", "sk-live")]);
        let receipt = json!({
            "version": 1,
            "complete": true,
            "keys": [{
                "persona": "robbie",
                "name": "PHANTOMBOT_JEV_API_KEY",
                "sha256": sha256_hex(b"sk-live"),
                "encrypted_sha256": sha256_hex(b"ZW5jcnlwdGVk"),
            }],
        });
        fs::write(
            profile.join(HANDOVER_FILE),
            serde_json::to_string_pretty(&receipt).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn a_proven_handover_removes_the_phantomchat_profile_in_the_run() {
        let home = temp_home("handover-ok");
        let roots = Roots::under(&home);
        write_bin(&roots.new_binary_path(), "#!/bin/sh\necho 1.1.560\n");
        write_proven_handover(&roots);
        let profile = roots.phantomchat_user_data_dir();
        assert!(profile.is_dir());

        let out = execute(&roots, &s(&[]), now());
        assert_eq!(out.code, 0, "{}", out.stderr);
        assert!(
            out.stdout.contains("PhantomChat profile backed up to"),
            "{}",
            out.stdout
        );
        assert!(
            out.stdout.contains("removed after proving 1 key(s)"),
            "{}",
            out.stdout
        );
        assert!(!profile.exists(), "the proven profile is removed");

        let out = execute(&roots, &s(&["--json"]), now());
        assert_eq!(out.code, 0, "{}", out.stderr);
        let v: Value = serde_json::from_str(&out.stdout).unwrap();
        assert_eq!(v["handover"]["state"], "noProfile");
    }

    #[test]
    fn json_reports_a_removed_handover_with_its_backup() {
        let home = temp_home("handover-json");
        let roots = Roots::under(&home);
        write_bin(&roots.new_binary_path(), "#!/bin/sh\necho 1.1.560\n");
        write_proven_handover(&roots);

        let out = execute(&roots, &s(&["--json"]), now());
        assert_eq!(out.code, 0, "{}", out.stderr);
        let v: Value = serde_json::from_str(&out.stdout).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["handover"]["state"], "removed");
        assert_eq!(v["handover"]["keys"][0]["name"], "PHANTOMBOT_JEV_API_KEY");
        assert!(Path::new(v["handover"]["backupDir"].as_str().unwrap()).is_dir());
    }

    #[test]
    fn a_proven_handover_moves_the_desktop_store_in_the_run() {
        let home = temp_home("handover-store");
        let roots = Roots::under(&home);
        write_bin(&roots.new_binary_path(), "#!/bin/sh\necho 1.1.560\n");
        write_proven_handover(&roots);
        let profile = roots.phantomchat_user_data_dir();
        let store = profile.join("phantombot");
        fs::create_dir_all(store.join("data/personas/robbie")).unwrap();
        fs::write(store.join("data/memory.sqlite"), b"db").unwrap();

        let out = execute(&roots, &s(&[]), now());
        assert_eq!(out.code, 0, "{}", out.stderr);
        assert!(
            out.stdout.contains("moved the desktop persona store from"),
            "{}",
            out.stdout
        );
        let dest = roots.desktop_engine_root();
        assert_eq!(fs::read(dest.join("data/memory.sqlite")).unwrap(), b"db");
        assert!(!store.exists(), "the store left the profile");
        assert!(!profile.exists());

        // A second host: prove the JSON carries the relocation.
        let home = temp_home("handover-store-json");
        let roots = Roots::under(&home);
        write_bin(&roots.new_binary_path(), "#!/bin/sh\necho 1.1.560\n");
        write_proven_handover(&roots);
        let profile = roots.phantomchat_user_data_dir();
        fs::create_dir_all(profile.join("phantombot").join("data")).unwrap();
        fs::write(profile.join("phantombot").join("data").join("x"), b"x").unwrap();
        let out = execute(&roots, &s(&["--json"]), now());
        assert_eq!(out.code, 0, "{}", out.stderr);
        let v: Value = serde_json::from_str(&out.stdout).unwrap();
        assert_eq!(v["handover"]["state"], "removed");
        assert_eq!(
            v["handover"]["relocated"]["to"],
            roots.desktop_engine_root().display().to_string()
        );
        assert_eq!(v["handover"]["relocated"]["files"], 3);
    }

    #[test]
    fn a_store_conflict_keeps_the_profile_and_removes_nothing() {
        let home = temp_home("handover-conflict");
        let roots = Roots::under(&home);
        write_bin(&roots.new_binary_path(), "#!/bin/sh\necho 1.1.560\n");
        write_proven_handover(&roots);
        let profile = roots.phantomchat_user_data_dir();
        let store = profile.join("phantombot");
        fs::create_dir_all(store.join("data")).unwrap();
        fs::write(store.join("data/memory.sqlite"), b"db").unwrap();
        let dest = roots.desktop_engine_root();
        fs::create_dir_all(&dest).unwrap();
        fs::write(dest.join("marker"), b"existing").unwrap();

        let out = execute(&roots, &s(&[]), now());
        assert_eq!(out.code, 0, "{}", out.stderr);
        assert!(
            out.stdout.contains("PhantomChat profile kept")
                && out.stdout.contains("already exists"),
            "{}",
            out.stdout
        );
        assert!(profile.is_dir(), "the profile stays");
        assert!(
            store.join("data/memory.sqlite").is_file(),
            "the store stays"
        );
        assert_eq!(fs::read(dest.join("marker")).unwrap(), b"existing");

        let out = execute(&roots, &s(&["--json"]), now());
        let v: Value = serde_json::from_str(&out.stdout).unwrap();
        assert_eq!(v["handover"]["state"], "storeConflict");
        assert_eq!(v["handover"]["from"], store.display().to_string());
        assert_eq!(v["handover"]["to"], dest.display().to_string());
    }

    #[test]
    fn an_unproven_handover_keeps_the_profile_and_names_the_keys() {
        let home = temp_home("handover-kept");
        let roots = Roots::under(&home);
        write_bin(&roots.new_binary_path(), "#!/bin/sh\necho 1.1.560\n");
        // The profile holds an encrypted key but the vault does not: not proven.
        let profile = roots.phantomchat_user_data_dir();
        fs::create_dir_all(&profile).unwrap();
        fs::write(
            profile.join("decision-model.json"),
            "{\"key\":\"ZW5jcnlwdGVk\"}",
        )
        .unwrap();

        let out = execute(&roots, &s(&[]), now());
        assert_eq!(out.code, 0, "{}", out.stderr);
        assert!(
            out.stdout.contains("PhantomChat profile kept"),
            "{}",
            out.stdout
        );
        assert!(profile.is_dir(), "an unproven profile is never removed");

        let dry = execute(&roots, &s(&["--dry-run"]), now());
        assert!(
            dry.stdout.contains("hand-over not proven"),
            "{}",
            dry.stdout
        );
        let dry_json = execute(&roots, &s(&["--dry-run", "--json"]), now());
        let v: Value = serde_json::from_str(&dry_json.stdout).unwrap();
        assert_eq!(v["handover"]["state"], "notProven");
    }

    #[test]
    fn a_host_without_phantomchat_prints_no_handover_line() {
        let home = temp_home("handover-none");
        let roots = Roots::under(&home);
        write_bin(&roots.new_binary_path(), "#!/bin/sh\necho 1.1.560\n");

        let out = execute(&roots, &s(&[]), now());
        assert_eq!(out.code, 0, "{}", out.stderr);
        assert!(!out.stdout.contains("PhantomChat"), "{}", out.stdout);
        let dry = execute(&roots, &s(&["--dry-run", "--json"]), now());
        let v: Value = serde_json::from_str(&dry.stdout).unwrap();
        assert_eq!(v["handover"]["state"], "noProfile");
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

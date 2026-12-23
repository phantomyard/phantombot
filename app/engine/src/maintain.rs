//! `phantombot update | fix-signing | backfill-identity` (src/cli/{update,
//! fix-signing,backfill-identity}.ts, R7): the MAINTAIN command trees.
//!
//! Only the help, usage errors and parser are ported here; the action itself
//! (fetching and swapping a release, the macOS code-signing identity and the
//! identity file backfill) stays on the TypeScript engine until its backend is
//! ported, so each run handler hands over. Behind
//! `PHANTOMYARD_CONTRACT_ROUTE=maintain` until R9.

use std::path::Path;

use crate::cli::{self, ArgDef, ArgKind, CommandDef, Parent, Parsed};
use crate::mac_signing::{fix_signing, FixSigningOptions, ProcessCommandRunner};
use crate::persona_backfill::PersonaBackfillResult;
use crate::version;

/// A run the native side declines (the update, signing and identity writers
/// are not ported yet): the TypeScript engine answers that one.
const HAND_OVER: i32 = i32::MIN;

const UPDATE_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "check",
        kind: ArgKind::Boolean,
        required: false,
        description: "Print whether an update is available without installing. Exit code 2 if available, 0 if up to date.",
        default: Some("false"),
        alias: None,
    },
    ArgDef {
        name: "force",
        kind: ArgKind::Boolean,
        required: false,
        description: "Skip the install confirmation (use from cron).",
        default: Some("false"),
        alias: None,
    },
    ArgDef {
        name: "restart",
        kind: ArgKind::Boolean,
        required: false,
        description: "Restart phantombot.service after installing. Useful with --force for unattended updates.",
        default: Some("false"),
        alias: None,
    },
];

const BACKFILL_IDENTITY_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "persona",
        kind: ArgKind::String,
        required: false,
        description: "Limit to a single persona (default: all personas).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "dry-run",
        kind: ArgKind::Boolean,
        required: false,
        description: "Report what would change without writing anything.",
        default: Some("false"),
        alias: None,
    },
];

const UPDATE: CommandDef = CommandDef {
    name: "update",
    description:
        "Fetch the latest release, verify its SHA256, swap the binary, optionally restart.",
    args: UPDATE_ARGS,
    subcommands: &[],
    run: Some(update_run),
};

/// `phantombot update` (src/cli/update.ts): the ported `update/action.rs`
/// flow against the production host in `update/host.rs`.
fn update_run(p: &Parsed) -> i32 {
    let input = crate::update::action::RunUpdateInput {
        check: p.truthy("check"),
        force: p.truthy("force"),
        restart: p.truthy("restart"),
    };
    let mut host = crate::update::host::SystemUpdateHost::new();
    crate::update::action::run_update(&input, &mut host)
}

const FIX_SIGNING: CommandDef = CommandDef {
    name: "fix-signing",
    description:
        "macOS: install a stable signing identity so permissions stop re-prompting after updates.",
    args: &[],
    subcommands: &[],
    run: Some(fix_signing_run),
};

const BACKFILL_IDENTITY: CommandDef = CommandDef {
    name: "backfill-identity",
    description:
        "Fill gaps in every persona's SOUL.md and IDENTITY.md. Never overwrites; idempotent.",
    args: BACKFILL_IDENTITY_ARGS,
    subcommands: &[],
    run: Some(backfill_identity_run),
};

/// `describe(r)` from `src/cli/backfill-identity.ts`.
fn describe(r: &PersonaBackfillResult) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if r.wrote_soul {
        parts.push("SOUL.md");
    }
    if r.wrote_identity_stub {
        parts.push("IDENTITY.md (stub)");
    }
    if parts.is_empty() {
        format!("{}: already complete", r.name)
    } else {
        format!("{}: wrote {}", r.name, parts.join(" + "))
    }
}

/// `planPersonaDir` — the dry-run variant: report what WOULD be written
/// without touching disk.
fn plan_persona_dir(name: &str, dir: &Path) -> PersonaBackfillResult {
    let has_facts = dir.join("BOOT.md").exists() || dir.join("IDENTITY.md").exists();
    PersonaBackfillResult {
        name: name.to_string(),
        wrote_soul: !dir.join("SOUL.md").exists(),
        wrote_identity_stub: !has_facts,
    }
}

/// `runBackfillIdentity` — return `None` when the native side declines
/// (config load / I/O failure) so TypeScript answers it, else the exit code.
fn backfill_identity_run(p: &Parsed) -> i32 {
    let Ok(cfg) = crate::config::load(None) else {
        return HAND_OVER;
    };
    let persona = p.truthy_text("persona");
    let dry_run = p.truthy("dry-run");
    let names = crate::persona_default::list_persona_dirs(&cfg);
    if let Some(name) = &persona {
        if !names.contains(name) {
            eprintln!(
                "persona '{name}' not found under {}",
                cfg.personas_dir.display()
            );
            return 2;
        }
    }

    let mut results: Vec<PersonaBackfillResult> = Vec::new();
    if dry_run {
        let targets: Vec<String> = match &persona {
            Some(name) => vec![name.clone()],
            None => names,
        };
        for name in &targets {
            results.push(plan_persona_dir(name, &cfg.personas_dir.join(name)));
        }
    } else if let Some(name) = &persona {
        match crate::persona_backfill::backfill_persona_dir(name, &cfg.personas_dir.join(name)) {
            Ok(r) => results.push(r),
            Err(_) => return HAND_OVER,
        }
    } else {
        match crate::persona_backfill::backfill_all_personas(&cfg) {
            Ok(r) => results = r,
            Err(_) => return HAND_OVER,
        }
    }

    let changed = results
        .iter()
        .filter(|r| r.wrote_soul || r.wrote_identity_stub)
        .count();
    for r in &results {
        println!("  {}", describe(r));
    }
    println!(
        "{}",
        summary_line(dry_run, changed, results.len() - changed)
    );
    0
}

/// The `backfill:` summary line, byte-for-byte with `runBackfillIdentity`.
/// Note the TS template leaves a double space in the non-dry-run case
/// (`${dryRun ? "would be" : ""} updated`), which this preserves.
fn summary_line(dry_run: bool, changed: usize, unchanged: usize) -> String {
    format!(
        "{}backfill: {changed} persona(s) {} updated, {unchanged} already complete",
        if dry_run { "[dry-run] " } else { "" },
        if dry_run { "would be" } else { "" },
    )
}

/// `FixSigningResult` slice `runFixSigning` prints (`{ ok, message }`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FixSigningOutcome {
    pub ok: bool,
    pub message: String,
}

/// `runFixSigning` (src/cli/fix-signing.ts) with its test seams: the platform
/// string, the binary path and the signing step are injected so tests drive
/// every branch without a Mac. `apply` returns `None` when the vault cannot be
/// opened, which hands the action over to TypeScript.
fn run_fix_signing(
    proc_platform: &str,
    bin_path: &str,
    apply: &mut dyn FnMut(&str) -> Option<FixSigningOutcome>,
    out: &mut dyn FnMut(&str),
    err: &mut dyn FnMut(&str),
) -> i32 {
    if proc_platform != "darwin" {
        out("fix-signing is macOS-only — there's no TCC permission nagging to fix on this platform. Nothing to do.\n");
        return 0;
    }
    if !crate::binary_identity::is_phantombot_binary(bin_path) {
        err("fix-signing must run against the installed phantombot binary, not 'bun src/index.ts'. Install a release binary first.\n");
        return 1;
    }
    out("Setting up a stable code-signing identity for phantombot…\n");
    let Some(result) = apply(bin_path) else {
        return HAND_OVER;
    };
    if result.ok {
        out(&format!("✅ {}\n", result.message));
        return 0;
    }
    err(&format!(
        "⚠️  {}\nNothing was broken — you can retry with 'phantombot fix-signing'. If it keeps failing, the fallback is Full Disk Access in System Settings → Privacy & Security (you'll just be re-prompted after each update).\n",
        result.message
    ));
    1
}

/// The production signing step: open the target persona's vault (the same
/// `resolvePersona` order as `resolveVaultPersonaDir`) and run the idempotent
/// `fix_signing` against the current binary.
fn apply_fix_signing(bin_path: &str) -> Option<FixSigningOutcome> {
    apply_fix_signing_for(None, bin_path)
}

/// [`apply_fix_signing`] for an explicit persona — `/update resign` carries
/// the persona whose chat typed it. `None` = the vault could not be opened.
pub(crate) fn apply_fix_signing_for(
    persona: Option<&str>,
    bin_path: &str,
) -> Option<FixSigningOutcome> {
    let host = crate::vault::resolve::host()?;
    let mut vault = host.target(persona)?;
    let mut runner = ProcessCommandRunner;
    let result = fix_signing(FixSigningOptions {
        runner: &mut runner,
        vault: &mut vault,
        bin_path: std::path::PathBuf::from(bin_path),
        home: None,
        timeout_ms: None,
    });
    Some(FixSigningOutcome {
        ok: result.ok,
        message: result.message,
    })
}

/// [`run_fix_signing`] with the vault-open hand-over turned into `Err` (the
/// TypeScript `runFixSigning` rejects when the vault cannot be opened; the
/// `/update resign` dispatcher surfaces that as a failed command).
pub(crate) fn run_fix_signing_capture(
    proc_platform: &str,
    bin_path: &str,
    apply: &mut dyn FnMut(&str) -> Option<FixSigningOutcome>,
    out: &mut dyn FnMut(&str),
    err: &mut dyn FnMut(&str),
) -> Result<i32, String> {
    let code = run_fix_signing(proc_platform, bin_path, apply, out, err);
    if code == HAND_OVER {
        return Err("fix-signing: could not open the persona vault".to_string());
    }
    Ok(code)
}

fn fix_signing_run(_p: &Parsed) -> i32 {
    // `process.platform` is "darwin" where Rust's `cfg(target_os)` says
    // "macos"; expose the Node name so the shared seam reads the same.
    let proc_platform = if cfg!(target_os = "macos") {
        "darwin"
    } else {
        std::env::consts::OS
    };
    let bin_path = std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(str::to_owned))
        .unwrap_or_default();
    let mut out = |s: &str| print!("{s}");
    let mut err = |s: &str| eprint!("{s}");
    run_fix_signing(
        proc_platform,
        &bin_path,
        &mut apply_fix_signing,
        &mut out,
        &mut err,
    )
}

/// `update | fix-signing | backfill-identity` (the command name, then its
/// arguments). `None` when the action itself must be answered by TypeScript.
pub fn run(command: &str, args: &[String]) -> Option<i32> {
    let cmd: &'static CommandDef = match command {
        "update" => &UPDATE,
        "fix-signing" => &FIX_SIGNING,
        "backfill-identity" => &BACKFILL_IDENTITY,
        _ => return None,
    };
    let code = cli::run_command(
        cmd,
        args,
        Some(Parent {
            name: "phantombot",
            version: Some(version::VERSION),
        }),
    );
    if code == HAND_OVER {
        None
    } else {
        Some(code)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_maintain_commands_are_the_three_upkeep_entries() {
        assert_eq!(UPDATE.name, "update");
        assert_eq!(FIX_SIGNING.name, "fix-signing");
        assert_eq!(BACKFILL_IDENTITY.name, "backfill-identity");
    }

    #[test]
    fn update_takes_three_false_defaulted_switches() {
        assert_eq!(UPDATE_ARGS.len(), 3);
        assert!(UPDATE_ARGS.iter().all(|a| a.kind == ArgKind::Boolean));
        assert!(UPDATE_ARGS.iter().all(|a| a.default == Some("false")));
        assert!(FIX_SIGNING.args.is_empty());
    }

    #[test]
    fn backfill_identity_takes_a_persona_and_dry_run() {
        assert_eq!(BACKFILL_IDENTITY_ARGS.len(), 2);
        assert_eq!(BACKFILL_IDENTITY_ARGS[0].kind, ArgKind::String);
        assert_eq!(BACKFILL_IDENTITY_ARGS[0].default, None);
        assert_eq!(BACKFILL_IDENTITY_ARGS[1].kind, ArgKind::Boolean);
        assert_eq!(BACKFILL_IDENTITY_ARGS[1].default, Some("false"));
    }

    #[test]
    fn an_unknown_name_hands_over() {
        assert_eq!(run("bogus", &[]), None);
    }

    #[test]
    fn backfill_describe_matches_the_typescript_lines() {
        let both = PersonaBackfillResult {
            name: "willem".into(),
            wrote_soul: true,
            wrote_identity_stub: true,
        };
        assert_eq!(
            describe(&both),
            "willem: wrote SOUL.md + IDENTITY.md (stub)"
        );
        let soul = PersonaBackfillResult {
            name: "willem".into(),
            wrote_soul: true,
            wrote_identity_stub: false,
        };
        assert_eq!(describe(&soul), "willem: wrote SOUL.md");
        let stub = PersonaBackfillResult {
            name: "willem".into(),
            wrote_soul: false,
            wrote_identity_stub: true,
        };
        assert_eq!(describe(&stub), "willem: wrote IDENTITY.md (stub)");
        let done = PersonaBackfillResult {
            name: "done".into(),
            wrote_soul: false,
            wrote_identity_stub: false,
        };
        assert_eq!(describe(&done), "done: already complete");
    }

    #[test]
    fn backfill_summary_line_matches_the_typescript_bytes() {
        assert_eq!(
            summary_line(false, 2, 1),
            "backfill: 2 persona(s)  updated, 1 already complete"
        );
        assert_eq!(
            summary_line(true, 2, 1),
            "[dry-run] backfill: 2 persona(s) would be updated, 1 already complete"
        );
        assert_eq!(
            summary_line(false, 0, 3),
            "backfill: 0 persona(s)  updated, 3 already complete"
        );
    }

    #[test]
    fn backfill_plan_reports_gaps_without_writing() {
        let dir = std::env::temp_dir().join(format!(
            "pbot-maintain-plan-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(
            plan_persona_dir("naked", &dir),
            PersonaBackfillResult {
                name: "naked".into(),
                wrote_soul: true,
                wrote_identity_stub: true,
            }
        );
        std::fs::write(dir.join("BOOT.md"), "legacy").unwrap();
        assert_eq!(
            plan_persona_dir("naked", &dir),
            PersonaBackfillResult {
                name: "naked".into(),
                wrote_soul: true,
                wrote_identity_stub: false,
            }
        );
        std::fs::write(dir.join("SOUL.md"), "soul").unwrap();
        assert_eq!(
            plan_persona_dir("done", &dir),
            PersonaBackfillResult {
                name: "done".into(),
                wrote_soul: false,
                wrote_identity_stub: false,
            }
        );
        // A dry-run plan never touches disk.
        assert!(!dir.join("IDENTITY.md").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn run_with(
        platform: &str,
        bin: &str,
        outcome: Option<FixSigningOutcome>,
    ) -> (i32, String, String, Vec<String>) {
        let mut seen: Vec<String> = Vec::new();
        let mut apply = |bp: &str| {
            seen.push(bp.to_string());
            outcome.clone()
        };
        let mut out = String::new();
        let mut err = String::new();
        let code = run_fix_signing(
            platform,
            bin,
            &mut apply,
            &mut |s| out.push_str(s),
            &mut |s| err.push_str(s),
        );
        (code, out, err, seen)
    }

    #[test]
    fn non_macos_is_a_friendly_noop() {
        let (code, out, err, seen) = run_with("linux", "/usr/bin/phantombot", None);
        assert_eq!(code, 0);
        assert_eq!(
            out,
            "fix-signing is macOS-only — there's no TCC permission nagging to fix on this platform. Nothing to do.\n"
        );
        assert!(err.is_empty());
        assert!(seen.is_empty(), "never signs off macOS");
    }

    #[test]
    fn a_dev_run_binary_is_refused() {
        let bin = "/usr/local/bin/bun";
        let (code, out, err, seen) = run_with(
            "darwin",
            bin,
            Some(FixSigningOutcome {
                ok: true,
                message: "never reached".into(),
            }),
        );
        assert_eq!(code, 1);
        assert!(out.is_empty());
        assert_eq!(
            err,
            "fix-signing must run against the installed phantombot binary, not 'bun src/index.ts'. Install a release binary first.\n"
        );
        assert!(seen.is_empty());
    }

    #[test]
    fn success_prints_the_tick_and_exits_zero() {
        let bin = "/usr/local/bin/phantombot";
        let (code, out, err, seen) = run_with(
            "darwin",
            bin,
            Some(FixSigningOutcome {
                ok: true,
                message: "signed with phantombot-codesign".into(),
            }),
        );
        assert_eq!(code, 0);
        assert_eq!(
            out,
            "Setting up a stable code-signing identity for phantombot…\n✅ signed with phantombot-codesign\n"
        );
        assert!(err.is_empty());
        assert_eq!(seen, vec![bin.to_string()]);
    }

    #[test]
    fn failure_prints_the_warning_and_fallback() {
        let (code, out, err, _seen) = run_with(
            "darwin",
            "/opt/phantombot",
            Some(FixSigningOutcome {
                ok: false,
                message: "codesign failed — restored the binary".into(),
            }),
        );
        assert_eq!(code, 1);
        assert_eq!(
            out,
            "Setting up a stable code-signing identity for phantombot…\n"
        );
        assert_eq!(
            err,
            "⚠️  codesign failed — restored the binary\nNothing was broken — you can retry with 'phantombot fix-signing'. If it keeps failing, the fallback is Full Disk Access in System Settings → Privacy & Security (you'll just be re-prompted after each update).\n"
        );
    }

    #[test]
    fn an_unopenable_vault_hands_over_to_typescript() {
        let (code, out, err, seen) = run_with("darwin", "/opt/phantombot", None);
        assert_eq!(code, HAND_OVER);
        assert_eq!(
            out,
            "Setting up a stable code-signing identity for phantombot…\n"
        );
        assert!(err.is_empty());
        assert_eq!(seen, vec!["/opt/phantombot".to_string()]);
    }
}

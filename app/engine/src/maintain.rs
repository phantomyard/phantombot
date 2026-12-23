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

fn hand_over(_a: &Parsed) -> i32 {
    HAND_OVER
}

const UPDATE: CommandDef = CommandDef {
    name: "update",
    description:
        "Fetch the latest release, verify its SHA256, swap the binary, optionally restart.",
    args: UPDATE_ARGS,
    subcommands: &[],
    run: Some(hand_over),
};

const FIX_SIGNING: CommandDef = CommandDef {
    name: "fix-signing",
    description:
        "macOS: install a stable signing identity so permissions stop re-prompting after updates.",
    args: &[],
    subcommands: &[],
    run: Some(hand_over),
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
            eprint!(
                "persona '{name}' not found under {}\n",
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
}

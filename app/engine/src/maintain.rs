//! `phantombot update | fix-signing | backfill-identity` (src/cli/{update,
//! fix-signing,backfill-identity}.ts, R7): the MAINTAIN command trees.
//!
//! Only the help, usage errors and parser are ported here; the action itself
//! (fetching and swapping a release, the macOS code-signing identity and the
//! identity file backfill) stays on the TypeScript engine until its backend is
//! ported, so each run handler hands over. Behind
//! `PHANTOMYARD_CONTRACT_ROUTE=maintain` until R9.

use crate::cli::{self, ArgDef, ArgKind, CommandDef, Parent, Parsed};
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
    run: Some(hand_over),
};

const BACKFILL_IDENTITY: CommandDef = CommandDef {
    name: "backfill-identity",
    description:
        "Fill gaps in every persona's SOUL.md and IDENTITY.md. Never overwrites; idempotent.",
    args: BACKFILL_IDENTITY_ARGS,
    subcommands: &[],
    run: Some(hand_over),
};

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
}

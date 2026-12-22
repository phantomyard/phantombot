//! `phantombot tick` (src/cli/tick.ts, R7): the help and usage of the tick
//! command.
//!
//! `tick` is the one command whose action already runs natively (R4's
//! `tasks::tick_entry`), so unlike the other R7 trees there is no hand-over:
//! this module answers `--help`/`-h` with citty's usage and leaves every
//! parsed form — `tick`, `tick --run-task <id>` and any unknown flag the
//! parser lets through — to the tick entry, exactly as before.
//!
//! Behind `PHANTOMYARD_CONTRACT_ROUTE=tick` until R9 (app/PLAN.md).

use crate::cli::{self, ArgDef, ArgKind, CommandDef, Parent, Parsed};
use crate::version;

/// Returned by [`TICK`]'s run handler when the command is for the tick entry
/// itself: `check` turns it into `None`.
const PROCEED: i32 = i32::MIN;

fn proceed(_a: &Parsed) -> i32 {
    PROCEED
}

const TICK_ARGS: &[ArgDef] = &[ArgDef {
    name: "run-task",
    kind: ArgKind::String,
    required: false,
    description:
        "INTERNAL (issue #631): run one already-claimed task in this process. Tick dispatches agent wakes as detached children with this flag; it is not for interactive use.",
    default: None,
    alias: None,
}];

/// `phantombot tick`'s citty tree (src/cli/tick.ts).
pub const TICK: CommandDef = CommandDef {
    name: "tick",
    description: "Fire the scheduled tasks that are due. Runs every minute; safe to run by hand.",
    args: TICK_ARGS,
    subcommands: &[],
    run: Some(proceed),
};

/// `tick`'s arguments: `Some(code)` for help (`0`) and a usage error; `None`
/// when the command is for the tick entry to run.
pub fn check(args: &[String]) -> Option<i32> {
    let code = cli::run_command(
        &TICK,
        args,
        Some(Parent {
            name: "phantombot",
            version: Some(version::VERSION),
        }),
    );
    if code == PROCEED {
        None
    } else {
        Some(code)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn tick_is_the_single_command_with_its_run_task_flag() {
        assert_eq!(TICK.name, "tick");
        assert_eq!(TICK_ARGS.len(), 1);
        assert_eq!(TICK_ARGS[0].name, "run-task");
        assert_eq!(TICK_ARGS[0].kind, ArgKind::String);
        assert!(!TICK_ARGS[0].required);
        assert!(TICK_ARGS[0].default.is_none());
        assert!(TICK.subcommands.is_empty());
    }

    #[test]
    fn plain_forms_go_to_the_tick_entry() {
        assert_eq!(check(&raw(&[])), None);
        assert_eq!(check(&raw(&["--run-task", "42"])), None);
        assert_eq!(check(&raw(&["--run-task=42"])), None);
    }

    #[test]
    fn help_is_answered_here() {
        assert_eq!(check(&raw(&["--help"])), Some(0));
        assert_eq!(check(&raw(&["-h"])), Some(0));
        // help wins even behind an unknown flag
        assert_eq!(check(&raw(&["--bogus", "--help"])), Some(0));
    }
}

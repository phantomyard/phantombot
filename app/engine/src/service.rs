//! `phantombot logs | start | stop | restart` (src/cli/{logs,start,stop,
//! restart}.ts, R7): the service command trees.
//!
//! Only the help, usage errors and parser are ported here; the action itself
//! (spawning the log tailer, driving the host service manager through the
//! platform router) stays on the TypeScript engine until its backend is
//! ported, so each run handler hands over. Behind
//! `PHANTOMYARD_CONTRACT_ROUTE=service` until R9.

use crate::cli::{self, ArgDef, ArgKind, CommandDef, Parent, Parsed};
use crate::version;

/// A run the native side declines (the host service manager and the log
/// tailer are not ported yet): the TypeScript engine answers that one.
const HAND_OVER: i32 = i32::MIN;

const LOGS_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "follow",
        kind: ArgKind::Boolean,
        required: false,
        description: "Stream new lines as they arrive. Use --no-follow to print and exit.",
        default: Some("true"),
        alias: None,
    },
    ArgDef {
        name: "lines",
        kind: ArgKind::String,
        required: false,
        description: "How many trailing lines to show before following.",
        default: Some("50"),
        alias: None,
    },
];

fn hand_over(_a: &Parsed) -> i32 {
    HAND_OVER
}

const LOGS: CommandDef = CommandDef {
    name: "logs",
    description: "Tail service logs. Follows by default; `--no-follow` prints and exits.",
    args: LOGS_ARGS,
    subcommands: &[],
    run: Some(hand_over),
};

const START: CommandDef = CommandDef {
    name: "start",
    description: "Start the installed background service.",
    args: &[],
    subcommands: &[],
    run: Some(hand_over),
};

const STOP: CommandDef = CommandDef {
    name: "stop",
    description: "Stop the background service; it stays down until `phantombot start`.",
    args: &[],
    subcommands: &[],
    run: Some(hand_over),
};

const RESTART: CommandDef = CommandDef {
    name: "restart",
    description: "Restart the installed background service.",
    args: &[],
    subcommands: &[],
    run: Some(hand_over),
};

/// `logs | start | stop | restart` (the command name, then its arguments).
/// `None` when the action itself must be answered by TypeScript.
pub fn run(command: &str, args: &[String]) -> Option<i32> {
    let cmd: &'static CommandDef = match command {
        "logs" => &LOGS,
        "start" => &START,
        "stop" => &STOP,
        "restart" => &RESTART,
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
    fn the_service_commands_are_the_four_lifecycle_entries() {
        assert_eq!(LOGS.name, "logs");
        assert_eq!(START.name, "start");
        assert_eq!(STOP.name, "stop");
        assert_eq!(RESTART.name, "restart");
    }

    #[test]
    fn logs_takes_follow_defaulting_true_and_lines_defaulting_50() {
        assert_eq!(LOGS_ARGS.len(), 2);
        assert_eq!(LOGS_ARGS[0].kind, ArgKind::Boolean);
        assert_eq!(LOGS_ARGS[0].default, Some("true"));
        assert_eq!(LOGS_ARGS[1].kind, ArgKind::String);
        assert_eq!(LOGS_ARGS[1].default, Some("50"));
        assert!(START.args.is_empty() && STOP.args.is_empty() && RESTART.args.is_empty());
    }

    #[test]
    fn an_unknown_name_hands_over() {
        assert_eq!(run("bogus", &[]), None);
    }
}

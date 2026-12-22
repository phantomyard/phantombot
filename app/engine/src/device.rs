//! `phantombot device` (src/cli/device.ts, R7): the PhantomChat local-tools
//! command tree (`device list`, `device call`).
//!
//! Only the help, usage errors and parser are ported here; the actions
//! themselves (discovering the principal's PCs and running a tool through the
//! PhantomChat app) stay on the TypeScript engine until the transport is
//! ported, so both run handlers hand over. Behind
//! `PHANTOMYARD_CONTRACT_ROUTE=device` until R9.

use crate::cli::{self, ArgDef, ArgKind, CommandDef, Parent, Parsed};
use crate::version;

/// A run the native side declines (the PhantomChat local-tools transport is
/// not ported yet): the TypeScript engine answers that one.
const HAND_OVER: i32 = i32::MIN;

fn hand_over(_a: &Parsed) -> i32 {
    HAND_OVER
}

const PERSONA_HELP: &str = "Persona (default PHANTOMBOT_PERSONA, then the default persona).";

const LIST_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "persona",
        kind: ArgKind::String,
        required: false,
        description: PERSONA_HELP,
        default: None,
        alias: None,
    },
    ArgDef {
        name: "json",
        kind: ArgKind::Boolean,
        required: false,
        description: "Machine-readable output.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "wait",
        kind: ArgKind::String,
        required: false,
        description: "Seconds to wait for answers (default 5).",
        default: None,
        alias: None,
    },
];

const LIST: CommandDef = CommandDef {
    name: "list",
    description: "List the principal's PCs that are online and lending tools.",
    args: LIST_ARGS,
    subcommands: &[],
    run: Some(hand_over),
};

const CALL_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "device",
        kind: ArgKind::Positional,
        required: true,
        description: "Device name or id (from `device list`).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "tool",
        kind: ArgKind::Positional,
        required: true,
        description: "bash | read | write | edit | ls | find | grep",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "args",
        kind: ArgKind::String,
        required: true,
        description: "The tool's arguments as JSON. bash {\"command\", \"timeout\"?}; read {\"path\", \"offset\"?, \"limit\"?}; write {\"path\", \"content\"}; edit {\"path\", \"edits\": [{\"oldText\", \"newText\"}]}; ls {\"path\"?, \"limit\"?}; find {\"pattern\", \"path\"?, \"limit\"?}; grep {\"pattern\", \"path\"?, \"glob\"?, \"ignoreCase\"?, \"literal\"?, \"context\"?, \"limit\"?}.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "timeout",
        kind: ArgKind::String,
        required: false,
        description: "Seconds the tool may run (default 120, max 600).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "group",
        kind: ArgKind::String,
        required: false,
        description: "PhantomChat group id (default: from PHANTOMBOT_CONVERSATION).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "wait",
        kind: ArgKind::String,
        required: false,
        description: "Seconds to wait for the device to answer (default 8).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "persona",
        kind: ArgKind::String,
        required: false,
        description: PERSONA_HELP,
        default: None,
        alias: None,
    },
    ArgDef {
        name: "json",
        kind: ArgKind::Boolean,
        required: false,
        description: "Print the full result as JSON.",
        default: None,
        alias: None,
    },
];

const CALL: CommandDef = CommandDef {
    name: "call",
    description:
        "Run one tool on a device. Tools: bash, read, write, edit, ls, find, grep. Exit 3 = device unavailable.",
    args: CALL_ARGS,
    subcommands: &[],
    run: Some(hand_over),
};

const SUBCOMMANDS: &[CommandDef] = &[LIST, CALL];

const DEVICE: CommandDef = CommandDef {
    name: "device",
    description:
        "Run tools on your principal's PC via the PhantomChat desktop app (needs Local tools ON for this persona there).",
    args: &[],
    subcommands: SUBCOMMANDS,
    run: None,
};

/// `device` (the command name, then its arguments). `None` when the action
/// itself must be answered by TypeScript.
pub fn run(args: &[String]) -> Option<i32> {
    let code = cli::run_command(
        &DEVICE,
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
    fn device_has_list_and_call() {
        assert_eq!(DEVICE.name, "device");
        assert_eq!(DEVICE.subcommands.len(), 2);
        assert_eq!(CALL.args.len(), 8);
        assert!(CALL_ARGS[0].required && CALL_ARGS[1].required && CALL_ARGS[2].required);
    }
}

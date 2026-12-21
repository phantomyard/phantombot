//! `phantombot group` (src/cli/group.ts, R7): the PhantomChat group command
//! tree (`add`, `remove`, `rename`, `post`).
//!
//! Only the help, usage errors and parser are ported here; the action itself
//! (talking to the principal's PhantomChat app, posting through the Nostr
//! transport) stays on the TypeScript engine until its backend is ported, so
//! each run handler hands over. Behind `PHANTOMYARD_CONTRACT_ROUTE=group`
//! until R9.

use crate::cli::{self, ArgDef, ArgKind, CommandDef, Parent, Parsed};
use crate::version;

/// A run the native side declines (the PhantomChat group client is not ported
/// yet): the TypeScript engine answers that one.
const HAND_OVER: i32 = i32::MIN;

fn hand_over(_a: &Parsed) -> i32 {
    HAND_OVER
}

const PERSONA_DESC: &str = "Persona (default PHANTOMBOT_PERSONA, then the default persona).";

const MEMBER_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "member",
        kind: ArgKind::Positional,
        required: true,
        description: "Phantom contact name, npub or hex.",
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
        description: "Seconds to wait for the app's answer (default 20).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "persona",
        kind: ArgKind::String,
        required: false,
        description: PERSONA_DESC,
        default: None,
        alias: None,
    },
    ArgDef {
        name: "json",
        kind: ArgKind::Boolean,
        required: false,
        description: "Print the app's answer as JSON.",
        default: None,
        alias: None,
    },
];

const RENAME_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "title",
        kind: ArgKind::Positional,
        required: true,
        description: "The new title (short).",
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
        description: "Seconds to wait for the app's answer (default 20).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "persona",
        kind: ArgKind::String,
        required: false,
        description: PERSONA_DESC,
        default: None,
        alias: None,
    },
    ArgDef {
        name: "json",
        kind: ArgKind::Boolean,
        required: false,
        description: "Print the app's answer as JSON.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "asked",
        kind: ArgKind::Boolean,
        required: false,
        description:
            "Your principal asked for this rename here: renames a group, or a session a person titled.",
        default: None,
        alias: None,
    },
];

const POST_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "message",
        kind: ArgKind::Positional,
        required: true,
        description: "The exact text to post.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "group",
        kind: ArgKind::String,
        required: false,
        description: "Group id or conversation key (default: this turn's PhantomChat group).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "persona",
        kind: ArgKind::String,
        required: false,
        description: PERSONA_DESC,
        default: None,
        alias: None,
    },
];

const ADD: CommandDef = CommandDef {
    name: "add",
    description: "Add a phantom to this group (never a person). Exit 3 = app offline.",
    args: MEMBER_ARGS,
    subcommands: &[],
    run: Some(hand_over),
};

const REMOVE: CommandDef = CommandDef {
    name: "remove",
    description: "Remove a phantom from this group, yourself included (never a person).",
    args: MEMBER_ARGS,
    subcommands: &[],
    run: Some(hand_over),
};

const RENAME: CommandDef = CommandDef {
    name: "rename",
    description:
        "Retitle this session (never once a person chose its title); with --asked, the group or session your principal asked you to rename.",
    args: RENAME_ARGS,
    subcommands: &[],
    run: Some(hand_over),
};

const POST: CommandDef = CommandDef {
    name: "post",
    description:
        "Post one plain message into the group as this phantom, from outside a turn (what a group-bound task posts on each fire). Trusted turns only. The text is sent as a plain group message: no @, so it wakes nobody.",
    args: POST_ARGS,
    subcommands: &[],
    run: Some(hand_over),
};

const GROUP_SUBCOMMANDS: &[CommandDef] = &[ADD, REMOVE, RENAME, POST];

const GROUP: CommandDef = CommandDef {
    name: "group",
    description:
        "Post into a PhantomChat group, or ask your principal's app to add or remove a phantom or rename this session.",
    args: &[],
    subcommands: GROUP_SUBCOMMANDS,
    run: None,
};

/// `group` (the command name, then its arguments). `None` when the action
/// itself must be answered by TypeScript.
pub fn run(args: &[String]) -> Option<i32> {
    let code = cli::run_command(
        &GROUP,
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
    fn group_has_add_remove_rename_and_post() {
        assert_eq!(GROUP.name, "group");
        let names: Vec<&str> = GROUP.subcommands.iter().map(|c| c.name).collect();
        assert_eq!(names, vec!["add", "remove", "rename", "post"]);
    }

    #[test]
    fn member_commands_take_a_required_member_and_rename_takes_asked() {
        for cmd in [&ADD, &REMOVE] {
            assert_eq!(cmd.args[0].name, "member");
            assert_eq!(cmd.args[0].kind, ArgKind::Positional);
            assert!(cmd.args[0].required);
            assert_eq!(cmd.args.len(), 5);
        }
        assert_eq!(RENAME.args[0].name, "title");
        assert!(RENAME.args[0].required);
        assert_eq!(RENAME.args.len(), 6);
        assert_eq!(RENAME.args[5].name, "asked");
        assert_eq!(RENAME.args[5].kind, ArgKind::Boolean);
    }

    #[test]
    fn post_takes_the_message_positional_and_no_wait_or_json() {
        let names: Vec<&str> = POST.args.iter().map(|a| a.name).collect();
        assert_eq!(names, vec!["message", "group", "persona"]);
        assert!(POST.args[0].required);
        assert_eq!(POST.args[0].kind, ArgKind::Positional);
    }
}

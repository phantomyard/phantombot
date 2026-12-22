//! `phantombot notify` (src/cli/notify.ts, R7): the outbound notify command.
//!
//! Only the help, usage errors and parser are ported here; the action itself
//! (sending to Telegram and PhantomChat) stays on the TypeScript engine until
//! its channels are ported, so the run handler hands over. Behind
//! `PHANTOMYARD_CONTRACT_ROUTE=notify` until R9.

use crate::cli::{self, ArgDef, ArgKind, CommandDef, Parent, Parsed};
use crate::version;

/// A run the native side declines (the channel transports are not ported
/// yet): the TypeScript engine answers that one.
const HAND_OVER: i32 = i32::MIN;

fn hand_over(_a: &Parsed) -> i32 {
    HAND_OVER
}

const NOTIFY_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "message",
        kind: ArgKind::String,
        required: false,
        description: "Text to send via sendMessage.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "voice",
        kind: ArgKind::String,
        required: false,
        description: "Text to synthesize via the configured TTS provider and send as a voice note.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "persona",
        kind: ArgKind::String,
        required: false,
        description: "Which persona's channels to notify (its Telegram bot + phantomchat identity). Default: PHANTOMBOT_PERSONA env, then the default persona. Broadcasts to every authorized owner of each configured channel.",
        default: None,
        alias: None,
    },
];

const NOTIFY: CommandDef = CommandDef {
    name: "notify",
    description: "Send a message to every authorised owner on every configured channel.",
    args: NOTIFY_ARGS,
    subcommands: &[],
    run: Some(hand_over),
};

/// `notify` (the command name, then its arguments). `None` when the action
/// itself must be answered by TypeScript.
pub fn run(args: &[String]) -> Option<i32> {
    let code = cli::run_command(
        &NOTIFY,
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
    fn notify_has_the_three_flags() {
        assert_eq!(NOTIFY.name, "notify");
        assert_eq!(NOTIFY.args.len(), 3);
        assert!(NOTIFY_ARGS
            .iter()
            .all(|a| !a.required && a.kind == ArgKind::String));
    }
}

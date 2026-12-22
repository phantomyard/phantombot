//! `phantombot decision-model` and its deprecated alias `phantombot jev`
//! (src/cli/decision-model.ts, src/cli/jev.ts, R7).
//!
//! Only the help, usage errors and parser are ported here; the interactive
//! wizard stays on the TypeScript engine until its backend is ported, so the
//! run handler hands over. Behind `PHANTOMYARD_CONTRACT_ROUTE=decision-model`
//! until R9.

use crate::cli::{self, ArgDef, ArgKind, CommandDef, Parent, Parsed};
use crate::version;

/// A run the native side declines (the wizard and config writer are not
/// ported yet): the TypeScript engine answers that one.
const HAND_OVER: i32 = i32::MIN;

fn hand_over(_a: &Parsed) -> i32 {
    HAND_OVER
}

const PERSONA_ARGS: &[ArgDef] = &[ArgDef {
    name: "persona",
    kind: ArgKind::String,
    required: false,
    description:
        "Persona to configure the decision model for. Default: PHANTOMBOT_PERSONA env, then the host's default persona.",
    default: None,
    alias: None,
}];

const DECISION_MODEL: CommandDef = CommandDef {
    name: "decision-model",
    description: "Configure the decision model (TypeSafe Jev) that scores the threat judge.",
    args: PERSONA_ARGS,
    subcommands: &[],
    run: Some(hand_over),
};

const JEV: CommandDef = CommandDef {
    name: "jev",
    description: "Deprecated alias for `phantombot decision-model`.",
    args: PERSONA_ARGS,
    subcommands: &[],
    run: Some(hand_over),
};

/// `decision-model | jev` (the command name, then its arguments). `None` when
/// the action itself must be answered by TypeScript.
pub fn run(command: &str, args: &[String]) -> Option<i32> {
    let cmd: &'static CommandDef = match command {
        "decision-model" => &DECISION_MODEL,
        "jev" => &JEV,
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
    fn both_names_carry_the_single_persona_argument() {
        assert_eq!(DECISION_MODEL.name, "decision-model");
        assert_eq!(JEV.name, "jev");
        assert_eq!(DECISION_MODEL.args.len(), 1);
        assert_eq!(DECISION_MODEL.args[0].name, "persona");
        assert_eq!(JEV.args.len(), 1);
        assert_eq!(JEV.args[0].kind, ArgKind::String);
    }

    #[test]
    fn an_unknown_name_hands_over() {
        assert_eq!(run("bogus", &[]), None);
    }
}

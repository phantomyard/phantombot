//! `phantombot doctor | persona | run` (src/cli/{doctor,persona,persona-new,
//! run}.ts, R7): the lifecycle command trees.
//!
//! Only the help, usage errors and parser are ported here; the actions
//! themselves (the health report and repair, persona creation/import/switch
//! and the foreground run loop) stay on the TypeScript engine until their
//! backends are ported, so each run handler hands over. Behind
//! `PHANTOMYARD_CONTRACT_ROUTE=lifecycle` until R9.
//!
//! `persona new` is not a citty subcommand (see persona.ts): the TypeScript
//! command dispatches it by hand, and `persona new --help` renders the `new`
//! command on its own (no `phantombot` parent). The native port mirrors that.

use crate::cli::{self, ArgDef, ArgKind, CommandDef, Parent, Parsed};
use crate::version;

/// A run the native side declines (none of these backends is ported yet): the
/// TypeScript engine answers that one.
const HAND_OVER: i32 = i32::MIN;

fn hand_over(_a: &Parsed) -> i32 {
    HAND_OVER
}

const DOCTOR_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "persona",
        kind: ArgKind::String,
        required: false,
        description:
            "Persona name (default: PHANTOMBOT_PERSONA env, then the configured default persona).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "repair",
        kind: ArgKind::Boolean,
        required: false,
        description:
            "Repair drifted systemd units, timers, the Pi extension and editor connectors. Pass --no-repair to only report.",
        default: Some("true"),
        alias: None,
    },
    ArgDef {
        name: "json",
        kind: ArgKind::Boolean,
        required: false,
        description: "Emit the report as JSON (for schedulers / scripts).",
        default: Some("false"),
        alias: None,
    },
];

const PERSONA_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "name",
        kind: ArgKind::Positional,
        required: false,
        description: "Switch default persona to <name>. Mutually exclusive with --import.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "import",
        kind: ArgKind::String,
        required: false,
        description:
            "Import a persona directory (OpenClaw or phantombot-shaped) non-interactively.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "as",
        kind: ArgKind::String,
        required: false,
        description:
            "Target persona name when importing. Default: basename of the source directory.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "no-telegram",
        kind: ArgKind::Boolean,
        required: false,
        description: "Skip the OpenClaw Telegram config sniff at ~/.openclaw/openclaw.json.",
        default: Some("false"),
        alias: None,
    },
    ArgDef {
        name: "yes",
        kind: ArgKind::Boolean,
        required: false,
        description:
            "Confirm a default-persona switch without prompting (non-interactive consent).",
        default: Some("false"),
        alias: None,
    },
];

const PERSONA_NEW_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "name",
        kind: ArgKind::Positional,
        required: true,
        description: "Persona name (lowercase, no spaces).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "harness",
        kind: ArgKind::String,
        required: false,
        description: "Harness to think with: claude, codex or pi.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "autostart",
        kind: ArgKind::Boolean,
        required: false,
        description: "Start this persona's channels at boot.",
        default: Some("false"),
        alias: None,
    },
    ArgDef {
        name: "default",
        kind: ArgKind::Boolean,
        required: false,
        description: "Make this the default persona. Moves ownership of /update and /restart.",
        default: Some("false"),
        alias: None,
    },
    ArgDef {
        name: "identity",
        kind: ArgKind::String,
        required: false,
        description: "One-line description: \"a senior engineer who…\".",
        default: None,
        alias: None,
    },
];

const RUN_ARGS: &[ArgDef] = &[ArgDef {
    name: "if-not-running",
    kind: ArgKind::Boolean,
    required: false,
    description: "Exit successfully when another phantombot run already holds the lock (for supervisor keep-alive tasks).",
    default: Some("false"),
    alias: None,
}];

const DOCTOR: CommandDef = CommandDef {
    name: "doctor",
    description:
        "Report memory, channel, timer and harness health. Repairs nothing; the nightly sweep does.",
    args: DOCTOR_ARGS,
    subcommands: &[],
    run: Some(hand_over),
};

const PERSONA: CommandDef = CommandDef {
    name: "persona",
    description:
        "Create, import, list or switch personas. With no arguments it opens the persona TUI.",
    args: PERSONA_ARGS,
    subcommands: &[],
    run: Some(hand_over),
};

const PERSONA_NEW: CommandDef = CommandDef {
    name: "new",
    description:
        "Create a persona non-interactively. Does not become the default unless --default is passed.",
    args: PERSONA_NEW_ARGS,
    subcommands: &[],
    run: Some(hand_over),
};

const RUN: CommandDef = CommandDef {
    name: "run",
    description: "Run in the foreground: channels and harness loop. Ctrl-C to stop.",
    args: RUN_ARGS,
    subcommands: &[],
    run: Some(hand_over),
};

/// `doctor | persona | run` (the command name, then its arguments). `None`
/// when the action itself must be answered by TypeScript.
pub fn run(command: &str, args: &[String]) -> Option<i32> {
    let cmd: &'static CommandDef = match command {
        "doctor" => &DOCTOR,
        "persona" => {
            // persona.ts: `new` is dispatched by hand before citty runs, and
            // its help is `showUsage(personaNewCmd)` with no parent.
            if args.first().map(String::as_str) == Some("new") {
                let rest = &args[1..];
                if rest.iter().any(|a| a == "--help" || a == "-h") {
                    cli::show_usage(&PERSONA_NEW, None);
                    return Some(0);
                }
                return None;
            }
            &PERSONA
        }
        "run" => &RUN,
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

    fn raw(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn doctor_repairs_by_default_and_can_be_disabled() {
        assert_eq!(DOCTOR.name, "doctor");
        assert_eq!(DOCTOR_ARGS.len(), 3);
        assert_eq!(DOCTOR_ARGS[1].name, "repair");
        assert_eq!(DOCTOR_ARGS[1].default, Some("true"));
        let parsed = cli::parse_args(&raw(&["--no-repair", "--json"]), DOCTOR_ARGS).unwrap();
        assert!(!parsed.truthy("repair"));
        assert!(parsed.truthy("json"));
        let parsed = cli::parse_args(&raw(&[]), DOCTOR_ARGS).unwrap();
        assert!(parsed.truthy("repair"));
        assert!(!parsed.truthy("json"));
    }

    #[test]
    fn persona_carries_its_positional_and_import_flags() {
        assert_eq!(PERSONA.name, "persona");
        assert_eq!(PERSONA_ARGS.len(), 5);
        assert!(PERSONA_ARGS[0].kind == ArgKind::Positional);
        assert!(!PERSONA_ARGS[0].required);
        assert_eq!(PERSONA_ARGS[3].name, "no-telegram");
        let parsed =
            cli::parse_args(&raw(&["kai", "--import", "/tmp/x", "--yes"]), PERSONA_ARGS).unwrap();
        assert_eq!(parsed.text("name").as_deref(), Some("kai"));
        assert_eq!(parsed.text("import").as_deref(), Some("/tmp/x"));
        assert!(parsed.truthy("yes"));
        assert!(!parsed.truthy("no-telegram"));
    }

    #[test]
    fn persona_new_requires_a_name_and_defaults_its_switches_off() {
        assert_eq!(PERSONA_NEW.name, "new");
        assert_eq!(PERSONA_NEW_ARGS.len(), 5);
        assert!(PERSONA_NEW_ARGS[0].required);
        assert!(cli::parse_args(&raw(&[]), PERSONA_NEW_ARGS).is_err());
        let parsed =
            cli::parse_args(&raw(&["kai", "--harness", "claude"]), PERSONA_NEW_ARGS).unwrap();
        assert_eq!(parsed.text("name").as_deref(), Some("kai"));
        assert_eq!(parsed.text("harness").as_deref(), Some("claude"));
        assert!(!parsed.truthy("autostart"));
        assert!(!parsed.truthy("default"));
    }

    #[test]
    fn run_takes_the_keep_alive_switch() {
        assert_eq!(RUN.name, "run");
        assert_eq!(RUN_ARGS.len(), 1);
        assert_eq!(RUN_ARGS[0].name, "if-not-running");
        assert_eq!(RUN_ARGS[0].default, Some("false"));
    }
}

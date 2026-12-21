//! `phantombot install | uninstall` (src/cli/{install,uninstall}.ts, R7): the
//! HOST SERVICE command trees.
//!
//! Only the help, usage errors and parser are ported here; the action itself
//! (writing the systemd / launchd / Task Scheduler units and the shell
//! completion wiring) stays on the TypeScript engine until its backend is
//! ported, so each run handler hands over. Behind
//! `PHANTOMYARD_CONTRACT_ROUTE=install` until R9.

use crate::cli::{self, ArgDef, ArgKind, CommandDef, Parent, Parsed};
use crate::version;

/// A run the native side declines (the service-unit writers are not ported
/// yet): the TypeScript engine answers that one.
const HAND_OVER: i32 = i32::MIN;

const INSTALL_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "run-logged-off",
        kind: ArgKind::Boolean,
        required: false,
        description: "Windows / Linux: run whether or not anyone is logged on (stores the Windows password / enables linger). Skips the prompt.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "boot",
        kind: ArgKind::Boolean,
        required: false,
        description: "Alias for --run-logged-off (start at boot, before login).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "interactive",
        kind: ArgKind::Boolean,
        required: false,
        description: "Run only while the user is logged on (skips the prompt; the default).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "login",
        kind: ArgKind::Boolean,
        required: false,
        description: "Alias for --interactive (start at login).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "windows-password",
        kind: ArgKind::String,
        required: false,
        description: "Windows: account password for --run-logged-off. Prefer the PHANTOMBOT_WINDOWS_PASSWORD env var to keep it out of shell history.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "dryrun",
        kind: ArgKind::Boolean,
        required: false,
        description: "Skip side effects (service installation).",
        default: None,
        alias: Some("dry-run"),
    },
];

fn hand_over(_a: &Parsed) -> i32 {
    HAND_OVER
}

const INSTALL: CommandDef = CommandDef {
    name: "install",
    description: "Install and start the host service unit — systemd, launchd or Task Scheduler.",
    args: INSTALL_ARGS,
    subcommands: &[],
    run: Some(hand_over),
};

const UNINSTALL: CommandDef = CommandDef {
    name: "uninstall",
    description: "Stop, disable and remove the phantombot service units on this host.",
    args: &[],
    subcommands: &[],
    run: Some(hand_over),
};

/// `install | uninstall` (the command name, then its arguments). `None` when
/// the action itself must be answered by TypeScript.
pub fn run(command: &str, args: &[String]) -> Option<i32> {
    let cmd: &'static CommandDef = match command {
        "install" => &INSTALL,
        "uninstall" => &UNINSTALL,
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
    fn the_host_service_commands_are_install_and_uninstall() {
        assert_eq!(INSTALL.name, "install");
        assert_eq!(UNINSTALL.name, "uninstall");
        assert!(UNINSTALL.args.is_empty());
    }

    #[test]
    fn install_takes_five_switches_a_password_and_a_dryrun_alias() {
        assert_eq!(INSTALL_ARGS.len(), 6);
        assert_eq!(INSTALL_ARGS[4].kind, ArgKind::String);
        assert_eq!(INSTALL_ARGS[4].name, "windows-password");
        assert_eq!(INSTALL_ARGS[5].alias, Some("dry-run"));
        assert!(INSTALL_ARGS.iter().all(|a| a.default.is_none()));
    }

    #[test]
    fn a_dry_run_alias_parses_onto_dryrun() {
        let raw: Vec<String> = ["--dry-run"].iter().map(|s| s.to_string()).collect();
        let parsed = cli::parse_args(&raw, INSTALL_ARGS).unwrap();
        assert!(parsed.truthy("dryrun"));
        assert!(parsed.truthy("dry-run"));
    }

    #[test]
    fn a_dry_run_alias_rejects_a_following_word_and_keeps_it_positional() {
        let raw: Vec<String> = ["--dry-run", "false"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let parsed = cli::parse_args(&raw, INSTALL_ARGS).unwrap();
        assert!(!parsed.truthy("dryrun"));
        assert!(!parsed.truthy("dry-run"));
    }

    #[test]
    fn a_windows_password_takes_a_value() {
        let raw: Vec<String> = ["--windows-password", "s3cret"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let parsed = cli::parse_args(&raw, INSTALL_ARGS).unwrap();
        assert_eq!(parsed.text("windows-password").as_deref(), Some("s3cret"));
    }

    #[test]
    fn an_unknown_name_hands_over() {
        assert_eq!(run("bogus", &[]), None);
    }
}

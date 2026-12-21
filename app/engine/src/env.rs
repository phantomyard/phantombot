//! `phantombot env set|get|list|unset` (src/cli/env.ts, R7), the deprecated
//! alias of `phantombot vault`.
//!
//! The command tree (help, usage errors and parser) is this module's own — its
//! subcommands differ from `vault`: no `--persona`, no `--allow-empty`, and
//! `set` requires both positionals. Every subcommand writes a one-line
//! deprecation notice to STDERR (never stdout, which may carry a secret) and
//! then forwards straight to the vault runner, so the output and exit code are
//! the vault's own. Behind `PHANTOMYARD_CONTRACT_ROUTE=env` until R9.

use crate::cli::{self, ArgDef, ArgKind, CommandDef, Parent, Parsed};
use crate::vault;
use crate::version;
use std::io::Write;

/// A vault run the native side declines (a vault it may not open as-is, a row
/// that will not decrypt): the TypeScript engine answers that one.
pub(crate) const HAND_OVER: i32 = i32::MIN;

const NOTICE: &str =
    "note: `phantombot env` is deprecated — use `phantombot vault`. Forwarding to the encrypted vault.\n";

const SET_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "name",
        kind: ArgKind::Positional,
        default: None,
        alias: None,
        required: true,
        description: "Secret name (e.g. GITHUB_TOKEN)",
    },
    ArgDef {
        name: "value",
        kind: ArgKind::Positional,
        default: None,
        alias: None,
        required: true,
        description: "Value to store",
    },
];

const GET_ARGS: &[ArgDef] = &[ArgDef {
    name: "name",
    kind: ArgKind::Positional,
    default: None,
    alias: None,
    required: true,
    description: "Secret name to read",
}];

const UNSET_ARGS: &[ArgDef] = &[ArgDef {
    name: "name",
    kind: ArgKind::Positional,
    default: None,
    alias: None,
    required: true,
    description: "Secret name to remove",
}];

fn notice() {
    let mut e = std::io::stderr().lock();
    let _ = e.write_all(NOTICE.as_bytes());
    let _ = e.flush();
}

fn set_run(a: &Parsed) -> i32 {
    notice();
    let name = a.text("name").unwrap_or_default();
    let value = a.text("value");
    vault::alias_set(&name, value.as_deref()).unwrap_or(HAND_OVER)
}

fn get_run(a: &Parsed) -> i32 {
    notice();
    let name = a.text("name").unwrap_or_default();
    vault::alias_get(&name).unwrap_or(HAND_OVER)
}

fn list_run(_a: &Parsed) -> i32 {
    notice();
    vault::alias_list().unwrap_or(HAND_OVER)
}

fn unset_run(a: &Parsed) -> i32 {
    notice();
    let name = a.text("name").unwrap_or_default();
    vault::alias_unset(&name).unwrap_or(HAND_OVER)
}

const SET: CommandDef = CommandDef {
    name: "set",
    description: "Deprecated — see `phantombot vault set`.",
    args: SET_ARGS,
    subcommands: &[],
    run: Some(set_run),
};

const GET: CommandDef = CommandDef {
    name: "get",
    description: "Deprecated — see `phantombot vault get`.",
    args: GET_ARGS,
    subcommands: &[],
    run: Some(get_run),
};

const LIST: CommandDef = CommandDef {
    name: "list",
    description: "Deprecated — see `phantombot vault list`.",
    args: &[],
    subcommands: &[],
    run: Some(list_run),
};

const UNSET: CommandDef = CommandDef {
    name: "unset",
    description: "Deprecated — see `phantombot vault unset`.",
    args: UNSET_ARGS,
    subcommands: &[],
    run: Some(unset_run),
};

const ENV: CommandDef = CommandDef {
    name: "env",
    description:
        "Deprecated alias for `phantombot vault`; secrets no longer live in plaintext ~/.env.",
    args: &[],
    subcommands: &[SET, GET, LIST, UNSET],
    run: None,
};

/// `env <sub> ...` (without the leading `env`). `None` when the vault runner
/// declined and TypeScript must answer.
pub fn run(args: &[String]) -> Option<i32> {
    let code = cli::run_command(
        &ENV,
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
    fn the_tree_carries_every_vault_subcommand() {
        let names: Vec<&str> = ENV.subcommands.iter().map(|c| c.name).collect();
        assert_eq!(names, vec!["set", "get", "list", "unset"]);
    }

    #[test]
    fn set_requires_both_positionals_and_list_takes_none() {
        assert!(SET_ARGS.iter().all(|a| a.required));
        assert_eq!(SET_ARGS.len(), 2);
        assert!(GET_ARGS[0].required);
        assert!(UNSET_ARGS[0].required);
        assert!(ENV.args.is_empty());
    }
}

//! `phantombot acp` (src/cli/acp.ts, R7): the ACP (Agent Client Protocol)
//! command tree (`acp` + `acp install zed|jetbrains|vscode|opencode`).
//!
//! Only the help, usage errors and parser are ported here; the actions
//! themselves (the stdio ACP server, the editor integrations) stay on the
//! TypeScript engine until their backends are ported, so every run handler
//! hands over. Behind `PHANTOMYARD_CONTRACT_ROUTE=acp` until R9.

use crate::cli::{self, ArgDef, ArgKind, CommandDef, Parent, Parsed};
use crate::version;

/// A run the native side declines (the ACP server and editor installers are
/// not ported yet): the TypeScript engine answers that one.
const HAND_OVER: i32 = i32::MIN;

fn hand_over(_a: &Parsed) -> i32 {
    HAND_OVER
}

const ZED: CommandDef = CommandDef {
    name: "zed",
    description:
        "Register phantombot as an ACP agent in Zed's settings.json (JSONC-safe merge, backs up the original).",
    args: &[],
    subcommands: &[],
    run: Some(hand_over),
};

const JETBRAINS: CommandDef = CommandDef {
    name: "jetbrains",
    description:
        "Register phantombot as an ACP agent for JetBrains IDEs (Rider, IntelliJ, WebStorm, …) in ~/.jetbrains/acp.json (JSON-safe merge, backs up the original).",
    args: &[],
    subcommands: &[],
    run: Some(hand_over),
};

const VSCODE_ARGS: &[ArgDef] = &[ArgDef {
    name: "force",
    kind: ArgKind::Boolean,
    required: false,
    description:
        "Re-lay the bundled extension even when the reported version is already current. This heals an orphaned install where VS Code's registry still lists the extension but its on-disk folder was pruned (the version gate alone reads the registry and would no-op forever). Default: true; pass --no-force to only install when missing or older.",
    default: Some("true"),
    alias: None,
}];

const VSCODE: CommandDef = CommandDef {
    name: "vscode",
    description:
        "Install phantombot's first-party VS Code extension (bundled .vsix) via the `code` CLI — idempotent + version-aware. Forces a reinstall by default so an orphaned/ghosted install self-heals; pass --no-force to keep the version gate. Skips cleanly if VS Code isn't installed.",
    args: VSCODE_ARGS,
    subcommands: &[],
    run: Some(hand_over),
};

const OPENCODE_ARGS: &[ArgDef] = &[ArgDef {
    name: "persona",
    kind: ArgKind::String,
    required: false,
    description:
        "Expose only this persona as a model (default: every persona in the personas dir).",
    default: None,
    alias: None,
}];

const OPENCODE: CommandDef = CommandDef {
    name: "opencode",
    description:
        "Register phantombot as a model in OpenCode (CLI + Desktop) by writing providers.phantombot into opencode.json — one model per local persona. JSONC-safe merge, backs up the original. Works while the phantombot service is down.",
    args: OPENCODE_ARGS,
    subcommands: &[],
    run: Some(hand_over),
};

const INSTALL_SUBCOMMANDS: &[CommandDef] = &[ZED, JETBRAINS, VSCODE, OPENCODE];

const INSTALL: CommandDef = CommandDef {
    name: "install",
    description:
        "Register phantombot in a detected editor (zed/jetbrains: ACP settings merge; vscode: first-party extension; opencode: model provider).",
    args: &[],
    subcommands: INSTALL_SUBCOMMANDS,
    run: None,
};

const ACP_ARGS: &[ArgDef] = &[ArgDef {
    name: "persona",
    kind: ArgKind::String,
    required: false,
    description: "Persona name to bind this agent to (default: the configured default persona).",
    default: None,
    alias: None,
}];

const ACP_SUBCOMMANDS: &[CommandDef] = &[INSTALL];

const ACP: CommandDef = CommandDef {
    name: "acp",
    description:
        "Run as an ACP agent over stdio, or register with VS Code, Zed, JetBrains or OpenCode.",
    args: ACP_ARGS,
    subcommands: ACP_SUBCOMMANDS,
    run: Some(hand_over),
};

/// `acp` (the command name, then its arguments). `None` when the action
/// itself must be answered by TypeScript.
pub fn run(args: &[String]) -> Option<i32> {
    let code = cli::run_command(
        &ACP,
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
    fn acp_has_the_install_tree() {
        assert_eq!(ACP.name, "acp");
        assert_eq!(ACP.subcommands.len(), 1);
        assert_eq!(INSTALL.name, "install");
        assert_eq!(INSTALL.subcommands.len(), 4);
        assert_eq!(VSCODE_ARGS[0].default, Some("true"));
    }
}

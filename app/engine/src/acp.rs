//! `phantombot acp` (src/cli/acp.ts, R7): the ACP (Agent Client Protocol)
//! command tree (`acp` + `acp install zed|jetbrains|vscode|opencode`).
//!
//! The four `acp install <editor>` handlers run natively here against the
//! ported backends (`acp_install` for Zed/JetBrains, `acp_install_vscode` for
//! VS Code, `acp_install_opencode` for OpenCode), and the bare `acp` command
//! runs the stdio JSON-RPC server natively ([`crate::acp_server`], the port of
//! src/connectors/acp/server.ts). Behind `PHANTOMYARD_CONTRACT_ROUTE=acp`
//! until R9.

use crate::acp_install::{
    install_jetbrains, install_zed, InstallJetbrainsOptions, InstallZedOptions,
};
use crate::acp_install_opencode::{
    install_opencode, persona_model_names, print_opencode_install, InstallOpencodeOptions,
};
use crate::acp_install_vscode::{install_vscode, InstallVscodeOptions, VscodeInstallAction};
use crate::cli::{self, ArgDef, ArgKind, CommandDef, Parent, Parsed};
use crate::version;

/// The phantombot binary the editor should spawn (TS `process.execPath`).
fn binary_path() -> String {
    std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `acp install zed`: write the Zed settings registration, exit with its code.
fn install_zed_run(_a: &Parsed) -> i32 {
    match install_zed(InstallZedOptions {
        settings_path: None,
        binary_path: binary_path(),
        out: None,
        err: None,
    }) {
        Ok(result) => result.code,
        Err(e) => {
            eprintln!("phantombot acp install zed: {e}");
            1
        }
    }
}

/// `acp install jetbrains`: write the JetBrains acp.json registration.
fn install_jetbrains_run(_a: &Parsed) -> i32 {
    match install_jetbrains(InstallJetbrainsOptions {
        config_path: None,
        binary_path: binary_path(),
        out: None,
        err: None,
    }) {
        Ok(result) => result.code,
        Err(e) => {
            eprintln!("phantombot acp install jetbrains: {e}");
            1
        }
    }
}

/// `acp install vscode`: install the bundled extension via the `code` CLI.
/// `--force` defaults to true (`--no-force` keeps the version gate).
fn install_vscode_run(a: &Parsed) -> i32 {
    let force = force_from(a);
    let result = install_vscode(InstallVscodeOptions {
        force,
        ..Default::default()
    });
    let mut out = crate::acp_install::StdoutSink;
    let mut err = crate::acp_install::StderrSink;
    {
        use crate::acp_install::WriteSink;
        let sink: &mut dyn WriteSink = if result.code == 0 { &mut out } else { &mut err };
        sink.write(&format!(
            "phantombot acp install vscode: {}\n",
            result.message
        ));
        // VS Code loads extensions at startup, so a fresh install sits on disk
        // doing nothing until the window reloads.
        if matches!(
            result.action,
            VscodeInstallAction::Installed
                | VscodeInstallAction::Updated
                | VscodeInstallAction::Reinstalled
        ) {
            sink.write(
                "  restart VS Code (or run \u{201c}Developer: Reload Window\u{201d}) to load it.\n",
            );
        }
    }
    result.code
}

/// TS `args.force !== false`: only an explicit `--no-force` turns it off.
fn force_from(a: &Parsed) -> bool {
    !a.is_false_flag("force")
}

/// `acp install opencode`: register phantombot as an OpenCode model provider.
fn install_opencode_run(a: &Parsed) -> i32 {
    let personas_dir = crate::config::load::resolve_personas_dir_sync();
    let only = a.truthy_text("persona");
    // Pass every persona: install_opencode filters so a typo can name the real
    // choices instead of reporting `available: none`.
    let personas = persona_model_names(&personas_dir);
    let result = install_opencode(InstallOpencodeOptions {
        binary_path: &binary_path(),
        personas: Some(&personas),
        requested_persona: only.as_deref(),
        config_path: None,
        module_path: None,
        repair: None,
        deps: None,
    });
    let out = crate::acp_install_opencode::StdoutSink;
    let err = crate::acp_install_opencode::StderrSink;
    print_opencode_install(&result, &out, &err);
    result.code
}

const ZED: CommandDef = CommandDef {
    name: "zed",
    description:
        "Register phantombot as an ACP agent in Zed's settings.json (JSONC-safe merge, backs up the original).",
    args: &[],
    subcommands: &[],
    run: Some(install_zed_run),
};

const JETBRAINS: CommandDef = CommandDef {
    name: "jetbrains",
    description:
        "Register phantombot as an ACP agent for JetBrains IDEs (Rider, IntelliJ, WebStorm, …) in ~/.jetbrains/acp.json (JSON-safe merge, backs up the original).",
    args: &[],
    subcommands: &[],
    run: Some(install_jetbrains_run),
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
    run: Some(install_vscode_run),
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
    run: Some(install_opencode_run),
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

pub(crate) const ACP: CommandDef = CommandDef {
    name: "acp",
    description:
        "Run as an ACP agent over stdio, or register with VS Code, Zed, JetBrains or OpenCode.",
    args: ACP_ARGS,
    subcommands: ACP_SUBCOMMANDS,
    run: Some(acp_server_run),
};

/// `acp` with no subcommand: the stdio JSON-RPC server
/// (`src/connectors/acp/server.ts`). stdouts is the protocol channel — every
/// diagnostic goes to stderr.
fn acp_server_run(a: &Parsed) -> i32 {
    crate::acp_server::run_acp_server(crate::acp_server::AcpServerOptions {
        persona: a.truthy_text("persona"),
        config: None,
        memory: None,
        harnesses: None,
        input: Box::new(std::io::BufReader::new(std::io::stdin())),
        output: Box::new(std::io::stdout()),
        log_err: Box::new(std::io::stderr()),
        hold_relay_poll_ms: None,
        signal: None,
        screen: None,
        state_path: None,
    })
}

/// `acp` (the command name, then its arguments).
pub fn run(args: &[String]) -> Option<i32> {
    Some(cli::run_command(
        &ACP,
        args,
        Some(Parent {
            name: "phantombot",
            version: Some(version::VERSION),
        }),
    ))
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

    #[test]
    fn vscode_force_defaults_true_and_no_force_turns_it_off() {
        let bare = cli::parse_args(&[], VSCODE_ARGS).unwrap();
        assert!(force_from(&bare));
        let explicit = cli::parse_args(&["--force".to_string()], VSCODE_ARGS).unwrap();
        assert!(force_from(&explicit));
        let off = cli::parse_args(&["--no-force".to_string()], VSCODE_ARGS).unwrap();
        assert!(!force_from(&off));
    }

    #[test]
    fn every_command_runs_natively() {
        // The four editor installers and the bare stdio server all run in Rust.
        for cmd in INSTALL_SUBCOMMANDS {
            assert!(cmd.run.is_some(), "{}", cmd.name);
            assert!(!std::ptr::fn_addr_eq(
                cmd.run.expect("install subcommand has a run handler"),
                acp_server_run as fn(&Parsed) -> i32
            ));
        }
        assert!(std::ptr::fn_addr_eq(
            ACP.run.expect("acp has a run handler"),
            acp_server_run as fn(&Parsed) -> i32
        ));
    }
}

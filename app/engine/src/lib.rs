//! The phantombot engine in Rust, one area per PR (app/PLAN.md, S2+).
//!
//! `phantomyard-ai` asks [`run_native`] first; a command it does not take
//! (not ported yet, or a form only the TypeScript parser handles) goes to the
//! built-in phantombot engine as before. A ported area only takes over once
//! the contract tests in tests/contract/ pass against it on every build.
//!
//! Ported so far: `workspace lock|unlock|status` (S2, with help/usage/parser
//! in Rust since R7), `vault list|get|set|unset|exec` (S3), `memory search`
//! (S3 memory, D), `task list|show|log` (tasks, T1), `memory capture` (R1), root `--help` and the root
//! invocation (`--version`, unknown command, no command), `reply-mode`,
//! `judge rule`, the `env` alias of `vault`, and the R7 command trees —
//! `logs`/`start`/`stop`/`restart`, `update`/`fix-signing`/`backfill-identity`,
//! `install`/`uninstall`, `mcp`, `p2p`, `decision-model`/`jev`, `group`,
//! `acp`, `device` and `notify` (help/usage/parser only, the action stays
//! TypeScript), plus `nightly` (action native on `turn::nightly_driver`,
//! `nightly_cli`) (R7).
//!
//! `PHANTOMYARD_NATIVE=0` (or off/false/no) sends everything to the
//! TypeScript engine, for comparing the two or backing out of a port.
//!
//! R9 (item 16): every ported area runs natively by default. The contract
//! runner still sets `PHANTOMYARD_CONTRACT_ROUTE=<area>` to open one area only
//! ([`contract_route`]), so a suite can keep taking turns with the TypeScript
//! engine until that engine is deleted.

pub mod acp;
pub mod acp_auto_install;
pub mod acp_briefing;
pub mod acp_commands;
pub mod acp_install;
pub mod acp_install_opencode;
pub mod acp_install_vscode;
pub mod acp_jsonc_bom;
pub mod acp_opencode_asset;
pub mod acp_prompt_blocks;
pub mod acp_protocol;
pub mod acp_server;
pub mod acp_session;
pub mod acp_turn_bridge;
pub mod acp_vscode_argv;
pub mod acp_vscode_asset;
pub mod ask;
pub mod audio;
pub mod autostart_reconcile;
pub mod binary_identity;
pub mod browser_broker;
pub mod browser_chrome;
pub mod browser_cli;
pub mod browser_daemon;
pub mod browser_discovery;
pub mod browser_session;
pub mod browser_worker;
pub mod build_kind;
pub mod call_name;
pub mod channel_setup;
pub mod channels;
pub mod cli;
pub mod cli_invocation;
pub mod cli_prompt;
pub mod cli_restart;
pub mod completion;
pub mod completion_install;
pub mod config;
pub mod cron;
pub mod decision_model;
pub mod decision_model_cli;
pub mod desktop;
pub mod device;
pub mod doctor_cli;
pub mod embedding_cli;
pub mod embedding_models;
pub mod engine;
pub mod engine_decision_models;
pub mod engine_embeddings;
pub mod engine_errors;
pub mod engine_harnesses;
pub mod engine_phantomops;
pub mod engine_providers;
pub mod engine_scope;
pub mod engine_voice;
pub mod env;
pub mod env_file;
pub mod file_permissions;
pub mod format;
pub mod front;
pub mod group;
pub mod harness_cli;
pub mod heartbeat_cli;
pub mod importer;
pub mod init_cli;
pub mod install;
pub mod js;
pub mod js_date;
pub mod js_json;
pub mod judge;
pub mod language_gate;
pub mod launch_cwd;
pub mod lifecycle_broadcast;
pub mod lifecycle_lock;
pub mod liveness;
pub mod localtime;
pub mod log;
pub mod log_rotate;
pub mod log_sink;
pub mod mac_signing;
pub mod maintain;
pub mod maintenance_heal;
pub mod mcp;
pub mod mcp_auth_provider;
pub mod mcp_client;
pub mod mcp_discovery;
pub mod mcp_harness_config;
pub mod mcp_help;
pub mod mcp_hub;
pub mod mcp_login;
pub mod mcp_loopback;
pub mod mcp_oauth_client;
pub mod mcp_oauth_engine;
pub mod mcp_registry;
pub mod mcp_transport;
pub mod memdb;
pub mod memory;
pub mod migrate;
pub mod misc;
pub mod model_command;
pub mod narration_stream_gate;
pub mod native;
pub mod nightly_cli;
pub mod notify;
pub mod p2p;
pub mod p2p_frame;
pub mod paths;
pub mod pbot_catalog;
pub mod pbot_env;
pub mod pbot_host;
pub mod pbot_runner;
pub mod pbot_tools;
pub mod persisted_counters;
pub mod persona;
pub mod persona_backfill;
pub mod persona_cli;
pub mod persona_complete;
pub mod persona_default;
pub mod persona_template;
pub mod phantomchat_cli;
pub mod registry;
pub mod reply_mode;
pub mod root_help;
pub mod run_cli;
pub mod run_lock;
pub mod run_startup;
pub mod sandbox;
pub mod schedule;
pub mod service;
pub mod services;
pub mod setup;
pub mod state;
pub mod tasks;
pub mod telegram_api;
pub mod telegram_cli;
pub mod telegram_send;
pub mod test_guard;
pub mod timer_health;
pub mod tui;
pub mod turn;
pub mod tz;
pub mod update;
pub mod vault;
pub mod version;
pub mod voice;
pub mod voice_cli;
pub mod windows_path;
pub mod workspace;
pub mod workspace_lock;

/// Runs `args` (phantombot's argv without the program name) natively and
/// returns the exit code, or `None` when the engine should run it.
pub fn run_native(args: &[String]) -> Option<i32> {
    if !native_enabled() {
        return None;
    }
    // Before the vault, the migration or anything else touches the disk: a
    // tab press and claude's per-Bash hook must stay cheap and offline.
    if let Some(code) = entrypoint(args) {
        return Some(code);
    }
    vault::bootstrap::enter_cli();
    // Item 15: the first run under the legacy `phantombot` name installs
    // itself as `phantomyard-ai` and runs the program migration. Best-effort,
    // stderr only, never changes the command's stdout or exit code. After a
    // successful migration the process re-execs the installed binary, so
    // `current_exe()` for the rest of this invocation is the install and not
    // the backup copy the old `phantombot` was renamed into.
    match migrate::first_run::run_on_launch() {
        migrate::first_run::LaunchHook::Continue => {}
        migrate::first_run::LaunchHook::Line(line) => vault::err(&line),
        migrate::first_run::LaunchHook::Reexec { line, installed } => {
            vault::err(&line);
            let err = migrate::first_run::reexec_installed(&installed);
            vault::err(&format!(
                "phantombot: could not re-exec {}: {err}; continuing in this process\n",
                installed.display()
            ));
        }
    }
    let code = dispatch(args);
    // A command that stopped because the host or a vault cannot be read ends
    // as TypeScript's thrown error does, not as a hand-over.
    match (code, vault::resolve::take_failure()) {
        (None, Some(why)) => {
            cli::show_thrown(&why);
            Some(1)
        }
        (code, _) => code,
    }
}

/// The hidden commands phantombot starts itself with that need no config:
/// tab completion, the body-path hook and the bounded turn's MCP server.
fn entrypoint(args: &[String]) -> Option<i32> {
    use std::io::Read;
    let (command, rest) = args.split_first()?;
    match command.as_str() {
        completion::COMPLETE_SUBCOMMAND => Some(completion::complete_main(rest)),
        turn::body_guard::BODY_GUARD_SUBCOMMAND => {
            let mut event = Vec::new();
            let _ = std::io::stdin().read_to_end(&mut event);
            Some(turn::body_guard::run_body_guard_hook(
                &String::from_utf8_lossy(&event),
                vault::err,
            ))
        }
        sandbox::mcp_server::SECURITY_MCP_SUBCOMMAND => {
            Some(sandbox::mcp_server::security_mcp_main())
        }
        _ => None,
    }
}

fn dispatch(args: &[String]) -> Option<i32> {
    // Not in the root help, so the root checks below would call it unknown.
    if let Some((command, rest)) = args.split_first() {
        if command == "migrate" && contract_route("migrate") {
            return migrate::cli::run(rest);
        }
    }
    if root_help::requested(args) {
        return contract_route("root-help").then(root_help::show);
    }
    if contract_route("root-help") {
        if let Some(code) = root_help::invocation(args) {
            return Some(code);
        }
    }
    // A bare launch (no subcommand): the full-screen TUI or the line-mode REPL
    // on a terminal, a refusal for launch flags that cannot open one
    // (`src/cliMain.ts`). Not a launch (`None`) keeps dispatching below.
    if let Some(code) = tui::start::entry(args) {
        return Some(code);
    }
    let (command, rest) = args.split_first()?;
    match command.as_str() {
        sandbox::SANDBOX_SUBCOMMAND => Some(sandbox::runner::sandbox_exec_main(rest)),
        native::cli::NATIVE_SUBCOMMAND => Some(native::cli::native_main(rest)),
        "__sandbox_run" => Some(sandbox::runner::sandbox_run_main(rest)),
        // Spawned by the native browser itself, with an environment stripped of
        // the route gate: always answered here.
        browser_daemon::BROWSER_SUBCOMMAND => Some(browser_worker::browser_main(rest)),
        browser_discovery::BROWSER_PROBE_SUBCOMMAND => {
            Some(browser_worker::browser_probe_main(rest))
        }
        "workspace" => workspace::run(rest),
        "vault" => vault::run(rest),
        "memory" => memory::run(rest),
        "task" => tasks::run(rest),
        "tick" if contract_route("tick") => tasks::tick_entry::run(rest),
        "reply-mode" if contract_route("reply-mode") => reply_mode::run(rest),
        "env" if contract_route("env") => env::run(rest),
        "judge" if contract_route("judge") => judge::run(rest),
        "logs" | "start" | "stop" | "restart" if contract_route("service") => {
            service::run(command, rest)
        }
        "update" | "fix-signing" | "backfill-identity" if contract_route("maintain") => {
            maintain::run(command, rest)
        }
        "install" | "uninstall" if contract_route("install") => install::run(command, rest),
        "mcp" if contract_route("mcp") => mcp::run(rest),
        "p2p" if contract_route("p2p") => p2p::run(rest),
        "decision-model" | "jev" if contract_route("decision-model") => {
            decision_model::run(command, rest)
        }
        "group" if contract_route("group") => group::run(rest),
        "acp" if contract_route("acp") => acp::run(rest),
        "device" if contract_route("device") => device::run(rest),
        "notify" if contract_route("notify") => notify::run(rest),
        "ask" | "browser" | "embedding" | "heartbeat" | "voice" if contract_route("misc") => {
            misc::run(command, rest)
        }
        "telegram" | "phantomchat" | "harness" | "nightly" | "init" if contract_route("setup") => {
            setup::run(command, rest)
        }
        "persona" if contract_route("setup") => Some(persona_cli::run(rest)),
        "doctor" if contract_route("setup") => Some(doctor_cli::run(rest)),
        "run" if contract_route("setup") => Some(run_cli::run(rest)),
        _ => None,
    }
}

pub fn native_enabled() -> bool {
    js::toggle("PHANTOMYARD_NATIVE", true)
}

/// Whether `area` runs natively: always, unless the contract runner narrowed
/// this run to one area with `PHANTOMYARD_CONTRACT_ROUTE=<area>`.
pub fn contract_route(area: &str) -> bool {
    route_matches(
        std::env::var("PHANTOMYARD_CONTRACT_ROUTE").ok().as_deref(),
        area,
    )
}

fn route_matches(value: Option<&str>, area: &str) -> bool {
    value.is_none_or(|v| v == area)
}

#[cfg(test)]
mod tests {
    use super::route_matches;

    #[test]
    fn every_area_is_open_unless_the_runner_names_one() {
        assert!(route_matches(None, "memory"));
        assert!(route_matches(None, "setup"));
        assert!(route_matches(Some("memory"), "memory"));
        assert!(!route_matches(Some("tasks"), "memory"));
        assert!(!route_matches(Some(""), "memory"));
    }
}
pub mod mcp_catalog;
pub mod mcp_proxy;
pub mod mcp_proxy_stdio;

//! `phantombot logs | start | stop | restart` (src/cli/{logs,start,stop,
//! restart}.ts, R7): the service command trees.
//!
//! Help, usage errors and parser, then the actions themselves: `logs` tails the
//! host log backend through `services::platform::logs_spec`, and
//! `start | stop | restart` drive the host service manager through
//! `services::platform::default_service_control` with
//! `services::lifecycle::run_lifecycle_action` — the same platform router the
//! TypeScript engine uses (src/lib/serviceLifecycle.ts + src/lib/platform.ts).
//! Behind `PHANTOMYARD_CONTRACT_ROUTE=service` until R9.

use std::io::Write;

use crate::cli::{self, ArgDef, ArgKind, CommandDef, Parent, Parsed};
use crate::services::lifecycle::{run_lifecycle_action, LifecycleAction, Platform};
use crate::services::platform::{default_service_control, logs_command, logs_spec, LogsSpecOpts};
use crate::tui::log_buffer::parse_int_radix10;
use crate::version;

const LOGS_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "follow",
        kind: ArgKind::Boolean,
        required: false,
        description: "Stream new lines as they arrive. Use --no-follow to print and exit.",
        default: Some("true"),
        alias: None,
    },
    ArgDef {
        name: "lines",
        kind: ArgKind::String,
        required: false,
        description: "How many trailing lines to show before following.",
        default: Some("50"),
        alias: None,
    },
];

/// `--no-follow` clears the default-true boolean (citty/mri).
fn logs_follow(a: &Parsed) -> bool {
    a.truthy("follow")
}

/// `Number.parseInt(String(args.lines), 10)`: a finite, positive result wins;
/// anything else falls back to 50 (src/cli/logs.ts).
fn logs_lines(a: &Parsed) -> usize {
    match a.text("lines").as_deref().and_then(parse_int_radix10) {
        Some(n) if n.is_finite() && n > 0.0 => n as usize,
        _ => 50,
    }
}

/// `process.platform` spelling for the "no log backend on <os>" hint.
fn host_platform_name() -> String {
    match std::env::consts::OS {
        "macos" => "darwin".to_string(),
        "windows" => "win32".to_string(),
        other => other.to_string(),
    }
}

/// `phantombot logs`: run the host tailer with inherited stdio and pass its
/// exit code through; a missing tailer binary prints the manual hint instead.
fn logs_run(a: &Parsed) -> i32 {
    let platform = Platform::current();
    let spec = logs_spec(
        Some(platform),
        LogsSpecOpts {
            follow: Some(logs_follow(a)),
            lines: Some(logs_lines(a)),
        },
    );
    let Some(spec) = spec else {
        let _ = write!(
            std::io::stderr(),
            "phantombot has no log backend on {}.\nview logs manually with: {}\n",
            host_platform_name(),
            logs_command(Some(platform))
        );
        return 1;
    };
    match std::process::Command::new(&spec.cmd)
        .args(&spec.args)
        .status()
    {
        Ok(status) => status.code().unwrap_or(1),
        Err(e) => {
            let _ = write!(
                std::io::stderr(),
                "could not run '{}': {}\nview logs manually with: {}\n",
                spec.cmd,
                e,
                logs_command(Some(platform))
            );
            1
        }
    }
}

/// `runLifecycleAction`: ask the host's service manager (through the platform
/// router, sandbox write-suppressed when `PHANTOMBOT_SANDBOX` is set) for the
/// verb and print the result + manual hint on failure.
fn lifecycle_run(action: LifecycleAction) -> i32 {
    let mut control = default_service_control();
    let mut out = std::io::stdout();
    let mut err = std::io::stderr();
    run_lifecycle_action(action, &mut *control, &mut out, &mut err)
}

fn start_run(_a: &Parsed) -> i32 {
    lifecycle_run(LifecycleAction::Start)
}

fn stop_run(_a: &Parsed) -> i32 {
    lifecycle_run(LifecycleAction::Stop)
}

fn restart_run(_a: &Parsed) -> i32 {
    lifecycle_run(LifecycleAction::Restart)
}

pub(crate) const LOGS: CommandDef = CommandDef {
    name: "logs",
    description: "Tail service logs. Follows by default; `--no-follow` prints and exits.",
    args: LOGS_ARGS,
    subcommands: &[],
    run: Some(logs_run),
};

pub(crate) const START: CommandDef = CommandDef {
    name: "start",
    description: "Start the installed background service.",
    args: &[],
    subcommands: &[],
    run: Some(start_run),
};

pub(crate) const STOP: CommandDef = CommandDef {
    name: "stop",
    description: "Stop the background service; it stays down until `phantombot start`.",
    args: &[],
    subcommands: &[],
    run: Some(stop_run),
};

pub(crate) const RESTART: CommandDef = CommandDef {
    name: "restart",
    description: "Restart the installed background service.",
    args: &[],
    subcommands: &[],
    run: Some(restart_run),
};

/// `logs | start | stop | restart` (the command name, then its arguments).
/// `None` for an unknown command name.
pub fn run(command: &str, args: &[String]) -> Option<i32> {
    let cmd: &'static CommandDef = match command {
        "logs" => &LOGS,
        "start" => &START,
        "stop" => &STOP,
        "restart" => &RESTART,
        _ => return None,
    };
    Some(cli::run_command(
        cmd,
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
    fn the_service_commands_are_the_four_lifecycle_entries() {
        assert_eq!(LOGS.name, "logs");
        assert_eq!(START.name, "start");
        assert_eq!(STOP.name, "stop");
        assert_eq!(RESTART.name, "restart");
    }

    #[test]
    fn logs_takes_follow_defaulting_true_and_lines_defaulting_50() {
        assert_eq!(LOGS_ARGS.len(), 2);
        assert_eq!(LOGS_ARGS[0].kind, ArgKind::Boolean);
        assert_eq!(LOGS_ARGS[0].default, Some("true"));
        assert_eq!(LOGS_ARGS[1].kind, ArgKind::String);
        assert_eq!(LOGS_ARGS[1].default, Some("50"));
        assert!(START.args.is_empty() && STOP.args.is_empty() && RESTART.args.is_empty());
    }

    #[test]
    fn an_unknown_name_hands_over() {
        assert_eq!(run("bogus", &[]), None);
    }

    fn parsed_lines(argv: &[&str]) -> Parsed {
        let raw: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
        cli::parse_args(&raw, LOGS_ARGS).expect("valid logs argv")
    }

    #[test]
    fn logs_lines_follows_parse_int_and_defaults_to_50() {
        assert_eq!(logs_lines(&parsed_lines(&[])), 50);
        assert_eq!(logs_lines(&parsed_lines(&["--lines", "250"])), 250);
        assert_eq!(logs_lines(&parsed_lines(&["--lines", " 42 "])), 42);
        assert_eq!(logs_lines(&parsed_lines(&["--lines", "12abc"])), 12);
        assert_eq!(logs_lines(&parsed_lines(&["--lines", "0"])), 50);
        assert_eq!(logs_lines(&parsed_lines(&["--lines", "-3"])), 50);
        assert_eq!(logs_lines(&parsed_lines(&["--lines", "abc"])), 50);
    }

    #[test]
    fn logs_follow_defaults_true_and_no_follow_turns_it_off() {
        assert!(logs_follow(&parsed_lines(&[])));
        assert!(!logs_follow(&parsed_lines(&["--no-follow"])));
    }

    #[test]
    fn every_service_command_runs_natively_now() {
        assert!(LOGS.run.is_some());
        assert!(START.run.is_some());
        assert!(STOP.run.is_some());
        assert!(RESTART.run.is_some());
    }
}

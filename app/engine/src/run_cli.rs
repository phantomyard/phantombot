//! `phantombot run`'s command line (`src/cli/run.ts`, R7, #861 item 12): the
//! arguments, and how a daemon that ended becomes an exit code and a message.
//! Planning, the run lock and the listeners belong to the daemon supervisor
//! (item 6); [`crate::run_startup`] is the host upkeep it runs in between.

use std::io::Write;

use serde_json::json;

use crate::channels::daemon_supervisor::{self, DaemonError};
use crate::cli::{self, ArgDef, ArgKind, CommandDef, Parent, Parsed};
use crate::log;
use crate::run_lock::LockConflict;
use crate::services::lifecycle::status_command;
use crate::services::platform::logs_command;

const RUN_ARGS: &[ArgDef] = &[ArgDef {
    name: "if-not-running",
    kind: ArgKind::Boolean,
    required: false,
    description: "Exit successfully when another phantombot run already holds the lock (for supervisor keep-alive tasks).",
    default: Some("false"),
    alias: None,
}];

pub(crate) const RUN: CommandDef = CommandDef {
    name: "run",
    description: "Run in the foreground: channels and harness loop. Ctrl-C to stop.",
    args: RUN_ARGS,
    subcommands: &[],
    run: Some(run_daemon),
};

pub fn run(args: &[String]) -> i32 {
    cli::run_command(
        &RUN,
        args,
        Some(Parent {
            name: "phantombot",
            version: Some(crate::version::VERSION),
        }),
    )
}

fn run_daemon(args: &Parsed) -> i32 {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    let end = match runtime {
        Ok(runtime) => RunEnd::from(runtime.block_on(daemon_supervisor::run(false))),
        Err(e) => RunEnd::Failed(e.to_string()),
    };
    exit_code(&end, args.truthy("if-not-running"), &mut std::io::stderr())
}

/// How the daemon ended.
#[derive(Debug)]
enum RunEnd {
    /// Every listener drained after a shutdown signal.
    Stopped,
    /// Nothing runnable is configured.
    NotConfigured(String),
    AlreadyRunning(LockConflict),
    /// A listener failed, and its siblings have drained.
    Failed(String),
}

impl From<Result<(), DaemonError>> for RunEnd {
    fn from(result: Result<(), DaemonError>) -> Self {
        match result {
            Ok(()) => RunEnd::Stopped,
            Err(DaemonError::AlreadyRunning(lock)) => RunEnd::AlreadyRunning(lock),
            Err(DaemonError::NotConfigured(why)) => RunEnd::NotConfigured(why),
            Err(DaemonError::Failed(e)) => RunEnd::Failed(e),
        }
    }
}

fn exit_code(end: &RunEnd, if_not_running: bool, err: &mut dyn Write) -> i32 {
    match end {
        RunEnd::Stopped => 0,
        RunEnd::NotConfigured(why) => {
            let _ = writeln!(err, "{why}");
            2
        }
        RunEnd::AlreadyRunning(lock) if if_not_running => {
            log::debug(
                "run: already running, supervisor no-op",
                &[("holderPid", json!(lock.pid))],
            );
            0
        }
        RunEnd::AlreadyRunning(lock) => {
            let pid = lock
                .pid
                .map(|p| p.to_string())
                .unwrap_or_else(|| "unknown".into());
            let _ = write!(
                err,
                "phantombot is already running (pid {pid}; lock at {})\nview logs:    {}\nstatus:       {}\nstop the other instance first, or remove the lock if it's stale.\n",
                lock.path.display(),
                logs_command(None),
                status_command(None, None),
            );
            1
        }
        RunEnd::Failed(e) => {
            let _ = writeln!(err, "{e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run_lock::acquire_run_lock;

    fn end(end: RunEnd, if_not_running: bool) -> (i32, String) {
        let mut err = Vec::new();
        let code = exit_code(&end, if_not_running, &mut err);
        (code, String::from_utf8(err).unwrap())
    }

    fn held(dir: &std::path::Path) -> (crate::run_lock::LockHandle, LockConflict) {
        let path = dir.join("run.lock");
        let lock = acquire_run_lock(&path).unwrap();
        (lock, acquire_run_lock(&path).unwrap_err())
    }

    #[test]
    fn a_supervisor_finding_the_daemon_running_succeeds_silently() {
        let tmp = tempfile::tempdir().unwrap();
        let (_lock, conflict) = held(tmp.path());
        assert_eq!(
            end(RunEnd::AlreadyRunning(conflict), true),
            (0, String::new())
        );
    }

    #[test]
    fn a_second_interactive_run_is_told_who_holds_the_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let (_lock, conflict) = held(tmp.path());
        let (code, text) = end(RunEnd::AlreadyRunning(conflict), false);
        assert_eq!(code, 1);
        assert!(
            text.starts_with(&format!(
                "phantombot is already running (pid {}; lock at {})\nview logs:    ",
                std::process::id(),
                tmp.path().join("run.lock").display()
            )),
            "{text}"
        );
        assert!(
            text.ends_with("stop the other instance first, or remove the lock if it's stale.\n")
        );
    }

    #[test]
    fn an_unreadable_holder_is_reported_as_unknown() {
        let conflict = LockConflict {
            path: "/x/run.lock".into(),
            pid: None,
        };
        let (_, text) = end(RunEnd::AlreadyRunning(conflict), false);
        assert!(text.contains("(pid unknown; lock at /x/run.lock)"));
    }

    #[test]
    fn the_other_ends_map_to_their_exit_codes() {
        assert_eq!(end(RunEnd::Stopped, false), (0, String::new()));
        assert_eq!(
            end(RunEnd::NotConfigured("no channels".into()), true),
            (2, "no channels\n".into())
        );
        assert_eq!(
            end(RunEnd::Failed("telegram: boom".into()), true),
            (1, "telegram: boom\n".into())
        );
    }

    #[test]
    fn if_not_running_defaults_to_off() {
        let parse = |args: &[&str]| {
            let raw: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            crate::cli::parse_args(&raw, RUN_ARGS)
                .unwrap()
                .truthy("if-not-running")
        };
        assert!(!parse(&[]));
        assert!(parse(&["--if-not-running"]));
        assert!(!parse(&["--no-if-not-running"]));
    }
}

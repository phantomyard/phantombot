//! `phantombot workspace lock|unlock|status` (src/cli/workspace.ts), ported.
//!
//! R7: the command's tree, help, usage errors and parser corner cases are
//! parsed in Rust by [`crate::cli`] from the same definitions the TypeScript
//! CLI declares, so no form of `phantombot workspace` is handed back to the
//! TypeScript engine any more.

use crate::cli::{self, ArgDef, ArgKind, CommandDef, Parent, Parsed};
use crate::{js, version, workspace_lock as wl};
use std::io::Write;

const LOCK_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "path",
        kind: ArgKind::Positional,
        default: None,
        alias: None,
        required: true,
        description: "Working copy to claim (e.g. /tmp/phantombot-inspect)",
    },
    ArgDef {
        name: "purpose",
        kind: ArgKind::String,
        default: None,
        alias: None,
        required: false,
        description: "What you're doing in there, shown to the other turn.",
    },
    ArgDef {
        name: "persona",
        kind: ArgKind::String,
        default: None,
        alias: None,
        required: false,
        description: "Persona making the claim.",
    },
];

const UNLOCK_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "path",
        kind: ArgKind::Positional,
        default: None,
        alias: None,
        required: true,
        description: "Working copy to release",
    },
    ArgDef {
        name: "force",
        kind: ArgKind::Boolean,
        default: None,
        alias: None,
        required: false,
        description: "Release even if another turn holds it. For clearing a lock by hand; not for normal use.",
    },
];

const STATUS_ARGS: &[ArgDef] = &[ArgDef {
    name: "path",
    kind: ArgKind::Positional,
    default: None,
    alias: None,
    required: false,
    description: "Optional working copy to query",
}];

fn lock_run(a: &Parsed) -> i32 {
    let path = a.text("path").unwrap_or_default();
    let purpose = a.truthy_text("purpose");
    let persona = a.truthy_text("persona");
    lock(&path, purpose.as_deref(), persona.as_deref())
}

fn unlock_run(a: &Parsed) -> i32 {
    let path = a.text("path").unwrap_or_default();
    unlock(&path, a.truthy("force"))
}

fn status_run(a: &Parsed) -> i32 {
    let path = a.truthy_text("path");
    status(path.as_deref())
}

const LOCK: CommandDef = CommandDef {
    name: "lock",
    description: "Claim a working copy for this turn. Exits 1 (without waiting) if another live turn holds it — use a different directory rather than blocking.",
    args: LOCK_ARGS,
    subcommands: &[],
    run: Some(lock_run),
};

const UNLOCK: CommandDef = CommandDef {
    name: "unlock",
    description: "Release a working copy this turn claimed.",
    args: UNLOCK_ARGS,
    subcommands: &[],
    run: Some(unlock_run),
};

const STATUS: CommandDef = CommandDef {
    name: "status",
    description: "Show live workspace claims. With a path, show just that one.",
    args: STATUS_ARGS,
    subcommands: &[],
    run: Some(status_run),
};

pub(crate) const WORKSPACE: CommandDef = CommandDef {
    name: "workspace",
    description:
        "Advisory locks on shared checkouts so two concurrent turns never trample each other.",
    args: &[],
    subcommands: &[LOCK, UNLOCK, STATUS],
    run: None,
};

/// `workspace <sub> ...` (without the leading `workspace`).
pub fn run(args: &[String]) -> Option<i32> {
    Some(cli::run_command(
        &WORKSPACE,
        args,
        Some(Parent {
            name: "phantombot",
            version: Some(version::VERSION),
        }),
    ))
}

fn out(text: &str) {
    let mut o = std::io::stdout().lock();
    let _ = o.write_all(text.as_bytes());
    let _ = o.flush();
}

fn err(text: &str) {
    let _ = std::io::stderr().lock().write_all(text.as_bytes());
}

fn f(record: &serde_json::Value, key: &str) -> String {
    js::to_string(record.get(key))
}

fn purpose_suffix(record: &serde_json::Value, fmt: impl Fn(String) -> String) -> String {
    if js::truthy(record.get("purpose")) {
        fmt(f(record, "purpose"))
    } else {
        String::new()
    }
}

fn lock(path: &str, purpose: Option<&str>, persona: Option<&str>) -> i32 {
    let persona = persona
        .map(str::to_string)
        .or_else(|| js::env_trimmed("PHANTOMBOT_PERSONA"))
        .unwrap_or_else(|| "default".into());
    let conversation =
        js::env_trimmed("PHANTOMBOT_CONVERSATION").unwrap_or_else(|| "(unknown)".into());
    let turn_id = js::env_trimmed("PHANTOMBOT_TURN_ID");
    let claim = wl::Claim {
        workspace: path,
        persona: &persona,
        conversation: &conversation,
        turn_id: turn_id.as_deref(),
        purpose,
    };
    match wl::acquire(&claim) {
        wl::Acquire::Contended => {
            err(&format!(
                "another turn is claiming {path} right now — retry once, then use a different directory\n"
            ));
            1
        }
        wl::Acquire::Held(by) => {
            err(&format!(
                "workspace {} is held by {} since {}{}\nUse a different directory — do not wait, and do not write here.\n",
                f(&by, "workspace"),
                f(&by, "conversation"),
                f(&by, "acquired_at"),
                purpose_suffix(&by, |p| format!(" ({p})")),
            ));
            1
        }
        wl::Acquire::Unrecorded { record, disabled } => {
            err(&format!(
                "{}: {} is NOT claimed and no other turn can see it.\nProceeding WITHOUT protection — check for other turns before you write here.\n",
                if disabled {
                    "workspace locking is switched off (PHANTOMBOT_WORKSPACE_LOCKS)"
                } else {
                    "could not record the claim — the lock directory is unwritable"
                },
                f(&record, "workspace"),
            ));
            0
        }
        wl::Acquire::Recorded { record, took_over } => {
            let ws = f(&record, "workspace");
            if took_over {
                out(&format!(
                    "took over {ws} from a dead holder — check the tree is clean\n"
                ));
            }
            out(&format!("locked {ws}\n"));
            0
        }
    }
}

fn unlock(path: &str, force: bool) -> i32 {
    let turn_id = js::env_trimmed("PHANTOMBOT_TURN_ID");
    match wl::release(path, turn_id.as_deref(), force) {
        wl::Release::Ok => {
            out(&format!("unlocked {path}\n"));
            0
        }
        wl::Release::Contended => {
            err(&format!(
                "another turn is claiming or releasing {path} right now — retry once\n"
            ));
            1
        }
        wl::Release::Failed => {
            err(&format!(
                "could not remove the lock for {path} — the lock directory is unwritable; the claim expires on its own when the holding turn ends\n"
            ));
            1
        }
        wl::Release::NotOwner(by) => {
            err(&format!(
                "refusing to unlock {path}: it is held by {} since {} (use --force to override)\n",
                f(&by, "conversation"),
                f(&by, "acquired_at"),
            ));
            1
        }
    }
}

fn status(path: Option<&str>) -> i32 {
    if let Some(path) = path {
        match wl::holder(path) {
            None => out(&format!("{path} is not locked\n")),
            Some(h) => out(&format!(
                "{} held by {} since {}{}\n",
                f(&h, "workspace"),
                f(&h, "conversation"),
                f(&h, "acquired_at"),
                purpose_suffix(&h, |p| format!(" ({p})")),
            )),
        }
        return 0;
    }
    let locks = wl::list();
    if locks.is_empty() {
        out("no workspaces locked\n");
        return 0;
    }
    let mut text = String::new();
    for l in &locks {
        text.push_str(&format!(
            "{}\t{}\t{}\t{}{}\n",
            f(l, "workspace"),
            f(l, "persona"),
            f(l, "conversation"),
            f(l, "acquired_at"),
            purpose_suffix(l, |p| format!("\t{p}")),
        ));
    }
    out(&text);
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAIN: Parent = Parent {
        name: "phantombot",
        version: Some(version::VERSION),
    };
    const WS_PARENT: Parent = Parent {
        name: "workspace",
        version: None,
    };

    fn a(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    /// Recorded from citty's `renderUsage` against the TypeScript CLI
    /// (src/cli/workspace.ts) — the contract runner records the same output
    /// from the TypeScript engine, through consola's `[log] ` reporter.
    #[test]
    fn help_texts_match_typescript() {
        assert_eq!(
            cli::render_usage(&WORKSPACE, Some(MAIN), false),
            "Advisory locks on shared checkouts so two concurrent turns never trample each other. (phantombot workspace v0.1.0-dev)\n\nUSAGE `phantombot workspace lock|unlock|status`\n\nCOMMANDS\n\n    `lock`    Claim a working copy for this turn. Exits 1 (without waiting) if another live turn holds it — use a different directory rather than blocking.\n  `unlock`    Release a working copy this turn claimed.                                                                                                    \n  `status`    Show live workspace claims. With a path, show just that one.                                                                                 \n\nUse `phantombot workspace <command> --help` for more information about a command."
        );
        assert_eq!(
            cli::render_usage(&LOCK, Some(WS_PARENT), false),
            "Claim a working copy for this turn. Exits 1 (without waiting) if another live turn holds it — use a different directory rather than blocking. (workspace lock)\n\nUSAGE `workspace lock [OPTIONS] <PATH>`\n\nARGUMENTS\n\n  `PATH`    Working copy to claim (e.g. /tmp/phantombot-inspect)    \n\nOPTIONS\n\n  `--purpose`    What you're doing in there, shown to the other turn.\n  `--persona`    Persona making the claim.                           \n"
        );
        assert_eq!(
            cli::render_usage(&UNLOCK, Some(WS_PARENT), false),
            "Release a working copy this turn claimed. (workspace unlock)\n\nUSAGE `workspace unlock [OPTIONS] <PATH>`\n\nARGUMENTS\n\n  `PATH`    Working copy to release    \n\nOPTIONS\n\n  `--force`    Release even if another turn holds it. For clearing a lock by hand; not for normal use.\n"
        );
        assert_eq!(
            cli::render_usage(&STATUS, Some(WS_PARENT), false),
            "Show live workspace claims. With a path, show just that one. (workspace status)\n\nUSAGE `workspace status [OPTIONS] [PATH]`\n\nARGUMENTS\n\n  `PATH`    Optional working copy to query    \n"
        );
    }

    /// The parser corner cases citty/mri handles: verified against
    /// `parseArgs` from citty in the same tree.
    #[test]
    fn parser_matches_citty() {
        let p =
            cli::parse_args(&a(&["/w", "--purpose", "fix", "--persona=kai"]), LOCK_ARGS).unwrap();
        assert_eq!(p.text("path").as_deref(), Some("/w"));
        assert_eq!(p.truthy_text("purpose").as_deref(), Some("fix"));
        assert_eq!(p.truthy_text("persona").as_deref(), Some("kai"));

        // Missing value and empty value both read as the empty string, and
        // the TypeScript `args.purpose ?` check treats them as absent.
        for raw in [vec!["/w", "--purpose"], vec!["/w", "--purpose="]] {
            let p = cli::parse_args(&a(&raw), LOCK_ARGS).unwrap();
            assert_eq!(p.text("purpose").as_deref(), Some(""));
            assert!(!p.truthy("purpose"));
        }

        // A repeated flag becomes a list; String(list) joins with commas.
        let p =
            cli::parse_args(&a(&["/w", "--purpose", "a", "--purpose", "b"]), LOCK_ARGS).unwrap();
        assert_eq!(p.truthy_text("purpose").as_deref(), Some("a,b"));

        // Unknown flags are accepted, and consume a following non-dash word.
        let p = cli::parse_args(&a(&["/w", "--bogus", "x"]), LOCK_ARGS).unwrap();
        assert_eq!(p.text("path").as_deref(), Some("/w"));

        // `--` ends flags: everything after is positional.
        let p = cli::parse_args(&a(&["--", "/w", "--purpose"]), LOCK_ARGS).unwrap();
        assert_eq!(p.text("path").as_deref(), Some("/w"));
        assert!(!p.truthy("purpose"));

        // A numeric positional stays a string ("007" is not coerced).
        let p = cli::parse_args(&a(&["007"]), LOCK_ARGS).unwrap();
        assert_eq!(p.text("path").as_deref(), Some("007"));

        // A boolean flag with a word value: "true"/"false" parse, any other
        // word becomes a positional (and is number-coerced like mri).
        let p = cli::parse_args(&a(&["/w", "--force", "false"]), UNLOCK_ARGS).unwrap();
        assert!(!p.truthy("force"));
        assert_eq!(p.text("path").as_deref(), Some("/w"));
        let p = cli::parse_args(&a(&["--force", "007"]), UNLOCK_ARGS).unwrap();
        assert!(p.truthy("force"));
        assert_eq!(p.text("path").as_deref(), Some("7"));
        let p = cli::parse_args(&a(&["/w", "--force=false"]), UNLOCK_ARGS).unwrap();
        assert!(!p.truthy("force"));
        let p = cli::parse_args(&a(&["/w", "--no-force"]), UNLOCK_ARGS).unwrap();
        assert!(!p.truthy("force"));

        // Extra positionals after the declared ones are ignored.
        let p = cli::parse_args(&a(&["a", "b"]), STATUS_ARGS).unwrap();
        assert_eq!(p.text("path").as_deref(), Some("a"));
        let p = cli::parse_args(&a(&["-"]), STATUS_ARGS).unwrap();
        assert_eq!(p.text("path"), None);

        assert_eq!(
            cli::parse_args(&a(&["--help"]), LOCK_ARGS).err().as_deref(),
            Some("Missing required positional argument: PATH")
        );
    }
}

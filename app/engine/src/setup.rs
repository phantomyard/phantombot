//! `phantombot telegram | phantomchat | harness | nightly | init` (src/cli/
//! {telegram,phantomchat,harness,nightly,init}.ts, R7): the channel-setup,
//! harness-chain and nightly command trees.
//!
//! They all run natively ([`crate::nightly_cli`],
//! [`crate::telegram_cli`], [`crate::phantomchat_cli`],
//! [`crate::harness_cli`], [`crate::init_cli`]). Behind
//! `PHANTOMYARD_CONTRACT_ROUTE=setup` until R9.

use std::io::Write;

use crate::channels::relays_source::fetch_canonical_relays;
use crate::cli::{self, ArgDef, ArgKind, CommandDef, Parent, Parsed};
use crate::cli_prompt::LinePrompter;
use crate::config::Config;
use crate::telegram_api::{telegram_get_me, ReqwestGetMeFetch};
use crate::version;

const TELEGRAM_ARGS: &[ArgDef] = &[ArgDef {
    name: "persona",
    kind: ArgKind::String,
    required: false,
    description:
        "Configure the persona-bound bot (channels.telegram.personas.<name>) instead of the default bot. Mirrors `phantombot phantomchat --persona`.",
    default: None,
    alias: None,
}];

const PHANTOMCHAT_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "persona",
        kind: ArgKind::String,
        required: false,
        description: "Persona to configure. Defaults to the resolved default persona.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "list",
        kind: ArgKind::Boolean,
        required: false,
        description:
            "Print every persona with its npub and allowlist, then exit (non-interactive). Never creates a key.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "allow",
        kind: ArgKind::String,
        required: false,
        description:
            "Add this npub to --persona's allowlist (sets the channel up if needed), then exit. Restart phantombot to apply.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "json",
        kind: ArgKind::Boolean,
        required: false,
        description: "With --list or --allow: print JSON.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "guide",
        kind: ArgKind::Boolean,
        required: false,
        description:
            "Print how PhantomChat works for a phantom (DMs, groups, @mention handoffs, limits), then exit.",
        default: None,
        alias: None,
    },
];

const HARNESS_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "persona",
        kind: ArgKind::String,
        required: false,
        description: "Set the chain for one persona. Omit for the global chain.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "check",
        kind: ArgKind::Boolean,
        required: false,
        description:
            "Detect installed harnesses (used during install). Installs nothing — the native harness is built in.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "dryrun",
        kind: ArgKind::Boolean,
        required: false,
        description: "Skip side effects.",
        default: None,
        alias: Some("dry-run"),
    },
];

const NIGHTLY_ARGS: &[ArgDef] = &[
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
        name: "date",
        kind: ArgKind::String,
        required: false,
        description: "Process only this date (YYYY-MM-DD), regardless of ledger state.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "max-dates",
        kind: ArgKind::String,
        required: false,
        description: "Cap dates processed this run (default: no cap — drain the backlog).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "force",
        kind: ArgKind::Boolean,
        required: false,
        description: "Run even if another sweep holds the in-flight marker.",
        default: Some("false"),
        alias: None,
    },
    ArgDef {
        name: "no-compact",
        kind: ArgKind::Boolean,
        required: false,
        description: "Skip the compaction stage (leave over-budget files untouched).",
        default: Some("false"),
        alias: None,
    },
    ArgDef {
        name: "no-review",
        kind: ArgKind::Boolean,
        required: false,
        description: "Skip the commitment review stage (leave open commitments untouched).",
        default: Some("false"),
        alias: None,
    },
];

fn load_config(persona: Option<&str>) -> Result<Config, String> {
    crate::config::load(persona).map_err(|e| e.to_string())
}

/// `phantombot telegram`: the wizard over stdin/stdout, the live `getMe`
/// ([`crate::telegram_cli`]).
fn telegram_run(a: &Parsed) -> i32 {
    let persona = a.truthy_text("persona");
    let stdin = std::io::stdin();
    crate::telegram_cli::run_telegram(crate::telegram_cli::RunTelegramInput {
        persona: persona.as_deref(),
        load_config: &mut load_config,
        state_path: &crate::state::state_path(),
        prompter: &mut LinePrompter::new(stdin.lock(), std::io::stdout()),
        err: &mut std::io::stderr(),
        validate_token: &mut |token| telegram_get_me(token, &ReqwestGetMeFetch, None),
        service: &mut *crate::services::platform::default_service_control(),
    })
}

/// `phantombot phantomchat`: the guide, the scripted `--list` / `--allow`, or
/// the wizard ([`crate::phantomchat_cli`]).
fn phantomchat_run(a: &Parsed) -> i32 {
    use crate::phantomchat_cli::{
        run_phantomchat, run_scripted, RunPhantomchatInput, ScriptedInput,
    };
    let mut out = std::io::stdout();
    let mut err = std::io::stderr();
    if a.truthy("guide") {
        let _ = out.write_all(crate::channels::prompts::PHANTOMCHAT_GUIDE.as_bytes());
        return 0;
    }
    let config = match load_config(None) {
        Ok(config) => config,
        Err(e) => {
            let _ = writeln!(err, "phantomchat: {e}");
            return 1;
        }
    };
    let persona = a.truthy_text("persona");
    let allow = a.text("allow");
    if a.truthy("list") || allow.is_some() {
        return run_scripted(
            ScriptedInput {
                list: a.truthy("list"),
                allow: allow.as_deref(),
                persona: persona.as_deref(),
                json: a.truthy("json"),
                config: &config,
                fetch_relays: &mut fetch_canonical_relays,
            },
            &mut out,
            &mut err,
        );
    }
    let stdin = std::io::stdin();
    run_phantomchat(RunPhantomchatInput {
        persona: persona.as_deref(),
        config: &config,
        state_path: &crate::state::state_path(),
        prompter: &mut LinePrompter::new(stdin.lock(), out),
        err: &mut err,
        fetch_relays: &mut fetch_canonical_relays,
        service: &mut *crate::services::platform::default_service_control(),
    })
}

/// `phantombot harness`: the `--check` probe or the chain wizard
/// ([`crate::harness_cli`]).
fn harness_run(a: &Parsed) -> i32 {
    use crate::harness_cli::{
        detect_availability, run_harness, run_harness_check, LiveNativeHost, RunHarnessInput,
    };
    let mut err = std::io::stderr();
    let persona = a
        .truthy_text("persona")
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty() && !a.truthy("check"));
    let config = match load_config(persona.as_deref()) {
        Ok(config) => config,
        Err(e) => {
            let _ = writeln!(err, "harness: {e}");
            return 1;
        }
    };
    let path_env = std::env::var("PATH").unwrap_or_default();
    let availability = detect_availability(&config, &path_env);
    let state_path = crate::state::state_path();
    let stdin = std::io::stdin();
    let mut prompter = LinePrompter::new(stdin.lock(), std::io::stdout());
    if a.truthy("check") {
        return run_harness_check(&config, &availability, &state_path, &mut prompter, &mut err);
    }
    run_harness(RunHarnessInput {
        persona: persona.as_deref(),
        config: &config,
        availability: &availability,
        state_path: &state_path,
        prompter: &mut prompter,
        err: &mut err,
        native: &mut LiveNativeHost,
        service: &mut *crate::services::platform::default_service_control(),
    })
}

pub(crate) const TELEGRAM: CommandDef = CommandDef {
    name: "telegram",
    description:
        "Configure the Telegram channel: bot token and owner allowlist. Validates before saving.",
    args: TELEGRAM_ARGS,
    subcommands: &[],
    run: Some(telegram_run),
};

pub(crate) const PHANTOMCHAT: CommandDef = CommandDef {
    name: "phantomchat",
    description:
        "Configure PhantomChat: Nostr keypair, relays and allowed npubs in the persona directory.",
    args: PHANTOMCHAT_ARGS,
    subcommands: &[],
    run: Some(phantomchat_run),
};

pub(crate) const HARNESS: CommandDef = CommandDef {
    name: "harness",
    description: "Set the harness chain — primary then fallbacks — from binaries detected on PATH.",
    args: HARNESS_ARGS,
    subcommands: &[],
    run: Some(harness_run),
};

/// `--max-dates`: TypeScript `Number(s)` when the returned text is non-empty
/// and finite, else unset. `Number()` trims JS whitespace, so `" 3 "` is 3; the
/// value is carried unrounded so the driver's `cap > 0` check and its
/// `slice(0, cap)` truncation match TypeScript (a fraction still caps). A
/// negative or non-finite value leaves the sweep uncapped.
fn max_dates_arg(raw: &str) -> Option<f64> {
    let t = crate::js::trim(raw);
    let n: f64 = t.parse().ok()?;
    n.is_finite().then_some(n)
}

/// `phantombot nightly`: the cognitive distillation sweep, native on rust
/// ([`crate::nightly_cli`]).
fn nightly_run(a: &Parsed) -> i32 {
    let persona = a.truthy_text("persona");
    let today = a.truthy_text("date");
    let max_dates = a.truthy_text("max-dates").and_then(|s| max_dates_arg(&s));
    let mut out = std::io::stdout();
    let mut err = std::io::stderr();
    crate::nightly_cli::run_nightly_cli(crate::nightly_cli::RunNightlyCliInput {
        config: None,
        persona: persona.as_deref(),
        today: today.as_deref(),
        max_dates,
        force: a.truthy("force"),
        skip_compaction: a.truthy("no-compact"),
        skip_commitment_review: a.truthy("no-review"),
        now: std::time::SystemTime::now(),
        out: &mut out,
        err: &mut err,
        harnesses: None,
        run_stage: None,
        refresh_index: None,
        is_process_alive: None,
    })
}

pub(crate) const NIGHTLY: CommandDef = CommandDef {
    name: "nightly",
    description: "Distil changed daily notes into the drawers, MEMORY.md and the knowledge base.",
    args: NIGHTLY_ARGS,
    subcommands: &[],
    run: Some(nightly_run),
};

/// `phantombot init`: the fresh-install wizard
/// ([`crate::init_cli`]). Its persona step is the persona menu.
fn init_run(_a: &Parsed) -> i32 {
    let stdin = std::io::stdin();
    let mut prompter = LinePrompter::new(stdin.lock(), std::io::stdout());
    let mut err = std::io::stderr();
    let mut persona_step = |p: &mut dyn crate::cli_prompt::Prompter| -> i32 {
        let config = match crate::config::load(None) {
            Ok(c) => c,
            Err(e) => {
                let _ = writeln!(std::io::stderr(), "persona: {e}");
                return 1;
            }
        };
        let mut service = crate::services::platform::default_service_control();
        let mut out = std::io::stdout();
        let mut err = std::io::stderr();
        crate::persona_cli::run_persona_menu(
            &config,
            &crate::state::state_path(),
            p,
            &mut *service,
            &mut out,
            &mut err,
        )
    };
    let mut host = crate::init_cli::LiveInitHost {
        persona_step: &mut persona_step,
    };
    crate::init_cli::run_init(&mut host, &mut prompter, &mut err)
}

pub(crate) const INIT: CommandDef = CommandDef {
    name: "init",
    description: "Launch the unified setup wizard for a fresh install.",
    args: &[],
    subcommands: &[],
    run: Some(init_run),
};

/// `telegram | phantomchat | harness | nightly | init` (the command name,
/// then its arguments). `None` when the action itself must be answered by
/// TypeScript.
pub fn run(command: &str, args: &[String]) -> Option<i32> {
    let cmd: &'static CommandDef = match command {
        "telegram" => &TELEGRAM,
        "phantomchat" => &PHANTOMCHAT,
        "harness" => &HARNESS,
        "nightly" => &NIGHTLY,
        "init" => &INIT,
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

    fn raw(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_channel_trees_carry_their_flags() {
        assert_eq!(TELEGRAM.name, "telegram");
        assert_eq!(TELEGRAM_ARGS.len(), 1);
        assert_eq!(PHANTOMCHAT_ARGS.len(), 5);
        assert_eq!(PHANTOMCHAT_ARGS[1].name, "list");
        assert_eq!(PHANTOMCHAT_ARGS[2].name, "allow");
        assert!(PHANTOMCHAT_ARGS[2].kind == ArgKind::String);
        assert_eq!(PHANTOMCHAT_ARGS[3].name, "json");
        assert_eq!(PHANTOMCHAT_ARGS[4].name, "guide");
    }

    #[test]
    fn harness_dryrun_accepts_its_alias() {
        assert_eq!(HARNESS_ARGS[2].name, "dryrun");
        assert_eq!(HARNESS_ARGS[2].alias, Some("dry-run"));
        let parsed = cli::parse_args(&raw(&["--dry-run", "--check"]), HARNESS_ARGS).unwrap();
        assert!(parsed.truthy("dryrun"));
        assert!(parsed.truthy("check"));
        assert!(!parsed.truthy("persona"));
    }

    #[test]
    fn nightly_defaults_its_switches_off() {
        assert_eq!(NIGHTLY_ARGS.len(), 6);
        assert_eq!(NIGHTLY_ARGS[2].name, "max-dates");
        assert_eq!(NIGHTLY_ARGS[3].default, Some("false"));
        assert_eq!(NIGHTLY_ARGS[4].name, "no-compact");
        assert_eq!(NIGHTLY_ARGS[5].name, "no-review");
        let parsed = cli::parse_args(&raw(&["--date", "2026-12-21"]), NIGHTLY_ARGS).unwrap();
        assert_eq!(parsed.text("date").as_deref(), Some("2026-12-21"));
        assert!(!parsed.truthy("force"));
        assert!(!parsed.truthy("no-compact"));
        assert!(!parsed.truthy("no-review"));
    }

    #[test]
    fn max_dates_reads_a_finite_count_and_ignores_the_rest() {
        assert_eq!(max_dates_arg("3"), Some(3.0));
        assert_eq!(max_dates_arg("2.9"), Some(2.9));
        assert_eq!(max_dates_arg(" 3 "), Some(3.0));
        assert_eq!(max_dates_arg("0"), Some(0.0));
        assert_eq!(max_dates_arg("0.5"), Some(0.5));
        assert_eq!(max_dates_arg("abc"), None);
        assert_eq!(max_dates_arg("Infinity"), None);
        assert_eq!(max_dates_arg("-1"), Some(-1.0));
    }

    #[test]
    fn nightly_installs_its_own_run_handler() {
        assert!(NIGHTLY.run.is_some());
        assert_eq!(NIGHTLY.name, "nightly");
    }

    #[test]
    fn init_takes_no_arguments() {
        assert_eq!(INIT.name, "init");
        assert!(INIT.args.is_empty());
    }
}

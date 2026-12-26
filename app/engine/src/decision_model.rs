//! `phantombot decision-model` and its deprecated alias `phantombot jev`
//! (src/cli/decision-model.ts, src/cli/jev.ts, R7).
//!
//! The parser lives here; the walkthrough, the questions and the write path
//! are [`crate::decision_model_cli`] (over [`crate::tui::decision_model_flow`]),
//! so both names run natively behind `PHANTOMYARD_CONTRACT_ROUTE=decision-model`
//! until R9.

use std::io::Write;

use crate::cli::{self, ArgDef, ArgKind, CommandDef, Parent, Parsed};
use crate::cli_prompt::LinePrompter;
use crate::config::Config;
use crate::decision_model_cli::{
    get_persona_secret, run_decision_model, LiveDecisionModelDeps, RunDecisionModelInput,
    SetSecretResult,
};
use crate::tui::decision_model_flow::ValidateInput;
use crate::version;

const PERSONA_ARGS: &[ArgDef] = &[ArgDef {
    name: "persona",
    kind: ArgKind::String,
    required: false,
    description:
        "Persona to configure the decision model for. Default: PHANTOMBOT_PERSONA env, then the host's default persona.",
    default: None,
    alias: None,
}];

pub(crate) const DECISION_MODEL: CommandDef = CommandDef {
    name: "decision-model",
    description: "Configure the decision model (TypeSafe Jev) that scores the threat judge.",
    args: PERSONA_ARGS,
    subcommands: &[],
    run: Some(decision_model_run),
};

pub(crate) const JEV: CommandDef = CommandDef {
    name: "jev",
    description: "Deprecated alias for `phantombot decision-model`.",
    args: PERSONA_ARGS,
    subcommands: &[],
    run: Some(jev_run),
};

fn decision_model_run(a: &Parsed) -> i32 {
    run_native(false, a)
}

fn jev_run(a: &Parsed) -> i32 {
    run_native(true, a)
}

/// The live wiring: stdin/stdout through [`LinePrompter`] (clack's stand-in),
/// the persona's config + vault, the live key probe and model catalogue.
fn run_native(deprecated: bool, a: &Parsed) -> i32 {
    let persona = a.truthy_text("persona");
    let stdin = std::io::stdin();
    let mut prompter = LinePrompter::new(stdin.lock(), std::io::stdout());
    let mut err = std::io::stderr();

    let mut write_secret =
        |cfg: &Config, name: &str, value: &str, persona: &str| -> SetSecretResult {
            LiveDecisionModelDeps::write_secret(cfg, name, value, persona)
        };
    let get_secret =
        |cfg: &Config, persona: &str, name: &str| get_persona_secret(cfg, persona, name);
    let validate = |settings: &ValidateInput| LiveDecisionModelDeps::validate(settings);
    let fetch_models = |provider: &str, api_key: &str, base_url: Option<&str>| {
        LiveDecisionModelDeps::fetch_models(provider, api_key, base_url)
    };

    let code = run_decision_model(RunDecisionModelInput {
        persona: persona.as_deref(),
        deprecated,
        config: None,
        prompter: &mut prompter,
        err: &mut err,
        write_secret: &mut write_secret,
        get_secret: &get_secret,
        validate: &validate,
        fetch_models: &fetch_models,
    });
    let _ = err.flush();
    code
}

/// `decision-model | jev` (the command name, then its arguments). `None` when
/// the name is not one of this module's commands.
pub fn run(command: &str, args: &[String]) -> Option<i32> {
    let cmd: &'static CommandDef = match command {
        "decision-model" => &DECISION_MODEL,
        "jev" => &JEV,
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
    fn both_names_carry_the_single_persona_argument() {
        assert_eq!(DECISION_MODEL.name, "decision-model");
        assert_eq!(JEV.name, "jev");
        assert_eq!(DECISION_MODEL.args.len(), 1);
        assert_eq!(DECISION_MODEL.args[0].name, "persona");
        assert_eq!(JEV.args.len(), 1);
        assert_eq!(JEV.args[0].kind, ArgKind::String);
    }

    #[test]
    fn an_unknown_name_is_not_ours() {
        assert_eq!(run("bogus", &[]), None);
    }

    #[test]
    fn both_commands_run_natively_and_no_handler_hands_over() {
        assert!(DECISION_MODEL.run.is_some());
        assert!(JEV.run.is_some());
        // `--help` still answers with the parser's own code, never `None`.
        assert!(run("decision-model", &["--help".to_string()]).is_some());
        assert!(run("jev", &["--help".to_string()]).is_some());
    }
}

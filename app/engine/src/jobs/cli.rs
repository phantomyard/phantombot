//! `phantombot job`: look at jobs and stop them from a terminal. Everything
//! else is the phantom's `pbot_job` tool.

use serde_json::json;

use super::{act, Place};
use crate::cli::{self, ArgDef, ArgKind, CommandDef, Parent, Parsed, RawStr};
use crate::vault::{err, out};
use crate::version;

pub fn run(args: &[String]) -> Option<i32> {
    Some(cli::run_command(
        &JOB,
        args,
        Some(Parent {
            name: "phantombot",
            version: Some(version::VERSION),
        }),
    ))
}

fn text(p: &Parsed, name: &str) -> Option<String> {
    match p.str_value(name) {
        RawStr::Str(s) if !s.is_empty() => Some(s.to_string()),
        _ => None,
    }
}

fn handle(action: &str, p: &Parsed) -> i32 {
    let env = std::env::vars_os()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.to_string_lossy().into_owned(),
            )
        })
        .collect();
    let mut args = json!({"action": action, "all": p.truthy("all")});
    if let Some(id) = text(p, "id") {
        args["id"] = json!(id);
    }
    if matches!(action, "pause" | "stop") {
        args["why"] = json!("from the command line");
    }
    let persona = text(p, "persona");
    match Place::resolve(persona.as_deref(), &env).and_then(|place| act(&place, &args)) {
        Ok(text) => {
            out(&format!("{}\n", text.trim_end()));
            0
        }
        Err(why) => {
            err(&format!("{why}\n"));
            1
        }
    }
}

const PERSONA: ArgDef = ArgDef {
    name: "persona",
    kind: ArgKind::String,
    required: false,
    description: "Persona whose jobs to use. Defaults to PHANTOMBOT_PERSONA, then the host's default persona.",
    default: None,
    alias: None,
};

const ID_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "id",
        kind: ArgKind::Positional,
        required: true,
        description: "Job id.",
        default: None,
        alias: None,
    },
    PERSONA,
];

const LIST_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "all",
        kind: ArgKind::Boolean,
        required: false,
        description: "Include finished and stopped jobs.",
        default: None,
        alias: None,
    },
    PERSONA,
];

macro_rules! by_id {
    ($name:literal, $description:literal) => {
        CommandDef {
            name: $name,
            description: $description,
            args: ID_ARGS,
            subcommands: &[],
            run: Some(|p| handle($name, p)),
        }
    };
}

pub(crate) const JOB: CommandDef = CommandDef {
    name: "job",
    description: "List, inspect, pause, resume or stop the long jobs phantoms work on in sessions.",
    args: &[],
    subcommands: &[
        CommandDef {
            name: "list",
            description: "List this persona's jobs, newest first.",
            args: LIST_ARGS,
            subcommands: &[],
            run: Some(|p| handle("list", p)),
        },
        by_id!("show", "Show one job: goal, steps, decisions and history."),
        by_id!("pause", "Pause a job; it keeps its record."),
        by_id!("resume", "Continue a paused job."),
        by_id!("stop", "Stop a job for good."),
    ],
    run: None,
};

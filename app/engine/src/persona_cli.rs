//! `phantombot persona` (`src/cli/persona.ts`,
//! `src/cli/create-persona.ts`, `src/cli/import-persona.ts`,
//! `src/cli/persona-new.ts`, R7, #861 item 12).
//!
//! One entry point for persona management: bare `persona` opens the menu,
//! `persona <name>` switches the default, `persona --import <dir>` imports,
//! and `persona new <name>` creates non-interactively. The menu and the
//! create / import flows ask the same questions as the TypeScript wizards.
//!
//! Recorded divergences:
//! - the questions are plain lines through one [`Prompter`]
//!   ([`crate::cli_prompt`]), where TypeScript opens clack screens;
//! - `p.multiselect` (expertise, autostart personas) is one comma-separated
//!   line of numbers or names — an empty line keeps the current selection,
//!   `-` clears it;
//! - `p.cancel(...)` has no line equivalent, so a cancelled step prints its
//!   message through `outro`;
//! - OpenClaw voice metadata is written to the imported persona's own
//!   `config.toml` (the same writer the `voice` wizard uses); TypeScript's
//!   import wrote the host `configPath`;
//! - the vault key check opens an EXISTING vault only
//!   ([`crate::embedding_cli::persona_vault_secret`]), never minting an
//!   identity for a persona that has none.

use std::fs;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::cli::{self, ArgDef, ArgKind, CommandDef, Parent, Parsed};
use crate::cli_prompt::{ChoosePrompt, ConfirmPrompt, PromptOption, Prompter, ValuePrompt};
use crate::cli_restart::maybe_prompt_restart;
use crate::config::persona_config::{set_in, update_config_toml};
use crate::config::Config;
use crate::decision_model_cli::set_persona_secret;
use crate::importer::openclaw::{import_persona, ImportPersonaInput};
use crate::maintenance_heal::served_personas;
use crate::persona::archive::{archive_persona, list_archives, restore_archive, ArchivedPersona};
use crate::persona::scaffold::ensure_persona_scaffold;
use crate::persona_default::{
    adopt_as_default_if_missing_in, list_persona_dirs, write_autostart_personas,
};
use crate::persona_template::{
    generate_identity_md, generate_memory_md_placeholder, generate_soul_md, PersonaTemplateInput,
    PersonaTone,
};
use crate::services::lifecycle::ServiceControl;
use crate::services::systemd::default_sync_heartbeat_instances;
use crate::state;
use crate::tui::gate::valid_persona_name;
use crate::version;

// ---------------------------------------------------------------------------
// Command tree
// ---------------------------------------------------------------------------

const PERSONA_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "name",
        kind: ArgKind::Positional,
        required: false,
        description: "Switch default persona to <name>. Mutually exclusive with --import.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "import",
        kind: ArgKind::String,
        required: false,
        description:
            "Import a persona directory (OpenClaw or phantombot-shaped) non-interactively.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "as",
        kind: ArgKind::String,
        required: false,
        description:
            "Target persona name when importing. Default: basename of the source directory.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "no-telegram",
        kind: ArgKind::Boolean,
        required: false,
        description: "Skip the OpenClaw Telegram config sniff at ~/.openclaw/openclaw.json.",
        default: Some("false"),
        alias: None,
    },
    ArgDef {
        name: "yes",
        kind: ArgKind::Boolean,
        required: false,
        description:
            "Confirm a default-persona switch without prompting (non-interactive consent).",
        default: Some("false"),
        alias: None,
    },
];

const PERSONA_NEW_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "name",
        kind: ArgKind::Positional,
        required: true,
        description: "Persona name (lowercase, no spaces).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "harness",
        kind: ArgKind::String,
        required: false,
        description: "Harness to think with: claude, codex or pi.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "autostart",
        kind: ArgKind::Boolean,
        required: false,
        description: "Start this persona's channels at boot.",
        default: Some("false"),
        alias: None,
    },
    ArgDef {
        name: "default",
        kind: ArgKind::Boolean,
        required: false,
        description: "Make this the default persona. Moves ownership of /update and /restart.",
        default: Some("false"),
        alias: None,
    },
    ArgDef {
        name: "identity",
        kind: ArgKind::String,
        required: false,
        description: "One-line description: \"a senior engineer who…\".",
        default: None,
        alias: None,
    },
];

pub(crate) const PERSONA: CommandDef = CommandDef {
    name: "persona",
    description:
        "Create, import, list or switch personas. With no arguments it opens the persona TUI.",
    args: PERSONA_ARGS,
    subcommands: &[],
    run: Some(persona_run),
};

const PERSONA_NEW: CommandDef = CommandDef {
    name: "new",
    description:
        "Create a persona non-interactively. Does not become the default unless --default is passed.",
    args: PERSONA_NEW_ARGS,
    subcommands: &[],
    run: Some(persona_new_run),
};

fn parent() -> Option<Parent> {
    Some(Parent {
        name: "phantombot",
        version: Some(version::VERSION),
    })
}

/// `phantombot persona` (the command name, then its arguments). `persona new`
/// is dispatched by hand before the parser runs, as the TypeScript does: the
/// literal word is not a subcommand, so `persona <name>` keeps reaching the
/// default-persona switch (#477).
pub fn run(args: &[String]) -> i32 {
    if args.first().map(String::as_str) == Some("new") {
        return cli::run_command(&PERSONA_NEW, &args[1..], None);
    }
    cli::run_command(&PERSONA, args, parent())
}

fn persona_run(a: &Parsed) -> i32 {
    let name = a.truthy_text("name");
    let import = a.truthy_text("import");
    let as_name = a.truthy_text("as");
    let no_telegram = a.truthy("no-telegram");
    let yes = a.truthy("yes");
    let config = match crate::config::load(None) {
        Ok(c) => c,
        Err(e) => {
            let _ = writeln!(std::io::stderr(), "persona: {e}");
            return 1;
        }
    };
    let stdin = std::io::stdin();
    let mut prompter = crate::cli_prompt::LinePrompter::new(stdin.lock(), std::io::stdout());
    let mut service = crate::services::platform::default_service_control();
    let mut out = std::io::stdout();
    let mut err = std::io::stderr();
    run_persona_with(
        &config,
        &state::state_path(),
        &mut prompter,
        &mut *service,
        name.as_deref(),
        import.as_deref(),
        as_name.as_deref(),
        no_telegram,
        yes,
        &mut out,
        &mut err,
    )
}

fn persona_new_run(a: &Parsed) -> i32 {
    let name = a.text("name").unwrap_or_default();
    let autostart = a.truthy("autostart");
    let make_default = a.truthy("default");
    let identity = a.truthy_text("identity");
    let mut config = match crate::config::load(None) {
        Ok(c) => c,
        Err(e) => {
            let _ = writeln!(std::io::stderr(), "persona new: {e}");
            return 1;
        }
    };
    let mut out = std::io::stdout();
    let mut err = std::io::stderr();
    let mut sync = |personas: &[String]| default_sync_heartbeat_instances(personas).map(|_| ());
    run_persona_new(
        PersonaNewInput {
            name: &name,
            autostart,
            make_default,
            identity: identity.as_deref(),
            tone: None,
            expertise: None,
            owner: None,
            config: &mut config,
            state_path: &state::state_path(),
        },
        &mut sync,
        &mut out,
        &mut err,
    )
}

// ---------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn run_persona_with(
    config: &Config,
    state_path: &Path,
    prompter: &mut dyn Prompter,
    service: &mut dyn ServiceControl,
    name: Option<&str>,
    import: Option<&str>,
    as_name: Option<&str>,
    no_telegram: bool,
    yes: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    if import.is_some() && name.is_some() {
        let _ = err.write_all(
            b"specify --as <name> with --import; don't combine --import with a positional name.\n",
        );
        return 2;
    }
    if let Some(source) = import {
        return run_import_persona(
            RunImportPersonaInput {
                source: Some(source),
                as_name,
                overwrite: false,
                no_telegram,
                personas_dir: None,
                config,
                state_path,
                openclaw_config_path: None,
                prompter,
                service,
            },
            out,
            err,
        );
    }
    if let Some(name) = name {
        return run_switch_persona(
            SwitchPersonaInput {
                name,
                yes,
                is_interactive: None,
                confirm: None,
                config,
                state_path,
                prompter,
                service,
            },
            out,
            err,
        );
    }
    run_persona_menu(config, state_path, prompter, service, out, err)
}

// ---------------------------------------------------------------------------
// Switch
// ---------------------------------------------------------------------------

pub struct SwitchPersonaInput<'a> {
    pub name: &'a str,
    /// Skip the interactive confirm (already consented non-interactively).
    pub yes: bool,
    /// Injected TTY detection for tests; defaults to stdin && stdout TTY.
    pub is_interactive: Option<bool>,
    /// Injected confirm for tests.
    pub confirm: Option<&'a mut dyn FnMut(&str) -> bool>,
    pub config: &'a Config,
    pub state_path: &'a Path,
    pub prompter: &'a mut dyn Prompter,
    pub service: &'a mut dyn ServiceControl,
}

fn exists_dir(path: &Path) -> bool {
    path.is_dir()
}

/// `runSwitchPersona`. Switches the default persona after validation and an
/// explicit confirmation; refuses agent-scoped switches (#371).
pub fn run_switch_persona(
    input: SwitchPersonaInput<'_>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let SwitchPersonaInput {
        name,
        yes,
        is_interactive,
        confirm,
        config,
        state_path,
        prompter,
        service,
    } = input;

    let target_dir = config.personas_dir.join(name);
    if !exists_dir(&target_dir) {
        let available = list_persona_dirs(config);
        let _ = writeln!(
            err,
            "persona '{}' not found at {}",
            name,
            target_dir.display()
        );
        if available.is_empty() {
            let _ = err.write_all(
                "no personas exist yet — create one with `phantombot persona`.\n".as_bytes(),
            );
        } else {
            let _ = writeln!(err, "available: {}", available.join(", "));
        }
        return 1;
    }

    let snapshot = match state::load_state_in(state_path) {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(err, "persona: {e}");
            return 1;
        }
    };
    let previous = snapshot
        .default_persona
        .clone()
        .unwrap_or_else(|| config.default_persona.clone());
    if previous == name {
        let _ = writeln!(out, "'{name}' is already the default.");
        return 0;
    }

    if let Some(agent_persona) = std::env::var("PHANTOMBOT_PERSONA")
        .ok()
        .map(|p| crate::js::trim(&p).to_string())
        .filter(|p| !p.is_empty())
    {
        let _ = writeln!(
            err,
            "refusing to switch default_persona to '{name}': running as \
             persona '{agent_persona}' (PHANTOMBOT_PERSONA). Persona agents can't \
             re-point the daemon-wide default; use --persona for per-invocation \
             scope instead."
        );
        return 2;
    }

    let interactive = is_interactive
        .unwrap_or_else(|| std::io::stdin().is_terminal() && std::io::stdout().is_terminal());
    let message = format!("Switch default persona to '{name}'?");
    let confirmed = if yes {
        true
    } else if let Some(confirm) = confirm {
        confirm(&message)
    } else if interactive {
        prompter
            .confirm(&ConfirmPrompt {
                title: message,
                detail: None,
                initial: None,
            })
            .unwrap_or(false)
    } else {
        let _ = writeln!(
            err,
            "not switching: default_persona change needs confirmation. \
             Re-run with --yes to switch '{}' \u{2192} '{name}'.",
            previous
        );
        return 2;
    };

    if !confirmed {
        let _ = out.write_all("switch cancelled.\n".as_bytes());
        return 0;
    }

    if !exists_dir(&target_dir) {
        let _ = writeln!(
            err,
            "persona '{name}' no longer exists at {}",
            target_dir.display()
        );
        return 1;
    }

    // Re-load fresh: the confirmation wait may overlap another writer.
    let mut latest = match state::load_state_in(state_path) {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(err, "persona: {e}");
            return 1;
        }
    };
    let latest_previous = latest
        .default_persona
        .clone()
        .unwrap_or_else(|| config.default_persona.clone());
    latest.default_persona = Some(name.to_string());
    if let Err(e) = state::save_state_in(state_path, &latest) {
        let _ = writeln!(err, "persona: {e}");
        return 1;
    }
    let _ = writeln!(
        out,
        "default_persona: '{}' \u{2192} '{name}'",
        latest_previous
    );

    maybe_prompt_restart(service, prompter);
    0
}

// ---------------------------------------------------------------------------
// Create (applyPersona + runCreatePersona)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatePersonaInput {
    pub name: String,
    pub identity: String,
    pub tone: PersonaTone,
    pub expertise: Vec<String>,
    pub owner: Option<String>,
    pub hard_rules: String,
    pub greeting: String,
    pub set_default: bool,
    /// Verbatim SOUL.md content; `None` uses the shared behaviour anchor.
    pub soul: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreatePersonaResult {
    pub name: String,
    pub dir: PathBuf,
    pub set_default: bool,
    /// Adopted as default because the previous default had no dir on disk.
    pub adopted_as_default: bool,
    pub archived: Option<ArchivedPersona>,
}

fn template_of(input: &CreatePersonaInput) -> PersonaTemplateInput {
    PersonaTemplateInput {
        name: input.name.clone(),
        identity: input.identity.clone(),
        tone: input.tone,
        expertise: input.expertise.clone(),
        owner: input.owner.clone(),
        hard_rules: input.hard_rules.clone(),
        greeting: input.greeting.clone(),
    }
}

/// `applyPersona` against an explicit state path.
pub fn apply_persona_in(
    config: &Config,
    inputs: &CreatePersonaInput,
    state_path: &Path,
) -> Result<CreatePersonaResult, String> {
    let dir = config.personas_dir.join(&inputs.name);
    let mut archived = None;
    if dir.exists() {
        archived =
            Some(archive_persona(&config.personas_dir, &inputs.name).map_err(|e| e.to_string())?);
    }
    crate::test_guard::assert_test_writable(&dir.to_string_lossy(), "a persona dir")?;
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let template = template_of(inputs);
    let soul = inputs
        .soul
        .clone()
        .unwrap_or_else(|| generate_soul_md().to_string());
    fs::write(dir.join("SOUL.md"), soul).map_err(|e| e.to_string())?;
    fs::write(dir.join("IDENTITY.md"), generate_identity_md(&template))
        .map_err(|e| e.to_string())?;
    fs::write(
        dir.join("MEMORY.md"),
        generate_memory_md_placeholder(&inputs.name),
    )
    .map_err(|e| e.to_string())?;
    ensure_persona_scaffold(&dir).map_err(|e| e.to_string())?;

    let mut adopted_as_default = false;
    if inputs.set_default {
        let mut state = state::load_state_in(state_path)?;
        state.default_persona = Some(inputs.name.clone());
        state::save_state_in(state_path, &state)?;
    } else {
        adopted_as_default =
            adopt_as_default_if_missing_in(config, &inputs.name, &mut |_| {}, state_path)?;
    }

    Ok(CreatePersonaResult {
        name: inputs.name.clone(),
        dir,
        set_default: inputs.set_default,
        adopted_as_default,
        archived,
    })
}

/// `applyPersona` against `statePath()`.
pub fn apply_persona(
    config: &Config,
    inputs: &CreatePersonaInput,
) -> Result<CreatePersonaResult, String> {
    apply_persona_in(config, inputs, &state::state_path())
}

const TONE_OPTIONS: &[(PersonaTone, &str, &str)] = &[
    (PersonaTone::Blunt, "Blunt", "Concise, direct, no fluff"),
    (
        PersonaTone::Professional,
        "Professional",
        "Measured, clear, and polished",
    ),
    (PersonaTone::Casual, "Casual", "Friendly, conversational"),
    (PersonaTone::Warm, "Warm", "Supportive, empathetic"),
    (
        PersonaTone::Playful,
        "Playful",
        "Witty, lively, and lighthearted",
    ),
];

pub const EXPERTISE_OPTIONS: &[(&str, &str)] = &[
    ("Coding & software engineering", "Coding / engineering"),
    ("Writing & editing", "Writing / editing"),
    ("Linux sysadmin & ops", "Sysadmin / ops"),
    ("Research & analysis", "Research / analysis"),
    ("Household management", "Household management"),
    ("Scheduling & calendars", "Scheduling / calendars"),
    ("Customer support", "Customer support"),
];

/// A `p.multiselect` stand-in: one comma-separated line of numbers or names.
/// An empty answer keeps `initial`; `-` clears it.
fn pick_list(
    p: &mut dyn Prompter,
    title: &str,
    options: &[(String, String)],
    initial: &[String],
) -> Option<Vec<String>> {
    let mut lines: Vec<String> = options
        .iter()
        .enumerate()
        .map(|(i, (value, label))| {
            if value == label {
                format!("   {}) {}", i + 1, label)
            } else {
                format!("   {}) {} ({})", i + 1, label, value)
            }
        })
        .collect();
    if options.is_empty() {
        lines.push("   (no options)".to_string());
    }
    let initial_text = if initial.is_empty() {
        "none".to_string()
    } else {
        initial.join(", ")
    };
    lines.push(format!(
        "   numbers or names, comma-separated; empty keeps: {initial_text}; '-' clears"
    ));
    let answer = p.value(&ValuePrompt {
        title: title.to_string(),
        hint: Some(lines.join("\n")),
        masked: false,
        initial: None,
        allow_empty: true,
    })?;
    let trimmed = answer.trim();
    if trimmed.is_empty() {
        return Some(initial.to_vec());
    }
    if trimmed == "-" {
        return Some(Vec::new());
    }
    let mut picked: Vec<String> = Vec::new();
    for token in trimmed.split(',') {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        let hit = token
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_sub(1))
            .and_then(|i| options.get(i))
            .map(|(v, _)| v.clone())
            .or_else(|| {
                options
                    .iter()
                    .find(|(v, l)| v.eq_ignore_ascii_case(token) || l.eq_ignore_ascii_case(token))
                    .map(|(v, _)| v.clone())
            });
        if let Some(v) = hit {
            if !picked.contains(&v) {
                picked.push(v);
            }
        }
    }
    Some(picked)
}

fn persona_name_re() -> &'static regex::Regex {
    use std::sync::LazyLock;
    static RE: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"^[a-z0-9_-]+$").unwrap());
    &RE
}

/// `runCreatePersona`: the create wizard.
pub fn run_create_persona(
    config: &Config,
    state_path: &Path,
    prompter: &mut dyn Prompter,
    out: &mut dyn Write,
) -> i32 {
    prompter.intro("Create a new persona");

    let current_default = config.default_persona.clone();
    if exists_dir(&config.personas_dir.join(&current_default)) {
        prompter.note(
            "Status",
            &format!(
                "Current default: {}\n({})",
                current_default,
                config.personas_dir.join(&current_default).display()
            ),
        );
    }

    // Name: non-empty and ^[a-z0-9_-]+$ (clack's validate re-asks).
    let name = loop {
        let Some(value) = prompter.value(&ValuePrompt {
            title: "Persona name (lowercase letters, digits, '-', '_')".to_string(),
            hint: Some("phantom".to_string()),
            masked: false,
            initial: None,
            allow_empty: false,
        }) else {
            prompter.outro("cancelled");
            return 1;
        };
        if value.is_empty() {
            let _ = writeln!(out, "name is required");
            continue;
        }
        if !persona_name_re().is_match(&value) {
            let _ = writeln!(out, "use lowercase letters, digits, '-', '_'");
            continue;
        }
        break value;
    };

    let target_dir = config.personas_dir.join(&name);
    if exists_dir(&target_dir) {
        let overwrite = prompter.confirm(&ConfirmPrompt {
            title: format!(
                "Persona '{name}' already exists.\n\
                 It will be ARCHIVED to <personas-archive>/{name}-<timestamp>/\n\
                 (restore later with phantombot import-persona). Continue?"
            ),
            detail: None,
            initial: Some(false),
        });
        if overwrite != Some(true) {
            prompter.outro("cancelled");
            return 1;
        }
    }

    let Some(identity) = prompter.value(&ValuePrompt {
        title:
            "One-line identity. (\"You are NAME, ___.\" — fill in the blank, no leading 'a/an'.)"
                .to_string(),
        hint: Some("a senior engineer who cares about correctness".to_string()),
        masked: false,
        initial: None,
        allow_empty: false,
    }) else {
        prompter.outro("cancelled");
        return 1;
    };

    let tone_options: Vec<PromptOption> = TONE_OPTIONS
        .iter()
        .map(|(tone, label, hint)| PromptOption {
            value: tone.as_str().to_string(),
            label: (*label).to_string(),
            hint: Some((*hint).to_string()),
        })
        .collect();
    let Some(tone_value) = prompter.choose(&ChoosePrompt {
        title: "Default tone".to_string(),
        description: None,
        initial: None,
        options: tone_options,
    }) else {
        prompter.outro("cancelled");
        return 1;
    };
    let Some(tone) = PersonaTone::parse(&tone_value) else {
        prompter.outro("cancelled");
        return 1;
    };

    let expertise_options: Vec<(String, String)> = EXPERTISE_OPTIONS
        .iter()
        .map(|(v, l)| ((*v).to_string(), (*l).to_string()))
        .collect();
    let Some(expertise) = pick_list(
        prompter,
        "Areas of expertise (space to toggle)",
        &expertise_options,
        &[],
    ) else {
        prompter.outro("cancelled");
        return 1;
    };

    let Some(hard_rules) = prompter.value(&ValuePrompt {
        title: "Hard rules (one per line — press Enter to skip)".to_string(),
        hint: Some("always confirm before sending email".to_string()),
        masked: false,
        initial: Some(String::new()),
        allow_empty: true,
    }) else {
        prompter.outro("cancelled");
        return 1;
    };

    let Some(greeting) = prompter.value(&ValuePrompt {
        title: "Greeting style (Enter to skip)".to_string(),
        hint: Some("be direct; no small-talk".to_string()),
        masked: false,
        initial: Some(String::new()),
        allow_empty: true,
    }) else {
        prompter.outro("cancelled");
        return 1;
    };

    // Default to NO whenever the default persona exists on disk (#471).
    let default_exists = list_persona_dirs(config).contains(&config.default_persona);
    let question = if default_exists {
        format!(
            "Set '{name}' as the default persona? (takes /update and /restart from '{}')",
            config.default_persona
        )
    } else {
        format!("Set '{name}' as the default persona?")
    };
    let Some(set_default) = prompter.confirm(&ConfirmPrompt {
        title: question,
        detail: None,
        initial: Some(!default_exists),
    }) else {
        prompter.outro("cancelled");
        return 1;
    };

    let result = match apply_persona_in(
        config,
        &CreatePersonaInput {
            name: name.clone(),
            identity,
            tone,
            expertise,
            owner: None,
            hard_rules,
            greeting,
            set_default,
            soul: None,
        },
        state_path,
    ) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(out, "create failed: {e}");
            return 1;
        }
    };

    if let Some(archived) = &result.archived {
        prompter.note(
            "Archived",
            &format!(
                "Old '{}' archived to:\n  {}\n\nRestore later via: phantombot import-persona",
                archived.name,
                archived.dir.display()
            ),
        );
    }
    if result.adopted_as_default {
        prompter.note(
            "Default",
            &format!(
                "'{}' was set as default_persona because the previous default ('{}') has no persona dir on disk.",
                result.name, config.default_persona
            ),
        );
    }
    prompter.outro(&format!(
        "Persona '{}' created at {}{}",
        result.name,
        result.dir.display(),
        if result.set_default || result.adopted_as_default {
            " (set as default)"
        } else {
            ""
        }
    ));
    0
}

// ---------------------------------------------------------------------------
// Menu
// ---------------------------------------------------------------------------

fn describe_autostart(config: &Config) -> String {
    let extra: Vec<String> = config
        .autostart_personas
        .clone()
        .unwrap_or_default()
        .into_iter()
        .filter(|n| *n != config.default_persona)
        .collect();
    if extra.is_empty() {
        format!("only {}", config.default_persona)
    } else {
        format!("{} + {}", config.default_persona, extra.join(", "))
    }
}

/// The interactive persona TUI menu.
pub fn run_persona_menu(
    config: &Config,
    state_path: &Path,
    prompter: &mut dyn Prompter,
    service: &mut dyn ServiceControl,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    prompter.intro("Persona");

    let personas = list_persona_dirs(config);
    let current_default = config.default_persona.clone();
    let default_exists = personas.contains(&current_default);

    if default_exists {
        prompter.note(
            "Status",
            &format!(
                "Current default: {current_default}\n  {}\nOn disk: {}",
                config.personas_dir.join(&current_default).display(),
                personas.join(", ")
            ),
        );
    } else if !personas.is_empty() {
        prompter.note(
            "Status",
            &format!(
                "Default ('{current_default}') doesn't exist on disk.\nOn disk: {}",
                personas.join(", ")
            ),
        );
    } else {
        prompter.note(
            "Status",
            "No personas yet. Create or import one to get started.",
        );
    }

    let archives = list_archives(&config.personas_dir).unwrap_or_default();
    let switchable_count = personas.iter().filter(|n| **n != current_default).count();

    let options = vec![
        PromptOption {
            value: "create".to_string(),
            label: "Create a new persona".to_string(),
            hint: None,
        },
        PromptOption {
            value: "import".to_string(),
            label: "Import from a directory (OpenClaw or phantombot-shaped)".to_string(),
            hint: None,
        },
        PromptOption {
            value: "restore".to_string(),
            label: format!("Restore an archived persona ({} available)", archives.len()),
            hint: archives.is_empty().then(|| "none yet".to_string()),
        },
        PromptOption {
            value: "switch".to_string(),
            label: "Switch the default persona".to_string(),
            hint: Some(if switchable_count == 0 {
                "create or import another first".to_string()
            } else {
                format!("{switchable_count} other(s) available")
            }),
        },
        PromptOption {
            value: "autostart".to_string(),
            label: "Choose which personas start at boot".to_string(),
            hint: Some(if personas.len() < 2 {
                "create or import another first".to_string()
            } else {
                describe_autostart(config)
            }),
        },
        PromptOption {
            value: "cancel".to_string(),
            label: "Cancel".to_string(),
            hint: None,
        },
    ];
    let Some(action) = prompter.choose(&ChoosePrompt {
        title: "What do you want to do?".to_string(),
        description: None,
        initial: None,
        options,
    }) else {
        prompter.outro("cancelled");
        return 0;
    };

    match action.as_str() {
        "create" => run_create_persona(config, state_path, prompter, out),
        "import" | "restore" => run_import_persona(
            RunImportPersonaInput {
                source: None,
                as_name: None,
                overwrite: false,
                no_telegram: false,
                personas_dir: None,
                config,
                state_path,
                openclaw_config_path: None,
                prompter,
                service,
            },
            out,
            err,
        ),
        "autostart" => {
            let mut config_clone = config.clone();
            let mut sync =
                |personas: &[String]| default_sync_heartbeat_instances(personas).map(|_| ());
            run_autostart_picker(
                AutostartPickerInput {
                    config: &mut config_clone,
                    personas: &personas,
                    service,
                    prompter,
                },
                &mut sync,
                out,
                err,
            )
        }
        "switch" => {
            if switchable_count == 0 {
                prompter.outro("nothing to switch to.");
                return 0;
            }
            let options: Vec<PromptOption> = personas
                .iter()
                .filter(|n| **n != current_default)
                .map(|n| PromptOption {
                    value: n.clone(),
                    label: n.clone(),
                    hint: None,
                })
                .collect();
            let Some(pick) = prompter.choose(&ChoosePrompt {
                title: "Switch default persona to".to_string(),
                description: None,
                initial: None,
                options,
            }) else {
                prompter.outro("cancelled");
                return 0;
            };
            let code = run_switch_persona(
                SwitchPersonaInput {
                    name: &pick,
                    yes: false,
                    is_interactive: None,
                    confirm: None,
                    config,
                    state_path,
                    prompter,
                    service,
                },
                out,
                err,
            );
            prompter.outro("done");
            code
        }
        _ => 0,
    }
}

// ---------------------------------------------------------------------------
// Autostart picker
// ---------------------------------------------------------------------------

pub struct AutostartPickerInput<'a> {
    pub config: &'a mut Config,
    pub personas: &'a [String],
    pub service: &'a mut dyn ServiceControl,
    pub prompter: &'a mut dyn Prompter,
}

/// `runAutostartPicker`: the personas that start at boot alongside the default
/// (#439, #486). Writes `autostart_personas` to the HOST config.
pub fn run_autostart_picker(
    input: AutostartPickerInput<'_>,
    sync: &mut dyn FnMut(&[String]) -> Result<(), String>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let AutostartPickerInput {
        config,
        personas,
        service,
        prompter,
    } = input;
    let default_persona = config.default_persona.clone();
    let selectable: Vec<String> = personas
        .iter()
        .filter(|n| **n != default_persona)
        .cloned()
        .collect();
    if selectable.is_empty() {
        prompter.outro("no other personas on disk yet.");
        return 0;
    }
    let current: Vec<String> = config
        .autostart_personas
        .clone()
        .unwrap_or_default()
        .into_iter()
        .filter(|n| selectable.contains(n))
        .collect();

    let options: Vec<(String, String)> =
        selectable.iter().map(|n| (n.clone(), n.clone())).collect();
    let Some(picked) = pick_list(
        prompter,
        &format!("Start at boot alongside '{default_persona}'"),
        &options,
        &current,
    ) else {
        prompter.outro("cancelled");
        return 0;
    };

    let chosen = match write_autostart_personas(config, &picked) {
        Ok(chosen) => chosen,
        Err(e) => {
            let _ = writeln!(err, "autostart: {e}");
            return 1;
        }
    };

    let served = served_personas(&default_persona, &chosen);
    if let Err(e) = sync(&served) {
        let _ = writeln!(
            err,
            "warning: could not sync heartbeat timer instances: {e}"
        );
    }

    if chosen.is_empty() {
        let _ = writeln!(out, "autostart: {default_persona} only");
    } else {
        let _ = writeln!(out, "autostart: {default_persona} + {}", chosen.join(", "));
    }
    maybe_prompt_restart(service, prompter);
    prompter.outro("done");
    0
}

// ---------------------------------------------------------------------------
// Import
// ---------------------------------------------------------------------------

pub struct RunImportPersonaInput<'a> {
    /// Provided: import directly. Absent: the interactive menu.
    pub source: Option<&'a str>,
    pub as_name: Option<&'a str>,
    pub overwrite: bool,
    /// Skip the OpenClaw config sniff entirely.
    pub no_telegram: bool,
    /// Override personas root (defaults to `config.personas_dir`).
    pub personas_dir: Option<&'a Path>,
    pub config: &'a Config,
    pub state_path: &'a Path,
    /// Override the openclaw.json path the sniff looks at.
    pub openclaw_config_path: Option<&'a Path>,
    pub prompter: &'a mut dyn Prompter,
    pub service: &'a mut dyn ServiceControl,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RestoreResult {
    pub name: String,
    pub dir: PathBuf,
    pub also_archived: Option<ArchivedPersona>,
}

/// `applyRestore`: restore an archive to a (possibly new) persona name.
pub fn apply_restore(
    config: &Config,
    archive: &ArchivedPersona,
    as_name: &str,
) -> Result<RestoreResult, String> {
    let dst = config.personas_dir.join(as_name);
    let mut also_archived = None;
    if dst.exists() {
        also_archived =
            Some(archive_persona(&config.personas_dir, as_name).map_err(|e| e.to_string())?);
    }
    restore_archive(&config.personas_dir, archive, as_name).map_err(|e| e.to_string())?;
    Ok(RestoreResult {
        name: as_name.to_string(),
        dir: dst,
        also_archived,
    })
}

fn default_openclaw_path(openclaw_config_path: Option<&Path>) -> PathBuf {
    openclaw_config_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| crate::paths::home().join(".openclaw").join("openclaw.json"))
}

fn mask_token(token: &str) -> String {
    let chars: Vec<char> = token.chars().collect();
    if chars.len() <= 12 {
        return "***".to_string();
    }
    let head: String = chars[..6].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}\u{2026}{tail}")
}

/// `parseOpenClawTelegram`: the bot token and approver ids of an OpenClaw
/// `openclaw.json`.
pub fn parse_open_claw_telegram(json: &Value) -> Option<(String, Vec<i64>)> {
    let tg = json.get("channels")?.get("telegram")?;
    if !crate::js::truthy(Some(tg)) {
        return None;
    }
    let mut token: Option<String> = None;
    let mut approvers: Option<&Value> = None;
    if let Some(accounts) = tg.get("accounts").and_then(Value::as_object) {
        if let Some(def) = accounts.get("default").and_then(Value::as_object) {
            if let Some(t) = def.get("botToken").and_then(Value::as_str) {
                token = Some(t.to_string()).filter(|t| !t.is_empty());
            }
            approvers = def
                .get("execApprovals")
                .and_then(Value::as_object)
                .and_then(|exec| exec.get("approvers"))
                .filter(|v| crate::js::truthy(Some(v)));
        }
    }
    if token.is_none() {
        if let Some(t) = tg.get("botToken").and_then(Value::as_str) {
            token = Some(t.to_string());
        }
    }
    if approvers.is_none() {
        approvers = tg.get("approvers");
    }
    let token = token.filter(|t| !t.is_empty())?;
    let mut allowed_user_ids: Vec<i64> = Vec::new();
    if let Some(list) = approvers.and_then(Value::as_array) {
        for item in list {
            let n = match item {
                Value::String(s) => Some(crate::mcp::js_number(s)),
                Value::Number(n) => n.as_f64(),
                _ => None,
            };
            if let Some(n) = n {
                if n.is_finite() && n.fract() == 0.0 {
                    allowed_user_ids.push(n as i64);
                }
            }
        }
    }
    Some((token, allowed_user_ids))
}

fn sniff_open_claw_telegram(path: &Path) -> Option<(String, Vec<i64>)> {
    let content = fs::read_to_string(path).ok()?;
    let parsed: Value = serde_json::from_str(&content).ok()?;
    parse_open_claw_telegram(&parsed)
}

fn maybe_import_openclaw_telegram(
    config: &Config,
    openclaw_config_path: Option<&Path>,
    out: &mut dyn Write,
) -> Result<(), String> {
    let openclaw_json_path = default_openclaw_path(openclaw_config_path);
    let Some((token, allowed_user_ids)) = sniff_open_claw_telegram(&openclaw_json_path) else {
        let _ = writeln!(
            out,
            "\n(no openclaw telegram config at {}; skipping)",
            openclaw_json_path.display()
        );
        return Ok(());
    };
    update_config_toml(&config.config_path, |toml| {
        set_in(
            toml,
            &["channels", "telegram", "token"],
            toml::Value::String(token.clone()),
        );
        set_in(
            toml,
            &["channels", "telegram", "poll_timeout_s"],
            toml::Value::Integer(30),
        );
        set_in(
            toml,
            &["channels", "telegram", "allowed_user_ids"],
            toml::Value::Array(
                allowed_user_ids
                    .iter()
                    .map(|id| toml::Value::Integer(*id))
                    .collect(),
            ),
        );
    })
    .map_err(|e| format!("could not write {}: {e}", config.config_path.display()))?;
    let users = if allowed_user_ids.is_empty() {
        "(none — anyone)".to_string()
    } else {
        allowed_user_ids
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    };
    let _ = write!(
        out,
        "\nimported telegram config from {}:\n  token: {}\n  allowed users: {}\n  written to {}\n",
        openclaw_json_path.display(),
        mask_token(&token),
        users,
        config.config_path.display()
    );
    Ok(())
}

fn maybe_import_openclaw_voice(
    config: &Config,
    persona: &str,
    openclaw_config_path: Option<&Path>,
    out: &mut dyn Write,
) {
    let openclaw_json_path = default_openclaw_path(openclaw_config_path);
    let Ok(content) = fs::read_to_string(&openclaw_json_path) else {
        return;
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&content) else {
        return;
    };
    let Some(v) = crate::voice::parse_open_claw_voice(Some(&parsed)) else {
        return;
    };
    let mut write_secret =
        |c: &Config, name: &str, value: &str, p: &str| set_persona_secret(c, name, value, Some(p));
    if let Err(e) =
        crate::voice_cli::apply_voice_config(config, persona, &v.config, None, &mut write_secret)
    {
        let _ = writeln!(out, "\nvoice config import failed: {e}");
        return;
    }
    let provider = v.config.provider.as_str();
    match &v.imported_key {
        Some(key) => {
            let dir = config.personas_dir.join(persona);
            let existing = crate::embedding_cli::persona_vault_secret(&dir, &key.var);
            if existing.is_none() {
                let r = set_persona_secret(config, &key.var, &key.value, Some(persona));
                let _ = write!(
                    out,
                    "\nimported voice config from {}:\n  provider: {}\n",
                    openclaw_json_path.display(),
                    provider
                );
                if r.ok {
                    let _ = writeln!(
                        out,
                        "  api key:  {} (saved to the {persona} vault — was empty before)",
                        key.var
                    );
                } else {
                    let _ = writeln!(
                        out,
                        "  api key:  {} FAILED to save ({}); run `phantombot voice`",
                        key.var,
                        r.error.unwrap_or_default()
                    );
                }
            } else {
                let _ = write!(
                    out,
                    "\nimported voice metadata from {}:\n  provider: {}\n  api key:  {} already in the {persona} vault (left unchanged)\n",
                    openclaw_json_path.display(),
                    provider,
                    key.var
                );
            }
        }
        None => {
            let _ = write!(
                out,
                "\nimported voice metadata from {}:\n  provider: {}\n  (no API key in source; run `phantombot voice` to set one)\n",
                openclaw_json_path.display(),
                provider
            );
        }
    }
}

fn maybe_restart_hint(service: &mut dyn ServiceControl, out: &mut dyn Write) {
    if service.is_active() {
        let _ = write!(
            out,
            "\nphantombot is currently running. Restart to pick up the imported persona/config:\n  {}\n",
            crate::services::lifecycle::restart_command(None, None)
        );
    }
}

/// `runImportPersona`: the non-interactive import and the interactive TUI.
pub fn run_import_persona(
    input: RunImportPersonaInput<'_>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let RunImportPersonaInput {
        source,
        as_name,
        overwrite,
        no_telegram,
        personas_dir,
        config,
        state_path,
        openclaw_config_path,
        prompter,
        service,
    } = input;
    let personas_root = personas_dir.unwrap_or(&config.personas_dir);

    let Some(source) = source else {
        return run_import_persona_tui(
            config,
            personas_root,
            state_path,
            no_telegram,
            openclaw_config_path,
            prompter,
            service,
            out,
            err,
        );
    };

    let result = match import_persona(&ImportPersonaInput {
        source: PathBuf::from(source),
        personas_dir: personas_root.to_path_buf(),
        as_name: as_name.map(str::to_string),
        overwrite,
    }) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "error: {e}");
            return 1;
        }
    };

    let scaffold = match ensure_persona_scaffold(&result.target_dir) {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(err, "error: {e}");
            return 1;
        }
    };

    let _ = writeln!(
        out,
        "imported persona '{}' to {}",
        result.name,
        result.target_dir.display()
    );
    let _ = writeln!(out, "copied ({}):", result.copied.len());
    for f in &result.copied {
        let _ = writeln!(out, "  {f}");
    }
    if !result.skipped.is_empty() {
        let _ = writeln!(out, "skipped ({}):", result.skipped.len());
        for f in &result.skipped {
            let _ = writeln!(out, "  {f}");
        }
    }
    if !scaffold.created.is_empty() {
        let _ = writeln!(out, "scaffolded ({}):", scaffold.created.len());
        for f in &scaffold.created {
            let _ = writeln!(out, "  {f}");
        }
    }

    {
        let mut write_out = |s: &str| {
            let _ = out.write_all(s.as_bytes());
        };
        if let Err(e) =
            adopt_as_default_if_missing_in(config, &result.name, &mut write_out, state_path)
        {
            let _ = writeln!(err, "error: {e}");
            return 1;
        }
    }

    let _ = out.write_all(
        b"\nNote: conversation history was NOT imported (phantombot v1 has no transcript importer).\n",
    );

    if !no_telegram {
        if let Err(e) = maybe_import_openclaw_telegram(config, openclaw_config_path, out) {
            let _ = writeln!(err, "error: {e}");
            return 1;
        }
    }
    maybe_import_openclaw_voice(config, &result.name, openclaw_config_path, out);

    maybe_restart_hint(service, out);
    0
}

#[allow(clippy::too_many_arguments)]
fn run_import_persona_tui(
    config: &Config,
    personas_root: &Path,
    state_path: &Path,
    no_telegram: bool,
    openclaw_config_path: Option<&Path>,
    prompter: &mut dyn Prompter,
    service: &mut dyn ServiceControl,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    prompter.intro("Import persona");

    let current_default = config.default_persona.clone();
    if exists_dir(&config.personas_dir.join(&current_default)) {
        prompter.note(
            "Status",
            &format!(
                "Current default: {current_default}\n  {}",
                config.personas_dir.join(&current_default).display()
            ),
        );
    } else {
        prompter.note(
            "Status",
            &format!("No persona configured yet (default would be '{current_default}')."),
        );
    }

    let archives = list_archives(personas_root).unwrap_or_default();
    let archive_label = if archives.is_empty() {
        "Restore an archived persona (none yet)".to_string()
    } else {
        format!("Restore an archived persona ({} available)", archives.len())
    };
    let options = vec![
        PromptOption {
            value: "path".to_string(),
            label: "Import from OpenClaw (an existing OpenClaw agent directory)".to_string(),
            hint: None,
        },
        PromptOption {
            value: "archive".to_string(),
            label: archive_label,
            hint: archives
                .is_empty()
                .then(|| "create-persona archives auto on overwrite".to_string()),
        },
        PromptOption {
            value: "cancel".to_string(),
            label: "Cancel".to_string(),
            hint: None,
        },
    ];
    let choice = prompter.choose(&ChoosePrompt {
        title: "What do you want to do?".to_string(),
        description: None,
        initial: None,
        options,
    });
    let Some(choice) = choice else {
        prompter.outro("cancelled");
        return 0;
    };
    if choice == "cancel" {
        prompter.outro("cancelled");
        return 0;
    }
    if choice == "path" {
        return import_from_path(
            config,
            personas_root,
            state_path,
            no_telegram,
            openclaw_config_path,
            prompter,
            service,
            out,
            err,
        );
    }
    restore_from_archive(config, state_path, &archives, prompter, service, out)
}

#[allow(clippy::too_many_arguments)]
fn import_from_path(
    config: &Config,
    personas_root: &Path,
    state_path: &Path,
    no_telegram: bool,
    openclaw_config_path: Option<&Path>,
    prompter: &mut dyn Prompter,
    service: &mut dyn ServiceControl,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let source_path = loop {
        let Some(value) = prompter.value(&ValuePrompt {
            title: "Path to the OpenClaw agent directory".to_string(),
            hint: Some("/home/me/clawd".to_string()),
            masked: false,
            initial: None,
            allow_empty: false,
        }) else {
            prompter.outro("cancelled");
            return 0;
        };
        if value.is_empty() {
            let _ = writeln!(out, "path is required");
            continue;
        }
        if !Path::new(&value).exists() {
            let _ = writeln!(out, "path does not exist: {value}");
            continue;
        }
        break value;
    };

    let Some(as_name) = prompter.value(&ValuePrompt {
        title: "Target persona name (Enter to use the source basename)".to_string(),
        hint: None,
        masked: false,
        initial: Some(String::new()),
        allow_empty: true,
    }) else {
        prompter.outro("cancelled");
        return 0;
    };
    let target = Some(as_name.trim().to_string()).filter(|s| !s.is_empty());

    if let Some(target) = &target {
        if exists_dir(&config.personas_dir.join(target)) {
            let ok = prompter.confirm(&ConfirmPrompt {
                title: format!(
                    "Persona '{target}' already exists. Overwrite (current dir will be archived)?"
                ),
                detail: None,
                initial: Some(false),
            });
            if ok != Some(true) {
                prompter.outro("cancelled");
                return 0;
            }
        }
    }

    let result = match import_persona(&ImportPersonaInput {
        source: PathBuf::from(&source_path),
        personas_dir: personas_root.to_path_buf(),
        as_name: target,
        overwrite: true,
    }) {
        Ok(r) => r,
        Err(e) => {
            prompter.outro(&format!("error: {e}"));
            return 1;
        }
    };
    let scaffold = match ensure_persona_scaffold(&result.target_dir) {
        Ok(s) => s,
        Err(e) => {
            prompter.outro(&format!("error: {e}"));
            return 1;
        }
    };
    prompter.note(
        "Imported",
        &format!(
            "imported '{}' to {}\ncopied: {} file(s)\nskipped: {} file(s)\nscaffolded: {} new file(s)",
            result.name,
            result.target_dir.display(),
            result.copied.len(),
            result.skipped.len(),
            scaffold.created.len()
        ),
    );

    {
        let mut write_out = |s: &str| {
            let _ = out.write_all(s.as_bytes());
        };
        if let Err(e) =
            adopt_as_default_if_missing_in(config, &result.name, &mut write_out, state_path)
        {
            let _ = writeln!(err, "error: {e}");
            return 1;
        }
    }

    if !no_telegram {
        if let Err(e) = maybe_import_openclaw_telegram(config, openclaw_config_path, out) {
            let _ = writeln!(err, "error: {e}");
            return 1;
        }
    }
    maybe_restart_hint(service, out);
    prompter.outro("done");
    0
}

fn restore_from_archive(
    config: &Config,
    state_path: &Path,
    archives: &[ArchivedPersona],
    prompter: &mut dyn Prompter,
    service: &mut dyn ServiceControl,
    out: &mut dyn Write,
) -> i32 {
    if archives.is_empty() {
        prompter.outro(
            "no archives to restore. create-persona archives the previous persona automatically when you overwrite one.",
        );
        return 0;
    }

    let options: Vec<PromptOption> = archives
        .iter()
        .map(|a| {
            let iso = crate::js::iso(a.archived_at);
            let stamp: String = iso.chars().take(19).collect();
            PromptOption {
                value: a.archive_name.clone(),
                label: format!("{}  ({stamp}Z)", a.name),
                hint: Some(a.dir.display().to_string()),
            }
        })
        .collect();
    let Some(pick) = prompter.choose(&ChoosePrompt {
        title: "Choose an archive to restore".to_string(),
        description: None,
        initial: None,
        options,
    }) else {
        prompter.outro("cancelled");
        return 0;
    };
    let Some(chosen) = archives.iter().find(|a| a.archive_name == pick) else {
        prompter.outro("cancelled");
        return 0;
    };

    let as_name = loop {
        let Some(value) = prompter.value(&ValuePrompt {
            title: format!("Restore as (Enter to keep '{}')", chosen.name),
            hint: Some(chosen.name.clone()),
            masked: false,
            initial: Some(chosen.name.clone()),
            allow_empty: true,
        }) else {
            prompter.outro("cancelled");
            return 0;
        };
        let trimmed = value.trim();
        if trimmed.is_empty() {
            break chosen.name.clone();
        }
        if !persona_name_re().is_match(trimmed) {
            let _ = writeln!(out, "use lowercase letters, digits, '-', '_'");
            continue;
        }
        break trimmed.to_string();
    };

    if exists_dir(&config.personas_dir.join(&as_name)) {
        let ok = prompter.confirm(&ConfirmPrompt {
            title: format!(
                "Persona '{as_name}' already exists. Overwrite (current dir will be archived)?"
            ),
            detail: None,
            initial: Some(false),
        });
        if ok != Some(true) {
            prompter.outro("cancelled");
            return 0;
        }
    }

    let r = match apply_restore(config, chosen, &as_name) {
        Ok(r) => r,
        Err(e) => {
            prompter.outro(&format!("error: {e}"));
            return 1;
        }
    };
    if let Err(e) = ensure_persona_scaffold(&r.dir) {
        prompter.outro(&format!("error: {e}"));
        return 1;
    }
    let mut message = format!("restored to {}", r.dir.display());
    if let Some(also) = &r.also_archived {
        message.push_str(&format!(
            "\nprevious '{as_name}' archived to {}",
            also.dir.display()
        ));
    }
    prompter.note("Restored", &message);

    {
        let mut write_out = |s: &str| {
            let _ = out.write_all(s.as_bytes());
        };
        if let Err(e) = adopt_as_default_if_missing_in(config, &r.name, &mut write_out, state_path)
        {
            prompter.outro(&format!("error: {e}"));
            return 1;
        }
    }

    maybe_restart_hint(service, out);
    prompter.outro("done");
    0
}

// ---------------------------------------------------------------------------
// persona new
// ---------------------------------------------------------------------------

pub struct PersonaNewInput<'a> {
    pub name: &'a str,
    pub autostart: bool,
    pub make_default: bool,
    pub identity: Option<&'a str>,
    pub tone: Option<PersonaTone>,
    pub expertise: Option<&'a [String]>,
    pub owner: Option<&'a str>,
    pub config: &'a mut Config,
    pub state_path: &'a Path,
}

/// `runPersonaNew`: a non-interactive persona creator. Never takes `/update`
/// and `/restart` unless `--default` was passed (except the adopt-if-missing
/// rule inherited from `applyPersona`).
pub fn run_persona_new(
    input: PersonaNewInput<'_>,
    sync: &mut dyn FnMut(&[String]) -> Result<(), String>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let PersonaNewInput {
        name,
        autostart,
        make_default,
        identity,
        tone,
        expertise,
        owner,
        config,
        state_path,
    } = input;
    let name = name.trim();
    if name.is_empty() || !valid_persona_name(name) {
        let _ = err.write_all(
            b"phantombot persona new: name must be lowercase letters, digits, '-' or '_', and start with a letter or digit\n",
        );
        return 2;
    }
    if list_persona_dirs(config).iter().any(|p| p == name) {
        let _ = writeln!(err, "phantombot persona new: '{name}' already exists");
        return 2;
    }

    let result = match apply_persona_in(
        config,
        &CreatePersonaInput {
            name: name.to_string(),
            identity: identity
                .map(str::to_string)
                .unwrap_or_else(|| format!("a phantom called {name}")),
            tone: tone.unwrap_or(PersonaTone::Professional),
            expertise: expertise.map(<[String]>::to_vec).unwrap_or_default(),
            owner: owner.map(str::to_string),
            hard_rules: String::new(),
            greeting: String::new(),
            set_default: make_default,
            soul: None,
        },
        state_path,
    ) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "phantombot persona new: {e}");
            return 1;
        }
    };

    if autostart {
        let mut picked = config.autostart_personas.clone().unwrap_or_default();
        picked.push(name.to_string());
        let list = match write_autostart_personas(config, &picked) {
            Ok(list) => list,
            Err(e) => {
                let _ = writeln!(err, "phantombot persona new: {e}");
                return 1;
            }
        };
        let _ = writeln!(out, "autostart: {}", list.join(", "));
        let served = served_personas(&config.default_persona, &list);
        if let Err(e) = sync(&served) {
            let _ = writeln!(
                err,
                "warning: could not provision the heartbeat timer instance: {e}"
            );
        }
    }

    let _ = writeln!(out, "created {} at {}", result.name, result.dir.display());
    if result.set_default {
        let _ = writeln!(
            out,
            "{name} is now the default persona — it owns /update and /restart"
        );
    } else if result.adopted_as_default {
        let _ = writeln!(
            out,
            "{name} was adopted as the default persona because the configured default had no directory"
        );
    }
    let _ = out.write_all("run `phantombot restart` to start its channels\n".as_bytes());
    0
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel_setup::testing::FakePrompter;
    use crate::cli_restart::testing::FakeService;
    use crate::config::persona_config::read_config_toml;
    use std::sync::Mutex;

    /// `PHANTOMBOT_PERSONA` is process-wide: serialize the switch tests that
    /// read it (or could race one that sets it).
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn make_config(dir: &Path) -> Config {
        fs::create_dir_all(dir.join("personas")).unwrap();
        let mut c = crate::embedding_cli::tests::cfg(dir, Value::Null);
        c.personas_dir = dir.join("personas");
        c.config_path = dir.join("config.toml");
        c.default_persona = "phantom".to_string();
        c.autostart_personas = None;
        c
    }

    #[allow(clippy::too_many_arguments)]
    fn switch<'a>(
        c: &'a Config,
        state_path: &'a Path,
        p: &'a mut FakePrompter,
        svc: &'a mut FakeService,
        name: &'a str,
        yes: bool,
        is_interactive: Option<bool>,
        confirm: Option<&'a mut dyn FnMut(&str) -> bool>,
    ) -> (i32, String, String) {
        switch_env(
            c,
            state_path,
            p,
            svc,
            name,
            yes,
            is_interactive,
            confirm,
            None,
        )
    }

    /// Like [`switch`], with `PHANTOMBOT_PERSONA` pinned for the call (the
    /// ambient value is restored afterwards).
    #[allow(clippy::too_many_arguments)]
    fn switch_env<'a>(
        c: &'a Config,
        state_path: &'a Path,
        p: &'a mut FakePrompter,
        svc: &'a mut FakeService,
        name: &'a str,
        yes: bool,
        is_interactive: Option<bool>,
        confirm: Option<&'a mut dyn FnMut(&str) -> bool>,
        agent: Option<&str>,
    ) -> (i32, String, String) {
        let saved = std::env::var("PHANTOMBOT_PERSONA").ok();
        match agent {
            Some(a) => std::env::set_var("PHANTOMBOT_PERSONA", a),
            None => std::env::remove_var("PHANTOMBOT_PERSONA"),
        }
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_switch_persona(
            SwitchPersonaInput {
                name,
                yes,
                is_interactive,
                confirm,
                config: c,
                state_path,
                prompter: p,
                service: svc,
            },
            &mut out,
            &mut err,
        );
        match saved {
            Some(v) => std::env::set_var("PHANTOMBOT_PERSONA", v),
            None => std::env::remove_var("PHANTOMBOT_PERSONA"),
        }
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    fn input(name: &str) -> CreatePersonaInput {
        CreatePersonaInput {
            name: name.to_string(),
            identity: "a curious assistant".to_string(),
            tone: PersonaTone::Blunt,
            expertise: vec!["Coding".to_string()],
            owner: None,
            hard_rules: String::new(),
            greeting: String::new(),
            set_default: false,
            soul: None,
        }
    }

    // -- CreatePersonaInput / applyPersona ---------------------------------

    #[test]
    fn apply_persona_writes_soul_identity_and_memory() {
        let t = tempfile::tempdir().unwrap();
        let c = make_config(t.path());
        let state = t.path().join("state.json");
        let r = apply_persona_in(&c, &input("robbie"), &state).unwrap();
        assert_eq!(r.dir, c.personas_dir.join("robbie"));
        let soul = fs::read_to_string(r.dir.join("SOUL.md")).unwrap();
        let identity = fs::read_to_string(r.dir.join("IDENTITY.md")).unwrap();
        let mem = fs::read_to_string(r.dir.join("MEMORY.md")).unwrap();
        assert!(soul.contains("# Soul"));
        assert!(soul.contains("be compact"));
        assert!(!soul.contains("robbie"));
        assert!(identity.contains("# robbie"));
        assert!(identity.contains("a curious assistant"));
        assert!(identity.contains("Tone: **blunt**"));
        assert!(identity.contains("- Coding"));
        assert!(!r.dir.join("BOOT.md").exists());
        assert!(mem.contains("robbie — persistent memory"));
    }

    #[test]
    fn apply_persona_set_default_updates_state() {
        let t = tempfile::tempdir().unwrap();
        let c = make_config(t.path());
        let state = t.path().join("state.json");
        let mut inp = input("robbie");
        inp.set_default = true;
        apply_persona_in(&c, &inp, &state).unwrap();
        let s = state::load_state_in(&state).unwrap();
        assert_eq!(s.default_persona.as_deref(), Some("robbie"));
    }

    #[test]
    fn apply_persona_archives_an_existing_persona_before_overwriting() {
        let t = tempfile::tempdir().unwrap();
        let c = make_config(t.path());
        let state = t.path().join("state.json");
        apply_persona_in(&c, &input("robbie"), &state).unwrap();
        let mut second = input("robbie");
        second.identity = "v2".to_string();
        second.tone = PersonaTone::Casual;
        let r = apply_persona_in(&c, &second, &state).unwrap();
        let archived = r.archived.expect("archived");
        assert_eq!(archived.name, "robbie");
        let archives = list_archives(&c.personas_dir).unwrap();
        assert_eq!(archives.len(), 1);
        assert_eq!(archives[0].name, "robbie");
    }

    #[test]
    fn apply_persona_set_default_false_leaves_a_live_default_alone() {
        let t = tempfile::tempdir().unwrap();
        let c = make_config(t.path());
        let state = t.path().join("state.json");
        fs::create_dir_all(c.personas_dir.join("phantom")).unwrap();
        fs::write(c.personas_dir.join("phantom").join("BOOT.md"), "# id").unwrap();
        let r = apply_persona_in(&c, &input("x"), &state).unwrap();
        assert!(!r.adopted_as_default);
        let s = state::load_state_in(&state).unwrap();
        assert_eq!(s.default_persona, None);
    }

    #[test]
    fn apply_persona_set_default_false_adopts_when_default_has_no_dir() {
        let t = tempfile::tempdir().unwrap();
        let c = make_config(t.path());
        let state = t.path().join("state.json");
        let r = apply_persona_in(&c, &input("robbie"), &state).unwrap();
        assert!(r.adopted_as_default);
        let s = state::load_state_in(&state).unwrap();
        assert_eq!(s.default_persona.as_deref(), Some("robbie"));
    }

    // -- Switch ------------------------------------------------------------

    #[test]
    fn switch_missing_persona_dir_reports_available() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let c = make_config(t.path());
        let state = t.path().join("state.json");
        fs::create_dir_all(c.personas_dir.join("phantom")).unwrap();
        fs::create_dir_all(c.personas_dir.join("robbie")).unwrap();
        let mut p = FakePrompter::default();
        let mut svc = FakeService::default();
        let (code, _out, err) = switch(&c, &state, &mut p, &mut svc, "missing", true, None, None);
        assert_eq!(code, 1);
        assert!(err.contains("'missing' not found"));
        assert!(err.contains("available:") && err.contains("phantom"));
        assert!(err.contains("robbie"));
    }

    #[test]
    fn switch_missing_persona_dir_with_none_reports_distinct_hint() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let c = make_config(t.path());
        let state = t.path().join("state.json");
        let mut p = FakePrompter::default();
        let mut svc = FakeService::default();
        let (code, _out, err) = switch(&c, &state, &mut p, &mut svc, "anything", true, None, None);
        assert_eq!(code, 1);
        assert!(err.contains("no personas exist yet"));
    }

    #[test]
    fn switch_happy_path_writes_state() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let c = make_config(t.path());
        let state = t.path().join("state.json");
        fs::create_dir_all(c.personas_dir.join("robbie")).unwrap();
        let mut p = FakePrompter::default();
        let mut svc = FakeService::default();
        let (code, out, _err) = switch(&c, &state, &mut p, &mut svc, "robbie", true, None, None);
        assert_eq!(code, 0);
        assert!(out.contains("→ 'robbie'"));
        let s = state::load_state_in(&state).unwrap();
        assert_eq!(s.default_persona.as_deref(), Some("robbie"));
    }

    #[test]
    fn switch_non_tty_without_yes_refuses() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let c = make_config(t.path());
        let state = t.path().join("state.json");
        fs::create_dir_all(c.personas_dir.join("robbie")).unwrap();
        fs::write(&state, r#"{"default_persona":"phantom"}"#).unwrap();
        let mut p = FakePrompter::default();
        let mut svc = FakeService::default();
        let (code, _out, err) = switch(
            &c,
            &state,
            &mut p,
            &mut svc,
            "robbie",
            false,
            Some(false),
            None,
        );
        assert_eq!(code, 2);
        assert!(err.contains("--yes"));
        let s = state::load_state_in(&state).unwrap();
        assert_eq!(s.default_persona.as_deref(), Some("phantom"));
    }

    #[test]
    fn switch_confirm_false_cancels_without_writing_state() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let c = make_config(t.path());
        let state = t.path().join("state.json");
        fs::create_dir_all(c.personas_dir.join("robbie")).unwrap();
        fs::write(&state, r#"{"default_persona":"phantom"}"#).unwrap();
        let mut p = FakePrompter::default();
        let mut svc = FakeService::default();
        let mut confirm = |_: &str| false;
        let (code, out, _err) = switch(
            &c,
            &state,
            &mut p,
            &mut svc,
            "robbie",
            false,
            None,
            Some(&mut confirm),
        );
        assert_eq!(code, 0);
        assert!(out.contains("cancelled"));
        let s = state::load_state_in(&state).unwrap();
        assert_eq!(s.default_persona.as_deref(), Some("phantom"));
    }

    #[test]
    fn switch_agent_context_refuses() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let c = make_config(t.path());
        let state = t.path().join("state.json");
        fs::create_dir_all(c.personas_dir.join("alma")).unwrap();
        fs::write(&state, r#"{"default_persona":"paco"}"#).unwrap();
        let mut p = FakePrompter::default();
        let mut svc = FakeService::default();
        let (code, _out, err) = switch_env(
            &c,
            &state,
            &mut p,
            &mut svc,
            "alma",
            true,
            None,
            None,
            Some("alma"),
        );
        assert_eq!(code, 2);
        assert!(err.contains("PHANTOMBOT_PERSONA"));
        let s = state::load_state_in(&state).unwrap();
        assert_eq!(s.default_persona.as_deref(), Some("paco"));
    }

    #[test]
    fn switch_agent_context_refuses_other_target_even_with_yes() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let c = make_config(t.path());
        let state = t.path().join("state.json");
        fs::create_dir_all(c.personas_dir.join("alma")).unwrap();
        fs::create_dir_all(c.personas_dir.join("paco")).unwrap();
        fs::write(&state, r#"{"default_persona":"phantom"}"#).unwrap();
        let mut p = FakePrompter::default();
        let mut svc = FakeService::default();
        let (code, _out, err) = switch_env(
            &c,
            &state,
            &mut p,
            &mut svc,
            "paco",
            true,
            None,
            None,
            Some("alma"),
        );
        assert_eq!(code, 2);
        assert!(err.contains("PHANTOMBOT_PERSONA"));
        let s = state::load_state_in(&state).unwrap();
        assert_eq!(s.default_persona.as_deref(), Some("phantom"));
    }

    #[test]
    fn switch_interactive_confirm_true_persists() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let c = make_config(t.path());
        let state = t.path().join("state.json");
        fs::create_dir_all(c.personas_dir.join("robbie")).unwrap();
        fs::write(&state, r#"{"default_persona":"phantom"}"#).unwrap();
        let mut p = FakePrompter::new(&["yes"]);
        let mut svc = FakeService::default();
        let (code, _out, _err) = switch(
            &c,
            &state,
            &mut p,
            &mut svc,
            "robbie",
            false,
            Some(true),
            None,
        );
        assert_eq!(code, 0);
        assert_eq!(p.confirms.len(), 1);
        assert!(p.confirms[0].title.contains("robbie"));
        let s = state::load_state_in(&state).unwrap();
        assert_eq!(s.default_persona.as_deref(), Some("robbie"));
    }

    #[test]
    fn switch_interactive_confirm_false_cancels() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let c = make_config(t.path());
        let state = t.path().join("state.json");
        fs::create_dir_all(c.personas_dir.join("robbie")).unwrap();
        fs::write(&state, r#"{"default_persona":"phantom"}"#).unwrap();
        let mut p = FakePrompter::new(&["no"]);
        let mut svc = FakeService::default();
        let (code, out, _err) = switch(
            &c,
            &state,
            &mut p,
            &mut svc,
            "robbie",
            false,
            Some(true),
            None,
        );
        assert_eq!(code, 0);
        assert!(out.contains("cancelled"));
        let s = state::load_state_in(&state).unwrap();
        assert_eq!(s.default_persona.as_deref(), Some("phantom"));
    }

    #[test]
    fn switch_concurrent_writer_fields_survive() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let c = make_config(t.path());
        let state = t.path().join("state.json");
        fs::create_dir_all(c.personas_dir.join("robbie")).unwrap();
        fs::write(
            &state,
            r#"{"default_persona":"phantom","harness_bins":{"claude":"/usr/bin/claude"}}"#,
        )
        .unwrap();
        let mut p = FakePrompter::default();
        let mut svc = FakeService::default();
        let state_for_confirm = state.clone();
        let mut confirm = |_: &str| {
            fs::write(
                &state_for_confirm,
                r#"{"default_persona":"alma","harness_bins":{"claude":"/opt/new/claude"}}"#,
            )
            .unwrap();
            true
        };
        let (code, out, _err) = switch(
            &c,
            &state,
            &mut p,
            &mut svc,
            "robbie",
            false,
            None,
            Some(&mut confirm),
        );
        assert_eq!(code, 0);
        let s = state::load_state_in(&state).unwrap();
        assert_eq!(s.default_persona.as_deref(), Some("robbie"));
        assert_eq!(
            s.harness_bins
                .as_ref()
                .unwrap()
                .get("claude")
                .map(String::as_str),
            Some("/opt/new/claude")
        );
        assert!(out.contains("'alma' → 'robbie'"));
    }

    #[test]
    fn switch_already_current_is_a_noop() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let c = make_config(t.path());
        let state = t.path().join("state.json");
        fs::create_dir_all(c.personas_dir.join("phantom")).unwrap();
        fs::write(&state, r#"{"default_persona":"phantom"}"#).unwrap();
        let mut p = FakePrompter::default();
        let mut svc = FakeService::default();
        let (code, out, _err) = switch(&c, &state, &mut p, &mut svc, "phantom", false, None, None);
        assert_eq!(code, 0);
        assert!(out.contains("already the default"));
    }

    // -- Dispatch ----------------------------------------------------------

    #[test]
    fn import_with_positional_name_is_refused() {
        let t = tempfile::tempdir().unwrap();
        let c = make_config(t.path());
        let state = t.path().join("state.json");
        let mut p = FakePrompter::default();
        let mut svc = FakeService::default();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_persona_with(
            &c,
            &state,
            &mut p,
            &mut svc,
            Some("robbie"),
            Some("/tmp/somewhere"),
            None,
            false,
            false,
            &mut out,
            &mut err,
        );
        assert_eq!(code, 2);
        assert!(String::from_utf8(err)
            .unwrap()
            .contains("don't combine --import"));
    }

    #[test]
    fn positional_name_routes_to_switch() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let c = make_config(t.path());
        let state = t.path().join("state.json");
        fs::create_dir_all(c.personas_dir.join("robbie")).unwrap();
        let mut p = FakePrompter::default();
        let mut svc = FakeService::default();
        let saved = std::env::var("PHANTOMBOT_PERSONA").ok();
        std::env::remove_var("PHANTOMBOT_PERSONA");
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_persona_with(
            &c,
            &state,
            &mut p,
            &mut svc,
            Some("robbie"),
            None,
            None,
            false,
            true,
            &mut out,
            &mut err,
        );
        match saved {
            Some(v) => std::env::set_var("PHANTOMBOT_PERSONA", v),
            None => std::env::remove_var("PHANTOMBOT_PERSONA"),
        }
        assert_eq!(code, 0);
        assert!(String::from_utf8(out).unwrap().contains("→ 'robbie'"));
    }

    // -- Autostart picker --------------------------------------------------

    #[test]
    fn autostart_writes_the_chosen_personas_to_host_config() {
        let t = tempfile::tempdir().unwrap();
        let mut c = make_config(t.path());
        let mut p = FakePrompter::new(&["1"]);
        let mut svc = FakeService::default();
        let personas = vec!["phantom".to_string(), "lena".to_string(), "kai".to_string()];
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut sync = |_: &[String]| Ok(());
        let code = run_autostart_picker(
            AutostartPickerInput {
                config: &mut c,
                personas: &personas,
                service: &mut svc,
                prompter: &mut p,
            },
            &mut sync,
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0);
        let toml = read_config_toml(&c.config_path).unwrap_or_default();
        let list: Vec<String> = toml
            .get("autostart_personas")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(list, vec!["lena".to_string()]);
        assert!(String::from_utf8(out).unwrap().contains("phantom + lena"));
        // The default persona must not even be offered.
        let hint = p.values[0].hint.clone().unwrap_or_default();
        assert!(hint.contains("lena") && hint.contains("kai"));
        assert!(!hint.contains("phantom"));
    }

    #[test]
    fn autostart_syncs_heartbeat_instances_to_the_served_set() {
        let t = tempfile::tempdir().unwrap();
        let mut c = make_config(t.path());
        let mut p = FakePrompter::new(&["2"]);
        let mut svc = FakeService::default();
        let personas = vec!["phantom".to_string(), "lena".to_string(), "kai".to_string()];
        let mut synced: Option<Vec<String>> = None;
        let mut sync = |list: &[String]| {
            synced = Some(list.to_vec());
            Ok(())
        };
        let mut out = Vec::new();
        let mut err = Vec::new();
        run_autostart_picker(
            AutostartPickerInput {
                config: &mut c,
                personas: &personas,
                service: &mut svc,
                prompter: &mut p,
            },
            &mut sync,
            &mut out,
            &mut err,
        );
        assert_eq!(synced, Some(vec!["phantom".to_string(), "kai".to_string()]));
    }

    #[test]
    fn autostart_clearing_removes_the_key() {
        let t = tempfile::tempdir().unwrap();
        let mut c = make_config(t.path());
        c.autostart_personas = Some(vec!["lena".to_string()]);
        let mut p = FakePrompter::new(&["-"]);
        let mut svc = FakeService::default();
        let personas = vec!["phantom".to_string(), "lena".to_string()];
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut sync = |_: &[String]| Ok(());
        let code = run_autostart_picker(
            AutostartPickerInput {
                config: &mut c,
                personas: &personas,
                service: &mut svc,
                prompter: &mut p,
            },
            &mut sync,
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0);
        let toml = read_config_toml(&c.config_path).unwrap_or_default();
        assert!(!toml.contains_key("autostart_personas"));
        assert!(String::from_utf8(out).unwrap().contains("phantom only"));
    }

    #[test]
    fn autostart_preserves_existing_order_and_appends_new() {
        let t = tempfile::tempdir().unwrap();
        let mut c = make_config(t.path());
        c.autostart_personas = Some(vec!["kai".to_string(), "lena".to_string()]);
        let mut p = FakePrompter::new(&["kai,lena,miles"]);
        let mut svc = FakeService::default();
        let personas = vec![
            "phantom".to_string(),
            "lena".to_string(),
            "kai".to_string(),
            "miles".to_string(),
        ];
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut sync = |_: &[String]| Ok(());
        run_autostart_picker(
            AutostartPickerInput {
                config: &mut c,
                personas: &personas,
                service: &mut svc,
                prompter: &mut p,
            },
            &mut sync,
            &mut out,
            &mut err,
        );
        assert_eq!(
            c.autostart_personas,
            Some(vec![
                "kai".to_string(),
                "lena".to_string(),
                "miles".to_string()
            ])
        );
    }

    #[test]
    fn autostart_with_no_other_personas_does_nothing() {
        let t = tempfile::tempdir().unwrap();
        let mut c = make_config(t.path());
        let mut p = FakePrompter::new(&["lena"]);
        let mut svc = FakeService::default();
        let personas = vec!["phantom".to_string()];
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut sync = |_: &[String]| Ok(());
        let code = run_autostart_picker(
            AutostartPickerInput {
                config: &mut c,
                personas: &personas,
                service: &mut svc,
                prompter: &mut p,
            },
            &mut sync,
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0);
        assert!(!c.config_path.exists());
    }

    // -- Import / restore --------------------------------------------------

    #[test]
    fn apply_restore_restores_an_archive() {
        let t = tempfile::tempdir().unwrap();
        let c = make_config(t.path());
        let dir = c.personas_dir.join("kai");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("BOOT.md"), "# kai original").unwrap();
        let archive = archive_persona(&c.personas_dir, "kai").unwrap();
        let r = apply_restore(&c, &archive, "kai").unwrap();
        assert_eq!(r.name, "kai");
        assert!(r.also_archived.is_none());
        assert_eq!(
            fs::read_to_string(dir.join("BOOT.md")).unwrap(),
            "# kai original"
        );
    }

    #[test]
    fn apply_restore_archives_the_target_first() {
        let t = tempfile::tempdir().unwrap();
        let c = make_config(t.path());
        let dir = c.personas_dir.join("kai");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("BOOT.md"), "# original").unwrap();
        let archive = archive_persona(&c.personas_dir, "kai").unwrap();
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("BOOT.md"), "# newer").unwrap();
        let r = apply_restore(&c, &archive, "kai").unwrap();
        assert_eq!(r.also_archived.as_ref().unwrap().name, "kai");
        assert_eq!(list_archives(&c.personas_dir).unwrap().len(), 2);
        assert_eq!(
            fs::read_to_string(dir.join("BOOT.md")).unwrap(),
            "# original"
        );
    }

    fn source_dir(t: &Path) -> PathBuf {
        let source = t.join("openclaw-agent");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("BOOT.md"), "# id").unwrap();
        source
    }

    #[test]
    fn import_hints_restart_when_service_is_active() {
        let t = tempfile::tempdir().unwrap();
        let c = make_config(t.path());
        let source = source_dir(t.path());
        let state = t.path().join("state.json");
        let mut p = FakePrompter::default();
        let mut svc = FakeService {
            active: true,
            ..Default::default()
        };
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_import_persona(
            RunImportPersonaInput {
                source: Some(source.to_str().unwrap()),
                as_name: Some("robbie"),
                overwrite: false,
                no_telegram: true,
                personas_dir: None,
                config: &c,
                state_path: &state,
                openclaw_config_path: Some(&t.path().join("missing.json")),
                prompter: &mut p,
                service: &mut svc,
            },
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0);
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("phantombot is currently running"));
        assert!(out.contains("systemctl --user restart phantombot"));
    }

    #[test]
    fn import_does_not_hint_restart_when_service_is_inactive() {
        let t = tempfile::tempdir().unwrap();
        let c = make_config(t.path());
        let source = source_dir(t.path());
        let state = t.path().join("state.json");
        let mut p = FakePrompter::default();
        let mut svc = FakeService::default();
        let mut out = Vec::new();
        let mut err = Vec::new();
        run_import_persona(
            RunImportPersonaInput {
                source: Some(source.to_str().unwrap()),
                as_name: Some("robbie"),
                overwrite: false,
                no_telegram: true,
                personas_dir: None,
                config: &c,
                state_path: &state,
                openclaw_config_path: Some(&t.path().join("missing.json")),
                prompter: &mut p,
                service: &mut svc,
            },
            &mut out,
            &mut err,
        );
        assert!(!String::from_utf8(out)
            .unwrap()
            .contains("phantombot is currently running"));
    }

    #[test]
    fn import_sniffs_the_openclaw_telegram_block() {
        let t = tempfile::tempdir().unwrap();
        let c = make_config(t.path());
        let source = source_dir(t.path());
        let state = t.path().join("state.json");
        let openclaw = t.path().join("openclaw.json");
        fs::write(
            &openclaw,
            r#"{"channels":{"telegram":{"accounts":{"default":{"botToken":"111:secret","execApprovals":{"approvers":["42"]}}}}}}"#,
        )
        .unwrap();
        let mut p = FakePrompter::default();
        let mut svc = FakeService::default();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_import_persona(
            RunImportPersonaInput {
                source: Some(source.to_str().unwrap()),
                as_name: Some("robbie"),
                overwrite: false,
                no_telegram: false,
                personas_dir: None,
                config: &c,
                state_path: &state,
                openclaw_config_path: Some(&openclaw),
                prompter: &mut p,
                service: &mut svc,
            },
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0);
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("imported telegram config from"));
        let cfg = parse_toml(&c.config_path);
        let tg = cfg.get("channels").and_then(|v| v.get("telegram")).unwrap();
        assert_eq!(tg.get("token").and_then(|v| v.as_str()), Some("111:secret"));
        assert_eq!(
            tg.get("poll_timeout_s").and_then(|v| v.as_integer()),
            Some(30)
        );
        let ids: Vec<i64> = tg
            .get("allowed_user_ids")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_integer()).collect())
            .unwrap_or_default();
        assert_eq!(ids, vec![42]);
    }

    fn parse_toml(path: &Path) -> toml::Table {
        fs::read_to_string(path).unwrap().parse().unwrap()
    }

    #[test]
    fn import_skips_telegram_when_openclaw_json_is_missing() {
        let t = tempfile::tempdir().unwrap();
        let c = make_config(t.path());
        let source = source_dir(t.path());
        let state = t.path().join("state.json");
        let mut p = FakePrompter::default();
        let mut svc = FakeService::default();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_import_persona(
            RunImportPersonaInput {
                source: Some(source.to_str().unwrap()),
                as_name: Some("robbie"),
                overwrite: false,
                no_telegram: false,
                personas_dir: None,
                config: &c,
                state_path: &state,
                openclaw_config_path: Some(&t.path().join("missing.json")),
                prompter: &mut p,
                service: &mut svc,
            },
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0);
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("(no openclaw telegram config"));
        assert!(!c.config_path.exists());
    }

    #[test]
    fn import_no_telegram_flag_skips_the_sniff() {
        let t = tempfile::tempdir().unwrap();
        let c = make_config(t.path());
        let source = source_dir(t.path());
        let state = t.path().join("state.json");
        let openclaw = t.path().join("openclaw.json");
        fs::write(
            &openclaw,
            r#"{"channels":{"telegram":{"accounts":{"default":{"botToken":"111:secret"}}}}}"#,
        )
        .unwrap();
        let mut p = FakePrompter::default();
        let mut svc = FakeService::default();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_import_persona(
            RunImportPersonaInput {
                source: Some(source.to_str().unwrap()),
                as_name: Some("robbie"),
                overwrite: false,
                no_telegram: true,
                personas_dir: None,
                config: &c,
                state_path: &state,
                openclaw_config_path: Some(&openclaw),
                prompter: &mut p,
                service: &mut svc,
            },
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0);
        let out = String::from_utf8(out).unwrap();
        assert!(!out.contains("imported telegram config"));
        assert!(!out.contains("(no openclaw telegram config"));
        assert!(!c.config_path.exists());
    }

    #[test]
    fn import_adopts_as_default_on_a_fresh_box() {
        let t = tempfile::tempdir().unwrap();
        let c = make_config(t.path());
        let source = source_dir(t.path());
        let state = t.path().join("state.json");
        let mut p = FakePrompter::default();
        let mut svc = FakeService::default();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_import_persona(
            RunImportPersonaInput {
                source: Some(source.to_str().unwrap()),
                as_name: Some("robbie"),
                overwrite: false,
                no_telegram: true,
                personas_dir: None,
                config: &c,
                state_path: &state,
                openclaw_config_path: Some(&t.path().join("missing.json")),
                prompter: &mut p,
                service: &mut svc,
            },
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0);
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("adopted 'robbie' as default_persona"));
        let s = state::load_state_in(&state).unwrap();
        assert_eq!(s.default_persona.as_deref(), Some("robbie"));
    }

    #[test]
    fn import_leaves_a_working_default_alone() {
        let t = tempfile::tempdir().unwrap();
        let c = make_config(t.path());
        let source = source_dir(t.path());
        let state = t.path().join("state.json");
        fs::create_dir_all(c.personas_dir.join("phantom")).unwrap();
        fs::write(c.personas_dir.join("phantom").join("BOOT.md"), "# id").unwrap();
        let mut p = FakePrompter::default();
        let mut svc = FakeService::default();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_import_persona(
            RunImportPersonaInput {
                source: Some(source.to_str().unwrap()),
                as_name: Some("robbie"),
                overwrite: false,
                no_telegram: true,
                personas_dir: None,
                config: &c,
                state_path: &state,
                openclaw_config_path: Some(&t.path().join("missing.json")),
                prompter: &mut p,
                service: &mut svc,
            },
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0);
        assert!(!String::from_utf8(out).unwrap().contains("adopted"));
        assert!(!state.exists());
    }

    #[test]
    fn openclaw_voice_key_lands_in_the_imported_personas_vault() {
        let t = tempfile::tempdir().unwrap();
        let c = make_config(t.path());
        let source = source_dir(t.path());
        let state = t.path().join("state.json");
        let openclaw = t.path().join("openclaw.json");
        fs::write(
            &openclaw,
            r#"{"talk":{"voiceId":"v-123","apiKey":"el-test-key"}}"#,
        )
        .unwrap();
        let mut p = FakePrompter::default();
        let mut svc = FakeService::default();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_import_persona(
            RunImportPersonaInput {
                source: Some(source.to_str().unwrap()),
                as_name: Some("bob"),
                overwrite: false,
                no_telegram: true,
                personas_dir: None,
                config: &c,
                state_path: &state,
                openclaw_config_path: Some(&openclaw),
                prompter: &mut p,
                service: &mut svc,
            },
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0);
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("saved to the bob vault"), "{out}");
        assert_eq!(
            crate::embedding_cli::persona_vault_secret(
                &c.personas_dir.join("bob"),
                "PHANTOMBOT_ELEVENLABS_API_KEY",
            )
            .as_deref(),
            Some("el-test-key")
        );
        assert!(!c.personas_dir.join("phantom").exists());
    }

    // -- persona new -------------------------------------------------------

    #[test]
    fn valid_persona_name_rules() {
        for name in ["robbie", "kai2", "team-a", "a_b"] {
            assert!(valid_persona_name(name), "{name}");
        }
        for name in ["Robbie", "two words", "../escape", "-lead", ""] {
            assert!(!valid_persona_name(name), "{name}");
        }
    }

    fn new_run(
        c: &mut Config,
        state: &Path,
        name: &str,
        autostart: bool,
        make_default: bool,
    ) -> (i32, String, String, Option<Vec<String>>) {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut synced = None;
        let mut sync = |list: &[String]| {
            synced = Some(list.to_vec());
            Ok(())
        };
        let code = run_persona_new(
            PersonaNewInput {
                name,
                autostart,
                make_default,
                identity: None,
                tone: None,
                expertise: None,
                owner: None,
                config: c,
                state_path: state,
            },
            &mut sync,
            &mut out,
            &mut err,
        );
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
            synced,
        )
    }

    #[test]
    fn persona_new_creates_the_dir_and_reports_where_it_landed() {
        let t = tempfile::tempdir().unwrap();
        let mut c = make_config(t.path());
        let state = t.path().join("state.json");
        let (code, out, _err, _) = new_run(&mut c, &state, "lena", false, false);
        assert_eq!(code, 0);
        assert!(c.personas_dir.join("lena").is_dir());
        assert!(out.contains("created lena"));
    }

    #[test]
    fn persona_new_does_not_become_default_when_one_exists() {
        let t = tempfile::tempdir().unwrap();
        let mut c = make_config(t.path());
        let state = t.path().join("state.json");
        fs::create_dir_all(c.personas_dir.join("robbie")).unwrap();
        let (_code, out, _err, _) = new_run(&mut c, &state, "lena", false, false);
        assert!(!out.contains("is now the default persona"));
    }

    #[test]
    fn persona_new_default_flag_is_honoured() {
        let t = tempfile::tempdir().unwrap();
        let mut c = make_config(t.path());
        let state = t.path().join("state.json");
        fs::create_dir_all(c.personas_dir.join("robbie")).unwrap();
        let (_code, out, _err, _) = new_run(&mut c, &state, "lena", false, true);
        assert!(out.contains("owns /update and /restart"));
    }

    #[test]
    fn persona_new_autostart_writes_the_host_list_and_syncs() {
        let t = tempfile::tempdir().unwrap();
        let mut c = make_config(t.path());
        let state = t.path().join("state.json");
        fs::create_dir_all(c.personas_dir.join("robbie")).unwrap();
        let (_code, out, _err, synced) = new_run(&mut c, &state, "lena", true, false);
        assert!(out.contains("autostart: lena"));
        assert_eq!(c.autostart_personas, Some(vec!["lena".to_string()]));
        assert_eq!(
            synced,
            Some(vec!["phantom".to_string(), "lena".to_string()])
        );
    }

    #[test]
    fn persona_new_refuses_duplicate_and_invalid_names() {
        let t = tempfile::tempdir().unwrap();
        let mut c = make_config(t.path());
        let state = t.path().join("state.json");
        fs::create_dir_all(c.personas_dir.join("robbie")).unwrap();
        let (code, _out, err, _) = new_run(&mut c, &state, "robbie", false, false);
        assert_eq!(code, 2);
        assert!(err.contains("already exists"));
        let (code, _out, err, _) = new_run(&mut c, &state, "Two Words", false, false);
        assert_eq!(code, 2);
        assert!(err.contains("lowercase"));
    }

    #[test]
    fn persona_new_tells_the_caller_a_restart_is_needed() {
        let t = tempfile::tempdir().unwrap();
        let mut c = make_config(t.path());
        let state = t.path().join("state.json");
        let (_code, out, _err, _) = new_run(&mut c, &state, "lena", false, false);
        assert!(out.contains("phantombot restart"));
    }

    // -- CLI tree ----------------------------------------------------------

    #[test]
    fn the_command_tree_carries_its_flags() {
        assert_eq!(PERSONA.name, "persona");
        assert_eq!(PERSONA_ARGS.len(), 5);
        assert_eq!(PERSONA_ARGS[0].name, "name");
        assert!(PERSONA_ARGS[0].kind == ArgKind::Positional);
        assert_eq!(PERSONA_ARGS[1].name, "import");
        assert_eq!(PERSONA_ARGS[2].name, "as");
        assert_eq!(PERSONA_ARGS[3].name, "no-telegram");
        assert_eq!(PERSONA_ARGS[4].name, "yes");
        assert_eq!(PERSONA_NEW.name, "new");
        assert_eq!(PERSONA_NEW_ARGS.len(), 5);
        assert_eq!(PERSONA_NEW_ARGS[0].name, "name");
        assert!(PERSONA_NEW_ARGS[0].required);
        assert_eq!(PERSONA_NEW_ARGS[1].name, "harness");
        assert_eq!(PERSONA_NEW_ARGS[2].name, "autostart");
        assert_eq!(PERSONA_NEW_ARGS[3].name, "default");
        assert_eq!(PERSONA_NEW_ARGS[4].name, "identity");
    }

    #[test]
    fn telegram_import_reports_a_failed_config_write() {
        let t = tempfile::tempdir().unwrap();
        let mut c = make_config(t.path());
        // A directory where the file should be: the read-modify-write fails.
        c.config_path = t.path().join("config-is-a-dir");
        fs::create_dir_all(&c.config_path).unwrap();
        let openclaw = t.path().join("openclaw.json");
        fs::write(
            &openclaw,
            r#"{"channels":{"telegram":{"botToken":"111:secret"}}}"#,
        )
        .unwrap();
        let mut out = Vec::new();
        assert!(maybe_import_openclaw_telegram(&c, Some(&openclaw), &mut out).is_err());
        assert!(!String::from_utf8(out).unwrap().contains("written to"));
    }

    #[test]
    fn parse_openclaw_telegram_handles_both_token_shapes() {
        let modern: Value = serde_json::from_str(
            r#"{"channels":{"telegram":{"accounts":{"default":{"botToken":"111:secret","execApprovals":{"approvers":["42"]}}}}}}"#,
        )
        .unwrap();
        assert_eq!(
            parse_open_claw_telegram(&modern),
            Some(("111:secret".to_string(), vec![42]))
        );
        let legacy: Value = serde_json::from_str(
            r#"{"channels":{"telegram":{"botToken":"222:x","approvers":[7,8.5,"9"]}}}"#,
        )
        .unwrap();
        assert_eq!(
            parse_open_claw_telegram(&legacy),
            Some(("222:x".to_string(), vec![7, 9]))
        );
        let falls_through: Value = serde_json::from_str(
            r#"{"channels":{"telegram":{"botToken":"333:y","approvers":["x"," 5 "],"accounts":{"default":{"botToken":"","execApprovals":{"approvers":null}}}}}}"#,
        )
        .unwrap();
        assert_eq!(
            parse_open_claw_telegram(&falls_through),
            Some(("333:y".to_string(), vec![5]))
        );
        let none: Value = serde_json::from_str(r#"{"channels":{}}"#).unwrap();
        assert_eq!(parse_open_claw_telegram(&none), None);
    }

    #[test]
    fn mask_token_masks_short_and_shows_ends_for_long() {
        assert_eq!(mask_token("short"), "***");
        assert_eq!(mask_token("111:secret"), "***");
        assert_eq!(mask_token("1234567890abcdef"), "123456\u{2026}cdef");
    }
}

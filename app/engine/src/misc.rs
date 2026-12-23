//! `phantombot ask | browser | embedding | heartbeat | voice` (src/cli/{ask,
//! browser,embedding,heartbeat,voice}.ts, R7): the one-shot and configuration
//! command trees.
//!
//! `ask` ([`crate::ask`], the one-shot turn through the persona's harness
//! chain), `heartbeat` ([`crate::heartbeat_cli`], the mechanical 30-minute
//! pass), `embedding` ([`crate::embedding_cli`]) and `voice`
//! ([`crate::voice_cli`], the two setup wizards) run natively. `browser` stays
//! on the TypeScript engine until the Chrome worker is ported, so its run
//! handler hands over. Behind
//! `PHANTOMYARD_CONTRACT_ROUTE=misc` until R9.

use crate::cli::{self, ArgDef, ArgKind, CommandDef, Parent, Parsed};
use crate::version;
use std::io::Write;

/// A run the native side declines (the browser and configuration backends
/// are not ported yet): the TypeScript engine answers that one.
const HAND_OVER: i32 = i32::MIN;

const ASK_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "prompt",
        kind: ArgKind::Positional,
        required: false,
        description: "The prompt to send. Quote it if it has spaces. Pass \"-\" (or pipe stdin and omit it) to read from stdin instead.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "persona",
        kind: ArgKind::String,
        required: false,
        description: "Persona name to use. Default: PHANTOMBOT_PERSONA env, then the configured default persona.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "conversation",
        kind: ArgKind::String,
        required: false,
        description: "Conversation key for history scoping (default: \"cli:ask\"). Only meaningful with --history.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "history",
        kind: ArgKind::Boolean,
        required: false,
        description: "Persist this turn and load prior turns for the conversation. Default off (stateless).",
        default: Some("false"),
        alias: None,
    },
    ArgDef {
        name: "stream",
        kind: ArgKind::Boolean,
        required: false,
        description: "Stream assistant text to stdout as chunks arrive (lower latency for downstream consumers).",
        default: Some("false"),
        alias: None,
    },
];

const BROWSER_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "action",
        kind: ArgKind::Positional,
        required: true,
        description: "open | read | screenshot | click | type | press | scroll | resize | close | stop | list | use",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "value",
        kind: ArgKind::Positional,
        required: false,
        description: "URL for open, CSS selector for click, text for type, key for press, browser for use.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "session",
        kind: ArgKind::String,
        required: false,
        description: "Tab name (default: current conversation, or default in a terminal).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "user-agent",
        kind: ArgKind::String,
        required: false,
        description: "User agent for open; retained per tab. Empty string resets to installed Chrome.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "persona",
        kind: ArgKind::String,
        required: false,
        description: "Persona (default PHANTOMBOT_PERSONA, then configured default).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "dx",
        kind: ArgKind::String,
        required: false,
        description: "Horizontal scroll in pixels (default 0).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "dy",
        kind: ArgKind::String,
        required: false,
        description: "Vertical scroll in pixels.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "width",
        kind: ArgKind::String,
        required: false,
        description: "Viewport width for resize (1..4096).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "height",
        kind: ArgKind::String,
        required: false,
        description: "Viewport height for resize (1..4096).",
        default: None,
        alias: None,
    },
];

const HEARTBEAT_ARGS: &[ArgDef] = &[ArgDef {
    name: "persona",
    kind: ArgKind::String,
    required: false,
    description:
        "Persona name (default: PHANTOMBOT_PERSONA env, then the configured default persona).",
    default: None,
    alias: None,
}];

const VOICE_ARGS: &[ArgDef] = &[ArgDef {
    name: "persona",
    kind: ArgKind::String,
    required: false,
    description: "Persona to configure voice for. Default: PHANTOMBOT_PERSONA env, then the host's default persona.",
    default: None,
    alias: None,
}];

fn hand_over(_a: &Parsed) -> i32 {
    HAND_OVER
}

const ASK: CommandDef = CommandDef {
    name: "ask",
    description: "Run one prompt through the persona and harness chain and print the reply.",
    args: ASK_ARGS,
    subcommands: &[],
    run: Some(ask_run),
};

/// `ask`'s run handler (src/cli/ask.ts): where the prompt comes from, then
/// [`crate::ask::run_ask`].
fn ask_run(a: &Parsed) -> i32 {
    use std::io::IsTerminal;
    let stdin_is_tty = std::io::stdin().is_terminal();
    let prompt_arg = a.text("prompt");
    let source = crate::ask::prompt_source(prompt_arg.as_deref(), a.raw_args(), stdin_is_tty);
    let prompt = match source {
        crate::ask::PromptSource::Missing => {
            let _ = std::io::stderr().write_all(crate::ask::MISSING_PROMPT.as_bytes());
            return 2;
        }
        crate::ask::PromptSource::Arg(p) => p,
        crate::ask::PromptSource::Stdin => {
            let stdin = std::io::stdin();
            let mut lock = stdin.lock();
            match crate::ask::read_all_stdin(&mut lock, stdin_is_tty) {
                Ok(p) => p,
                Err(msg) => {
                    let _ = writeln!(std::io::stderr(), "phantombot ask: {msg}");
                    return 2;
                }
            }
        }
    };
    let mut out = std::io::stdout();
    let mut err = std::io::stderr();
    crate::ask::run_ask(crate::ask::RunAskInput {
        prompt,
        persona: a.truthy_text("persona"),
        conversation: a.truthy_text("conversation"),
        history: a.truthy("history"),
        stream: a.truthy("stream"),
        config: None,
        harnesses: None,
        screen: None,
        memory: None,
        working_dir: None,
        registry_dir: None,
        digest_dir: None,
        out: &mut out,
        err: &mut err,
    })
}

const BROWSER: CommandDef = CommandDef {
    name: "browser",
    description:
        "Browse rendered pages with Chrome: text, screenshots, clicks and typing via Bun.WebView.",
    args: BROWSER_ARGS,
    subcommands: &[],
    run: Some(hand_over),
};

const EMBEDDING: CommandDef = CommandDef {
    name: "embedding",
    description:
        "Configure semantic-memory embeddings: Gemini, an OpenAI-compatible endpoint, or none.",
    args: &[],
    subcommands: &[],
    run: Some(embedding_run),
};

/// `phantombot embedding`: the native wizard ([`crate::embedding_cli`]) over
/// stdin/stdout, the persona's vault and the live one-token embed.
fn embedding_run(_a: &Parsed) -> i32 {
    let stdin = std::io::stdin();
    let mut prompter = crate::cli_prompt::LinePrompter::new(stdin.lock(), std::io::stdout());
    let mut err = std::io::stderr();
    let mut deps = crate::embedding_cli::LiveEmbeddingDeps;
    let code = crate::embedding_cli::run_embedding(crate::embedding_cli::RunEmbeddingInput {
        persona: None,
        config: None,
        prompter: &mut prompter,
        err: &mut err,
        deps: &mut deps,
        service: &mut *crate::services::platform::default_service_control(),
    });
    let _ = err.flush();
    code
}

/// `phantombot heartbeat`: the mechanical 30-minute pass, native on rust
/// ([`crate::heartbeat_cli`]).
fn heartbeat_run(a: &Parsed) -> i32 {
    let persona = a.truthy_text("persona");
    crate::heartbeat_cli::run_heartbeat_cli(persona.as_deref())
}

const HEARTBEAT: CommandDef = CommandDef {
    name: "heartbeat",
    description: "Mechanical 30-minute upkeep: promote captures, refresh the index, embed notes. No model call.",
    args: HEARTBEAT_ARGS,
    subcommands: &[],
    run: Some(heartbeat_run),
};

const VOICE: CommandDef = CommandDef {
    name: "voice",
    description:
        "Configure speech-to-text and text-to-speech providers. Validates the key before saving.",
    args: VOICE_ARGS,
    subcommands: &[],
    run: Some(voice_run),
};

/// `phantombot voice`: the native wizard ([`crate::voice_cli`]) over
/// stdin/stdout, the persona's vault and the live provider probes.
fn voice_run(a: &Parsed) -> i32 {
    let persona = a.truthy_text("persona");
    let stdin = std::io::stdin();
    let mut prompter = crate::cli_prompt::LinePrompter::new(stdin.lock(), std::io::stdout());
    let mut err = std::io::stderr();
    crate::voice_cli::run_voice(crate::voice_cli::RunVoiceInput {
        persona: persona.as_deref(),
        config: None,
        prompter: &mut prompter,
        err: &mut err,
        http: &mut crate::voice::LiveVoiceHttp,
        write_secret: &mut crate::voice_cli::live_write_secret,
        service: &mut *crate::services::platform::default_service_control(),
    })
}

/// `ask | browser | embedding | heartbeat | voice` (the command name, then
/// its arguments). `None` when the action itself must be answered by
/// TypeScript.
pub fn run(command: &str, args: &[String]) -> Option<i32> {
    let cmd: &'static CommandDef = match command {
        "ask" => &ASK,
        "browser" => &BROWSER,
        "embedding" => &EMBEDDING,
        "heartbeat" => &HEARTBEAT,
        "voice" => &VOICE,
        _ => return None,
    };
    let code = cli::run_command(
        cmd,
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

    fn raw(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn ask_takes_a_loose_prompt_and_two_switches() {
        assert_eq!(ASK.name, "ask");
        assert_eq!(ASK_ARGS.len(), 5);
        assert_eq!(ASK_ARGS[0].kind, ArgKind::Positional);
        assert!(!ASK_ARGS[0].required);
        assert_eq!(ASK_ARGS[3].name, "history");
        assert_eq!(ASK_ARGS[3].default, Some("false"));
        assert_eq!(ASK_ARGS[4].default, Some("false"));
    }

    #[test]
    fn browser_requires_the_action_positional() {
        assert_eq!(BROWSER_ARGS.len(), 9);
        assert!(BROWSER_ARGS[0].required);
        assert!(BROWSER_ARGS[1..].iter().all(|a| !a.required));
        assert_eq!(BROWSER_ARGS[7].name, "width");
        assert_eq!(BROWSER_ARGS[8].name, "height");
    }

    #[test]
    fn embedding_takes_no_arguments() {
        assert!(EMBEDDING.args.is_empty());
    }

    #[test]
    fn heartbeat_and_voice_take_an_optional_persona() {
        assert_eq!(HEARTBEAT.args.len(), 1);
        assert_eq!(VOICE.args.len(), 1);
        assert_eq!(HEARTBEAT_ARGS[0].name, "persona");
        assert_eq!(VOICE_ARGS[0].name, "persona");
        assert!(!VOICE_ARGS[0].required);
    }

    #[test]
    fn ask_parses_its_flags_and_prompt() {
        let parsed =
            cli::parse_args(&raw(&["hello", "--history", "--persona", "kai"]), ASK_ARGS).unwrap();
        assert_eq!(parsed.text("prompt").as_deref(), Some("hello"));
        assert!(parsed.truthy("history"));
        assert!(!parsed.truthy("stream"));
        assert_eq!(parsed.text("persona").as_deref(), Some("kai"));
    }

    #[test]
    fn browser_scroll_reads_numeric_strings() {
        let parsed =
            cli::parse_args(&raw(&["scroll", "--dx", "40", "--dy", "25"]), BROWSER_ARGS).unwrap();
        assert_eq!(parsed.text("action").as_deref(), Some("scroll"));
        assert_eq!(parsed.text("dx").as_deref(), Some("40"));
        assert_eq!(parsed.text("dy").as_deref(), Some("25"));
    }
}

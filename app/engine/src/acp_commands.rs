//! ACP slash commands — the connector half of `src/connectors/acp/commands.ts`.
//!
//! `/stop` and `/reset` are dispatched over ACP out-of-band (ahead of the
//! serial request queue, see server.ts), and the command menu is advertised to
//! the editor. This module decides which commands the ACP surface owns and
//! parses a prompt for one; the behaviour is delegated to the shared dispatcher
//! (`channels/commands.ts` `handleSlashCommand`, still TypeScript — R5), which
//! arrives as the [`AcpSlashDispatcher`] seam.
//!
//! Ported exactly: the advertised menu and its order, `/start` as a `/help`
//! alias that is NOT advertised, the allowlist (Telegram-only commands like
//! `/update` and `/restart` must fall through to the model), and the parse —
//! trim, first whitespace-delimited token, `@bot` suffix stripped, lowercased.
//! Prompts that merely START with a slash (`/usr/bin/env`, `/^foo$/`, a
//! persona's own `/remember`) must not be swallowed.

use crate::js;

/// An advertised command: the `AcpAvailableCommand` shape from
/// `connectors/acp/protocol.ts` (#963, its own R6 PR). `input_hint` is the
/// `input.hint` placeholder the editor shows after the command name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AcpMenuCommand {
    pub name: &'static str,
    pub description: &'static str,
    pub input_hint: Option<&'static str>,
}

/// The commands phantombot offers over ACP, in menu order.
///
/// `/update` and `/restart` are deliberately omitted: this process's lifecycle
/// belongs to the editor.
pub const ACP_AVAILABLE_COMMANDS: &[AcpMenuCommand] = &[
    AcpMenuCommand {
        name: "stop",
        description: "Abort the running turn and drop anything queued behind it",
        input_hint: None,
    },
    AcpMenuCommand {
        name: "reset",
        description: "Clear this thread's history",
        input_hint: None,
    },
    AcpMenuCommand {
        name: "status",
        description: "Show harness, uptime, context usage",
        input_hint: None,
    },
    AcpMenuCommand {
        name: "harness",
        description: "List or switch the active harness",
        input_hint: Some("<harness id> — omit to list"),
    },
    AcpMenuCommand {
        name: "help",
        description: "Show the available commands",
        input_hint: None,
    },
];

/// JavaScript `\s` (WhiteSpace + LineTerminator) — see `js::trim`.
fn is_js_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{FEFF}'
}

/// The command name if `text` is a slash command we own on this surface, else
/// `None` — in which case the caller MUST fall through to the model.
///
/// The returned name carries its leading slash and is lowercased (`"/stop"`).
pub fn acp_command_name(text: &str) -> Option<String> {
    let trimmed = js::trim(text);
    if !trimmed.starts_with('/') {
        return None;
    }
    // `trimmed.split(/\s+/)[0]` — the first whitespace-delimited token.
    let first = trimmed
        .split(|c: char| is_js_space(c))
        .next()
        .unwrap_or(trimmed);
    // Strip any `@bot` suffix so `/stop@phantom` matches too.
    let head = first.split('@').next().unwrap_or(first).to_lowercase();
    is_owned(&head).then_some(head)
}

fn is_owned(head: &str) -> bool {
    head == "/start"
        || ACP_AVAILABLE_COMMANDS.iter().any(|c| {
            let mut advertised = String::with_capacity(c.name.len() + 1);
            advertised.push('/');
            advertised.push_str(c.name);
            advertised == head
        })
}

/// True if this prompt text is a command this connector should intercept.
pub fn is_acp_command(text: &str) -> bool {
    acp_command_name(text).is_some()
}

/// The shared slash-command dispatcher (`handle_slash_command` in
/// `crate::channels::commands`). `C` is its `SlashCommandContext`, `Outcome`
/// its `SlashCommandResult`; the trait keeps the connector testable without a
/// live context.
pub trait AcpSlashDispatcher<C> {
    type Outcome;
    fn dispatch(&self, text: &str, context: &C) -> Self::Outcome;
}

/// Run an ACP slash command. Returns `None` if we don't own it (caller falls
/// through to the model).
///
/// The allowlist is enforced HERE, before delegation, so the ACP surface can
/// never accidentally inherit a new Telegram-only command just because it was
/// added to the shared dispatcher.
pub fn handle_acp_command<C, D: AcpSlashDispatcher<C>>(
    text: &str,
    context: &C,
    dispatcher: &D,
) -> Option<D::Outcome> {
    if !is_acp_command(text) {
        return None;
    }
    Some(dispatcher.dispatch(text, context))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_the_control_commands() {
        assert_eq!(acp_command_name("/stop").as_deref(), Some("/stop"));
        assert_eq!(acp_command_name("/reset").as_deref(), Some("/reset"));
        assert_eq!(acp_command_name("/status").as_deref(), Some("/status"));
        assert_eq!(acp_command_name("/help").as_deref(), Some("/help"));
        assert_eq!(
            acp_command_name("/harness codex").as_deref(),
            Some("/harness")
        );
    }

    #[test]
    fn tolerates_whitespace_case_and_an_at_bot_suffix() {
        assert_eq!(acp_command_name("  /STOP  ").as_deref(), Some("/stop"));
        assert_eq!(acp_command_name("/Reset").as_deref(), Some("/reset"));
        assert_eq!(acp_command_name("/stop@phantom").as_deref(), Some("/stop"));
        // JS `\s` includes U+FEFF and excludes U+0085; the trim follows it.
        assert_eq!(
            acp_command_name("\u{FEFF}/stop\u{FEFF}").as_deref(),
            Some("/stop")
        );
        assert_eq!(acp_command_name("\u{85}/stop"), None);
    }

    #[test]
    fn start_is_accepted_as_a_help_alias_but_not_advertised() {
        assert_eq!(acp_command_name("/start").as_deref(), Some("/start"));
        assert!(!ACP_AVAILABLE_COMMANDS.iter().any(|c| c.name == "start"));
    }

    #[test]
    fn plain_prose_is_not_a_command() {
        assert_eq!(acp_command_name("hello"), None);
        assert_eq!(acp_command_name("stop the build"), None);
    }

    #[test]
    fn text_that_merely_starts_with_a_slash_is_not_swallowed() {
        assert_eq!(acp_command_name("/usr/bin/env — is that on PATH?"), None);
        assert_eq!(acp_command_name("/^foo.*bar$/ matches what?"), None);
        assert_eq!(
            acp_command_name("/home/dev/project/src/index.ts is broken"),
            None
        );
        assert!(!is_acp_command("/remember I prefer tabs"));
    }

    #[test]
    fn a_command_name_inside_a_sentence_is_not_a_command() {
        assert_eq!(acp_command_name("why doesn't /stop work in Zed?"), None);
    }

    #[test]
    fn telegram_only_commands_are_not_inherited_by_this_surface() {
        assert_eq!(acp_command_name("/update"), None);
        assert_eq!(acp_command_name("/restart"), None);
        assert_eq!(acp_command_name("/coder"), None);
    }

    #[test]
    fn advertised_menu_lists_the_control_commands_in_order() {
        let names: Vec<&str> = ACP_AVAILABLE_COMMANDS.iter().map(|c| c.name).collect();
        assert_eq!(names, ["stop", "reset", "status", "harness", "help"]);
    }

    /// VS Code has no way to receive the menu at run time, so the extension
    /// declares it in its manifest, and the two lists must stay the same.
    #[test]
    fn the_vscode_manifest_declares_the_same_menu() {
        let manifest: serde_json::Value =
            serde_json::from_str(include_str!("../../../editors/vscode/package.json")).unwrap();
        let declared: Vec<(&str, &str)> = manifest["contributes"]["chatSessions"][0]["commands"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                (
                    c["name"].as_str().unwrap(),
                    c["description"].as_str().unwrap(),
                )
            })
            .collect();
        let served: Vec<(&str, &str)> = ACP_AVAILABLE_COMMANDS
            .iter()
            .map(|c| (c.name, c.description))
            .collect();
        assert_eq!(declared, served);
    }

    #[test]
    fn every_advertised_command_is_actually_handled() {
        for c in ACP_AVAILABLE_COMMANDS {
            assert!(is_acp_command(&format!("/{}", c.name)));
            assert!(!c.description.is_empty());
        }
        let harness = ACP_AVAILABLE_COMMANDS
            .iter()
            .find(|c| c.name == "harness")
            .unwrap();
        assert_eq!(harness.input_hint, Some("<harness id> — omit to list"));
    }

    struct Recorder;
    impl AcpSlashDispatcher<&str> for Recorder {
        type Outcome = String;
        fn dispatch(&self, text: &str, context: &&str) -> String {
            format!("{context}:{text}")
        }
    }

    #[test]
    fn handle_delegates_owned_commands_and_falls_through_others() {
        assert_eq!(
            handle_acp_command("/stop", &"ctx", &Recorder).as_deref(),
            Some("ctx:/stop")
        );
        assert_eq!(handle_acp_command("/update", &"ctx", &Recorder), None);
        assert_eq!(handle_acp_command("hello", &"ctx", &Recorder), None);
    }
}

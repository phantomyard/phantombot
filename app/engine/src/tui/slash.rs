//! Slash commands on screen 0 — the TUI's surface half (`src/tui/slash.ts`,
//! phantombot#480), R8.
//!
//! Telegram, phantomchat and ACP all sit a command dispatcher in FRONT of the
//! harness; the TUI did not, so `/status` typed at the terminal was sent to
//! the model as prompt text. Behaviour is NOT reimplemented here: this module
//! decides which commands the terminal advertises (derived from the shared
//! [`TELEGRAM_BOT_COMMANDS`] list so the three surfaces cannot drift), how a
//! `/…` is told apart from a path, and what the type-ahead offers. Running
//! the command itself (and the terminal-only `/quit` answer) stays with the
//! session.

use std::sync::OnceLock;

use crate::channels::commands::TELEGRAM_BOT_COMMANDS;
use crate::js;

/// One command the terminal advertises: name (no slash) and menu description.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TuiCommand {
    pub name: &'static str,
    pub description: &'static str,
}

/// Commands that only mean something in a terminal, so they are NOT in the
/// shared list: there is no chat to leave on Telegram (#731). Each one is an
/// explicit, tested exception to "derived, never retyped"; the session
/// answers them and adds them to the terminal's `/help`.
pub const TERMINAL_ONLY_COMMANDS: &[TuiCommand] = &[TuiCommand {
    name: "quit",
    description: "Leave this chat (also /q, /exit); the phantombot service keeps running",
}];

/// `/quit` and the names people type for it out of habit.
const QUIT_NAMES: &[&str] = &["quit", "q", "exit"];

/// What the terminal advertises, in menu order: the full shared set (this
/// app runs ON the host whose service `/update` and `/restart` act on),
/// `/start` excluded — nothing to start in a terminal that is already open —
/// and the terminal-only commands last.
pub fn tui_commands() -> &'static [TuiCommand] {
    static CACHE: OnceLock<Vec<TuiCommand>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut out: Vec<TuiCommand> = TELEGRAM_BOT_COMMANDS
            .iter()
            .filter(|c| c.command != "start")
            .map(|c| TuiCommand {
                name: c.command,
                description: c.description,
            })
            .collect();
        out.extend_from_slice(TERMINAL_ONLY_COMMANDS);
        out
    })
}

/// JavaScript `\s`: ECMAScript WhiteSpace + LineTerminator. Rust
/// `char::is_whitespace` adds U+0085 (which JS `\s` excludes) — see `js::trim`.
fn is_js_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{FEFF}'
}

/// `String.prototype.trimStart()`.
fn trim_start_js(s: &str) -> &str {
    s.trim_start_matches(is_js_space)
}

fn is_known(name: &str) -> bool {
    name == "start" || QUIT_NAMES.contains(&name) || tui_commands().iter().any(|c| c.name == name)
}

/// The bare command name if `text` opens with something SHAPED like a
/// command, else `None`.
///
/// Shape, not membership: `/wat` is a command-shaped miss and gets an in-TUI
/// "unknown command" answer rather than being handed to the model, which is
/// what the issue asks for. A path or a regex is not command-shaped — a head
/// containing a second `/`, a `.` or a `~` (`/usr/bin/env`, `/etc/hosts`,
/// `/^ab+c$/`) is prose about the filesystem and must reach the phantom
/// untouched.
pub fn command_name(text: &str) -> Option<String> {
    let trimmed = js::trim(text);
    if !trimmed.starts_with('/') {
        return None;
    }
    let first = trimmed.split(is_js_space).next().unwrap_or(trimmed);
    let head = first.strip_prefix('/')?;
    let mut chars = head.chars();
    let lead = chars.next()?;
    if !lead.is_ascii_alphabetic() {
        return None;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return None;
    }
    Some(head.to_ascii_lowercase())
}

/// True if the dispatcher owns this text — i.e. it is one of ours.
pub fn is_known_command(text: &str) -> bool {
    command_name(text).is_some_and(|name| is_known(&name))
}

/// `/quit`, `/q` or `/exit` (#731): the surface ends the conversation.
pub fn is_quit_command(text: &str) -> bool {
    command_name(text).is_some_and(|name| QUIT_NAMES.contains(&name.as_str()))
}

/// The shared `/help` reply with the terminal-only commands added, in the
/// same `/name — description` form, so the terminal's `/help` lists
/// everything the terminal answers.
pub fn with_terminal_commands(help: &str) -> String {
    let mut lines: Vec<String> = Vec::with_capacity(TERMINAL_ONLY_COMMANDS.len() + 1);
    lines.push(help.to_string());
    for c in TERMINAL_ONLY_COMMANDS {
        lines.push(format!("/{} — {}", c.name, c.description));
    }
    lines.join("\n")
}

/// Command-shaped but not ours: answered in the app, never sent to the model.
pub fn is_unknown_command(text: &str) -> bool {
    command_name(text).is_some_and(|name| !is_known(&name))
}

/// The reply for a command-shaped miss. Names the escape hatch.
pub fn unknown_command_reply(text: &str) -> String {
    let name = command_name(text).unwrap_or_default();
    format!(
        "unknown command /{name}. Type /help for the list, or drop the leading slash to send it to the phantom."
    )
}

/// The type-ahead list for a partially typed command.
///
/// Only while the input is a lone `/word` with no argument yet: once a space
/// is typed the user is writing arguments, and a menu that stays up is a menu
/// in the way. An empty `/` offers everything.
pub fn command_hints(input: &str) -> Vec<TuiCommand> {
    let text = trim_start_js(input);
    if !text.starts_with('/') || text.chars().any(is_js_space) {
        return Vec::new();
    }
    let prefix = text[1..].to_lowercase();
    tui_commands()
        .iter()
        .copied()
        .filter(|c| c.name.starts_with(&prefix))
        .collect()
}

/// Tab completion: the input with the command completed as far as it can be
/// unambiguously, or unchanged when there is nothing to add.
///
/// Completes to the longest COMMON prefix of the candidates, the shell
/// convention — with one match that is the whole command (plus a trailing
/// space, since most commands take an argument or end there anyway).
pub fn complete_command(input: &str) -> String {
    let hints = command_hints(input);
    if hints.is_empty() {
        return input.to_string();
    }
    if hints.len() == 1 {
        return format!("/{} ", hints[0].name);
    }
    let mut common = hints[0].name;
    for hint in &hints[1..] {
        while !common.is_empty() && !hint.name.starts_with(common) {
            common = &common[..common.len() - 1];
        }
    }
    format!("/{common}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(hints: &[TuiCommand]) -> Vec<&'static str> {
        hints.iter().map(|c| c.name).collect()
    }

    #[test]
    fn advertises_the_shared_set_so_a_command_added_once_appears_everywhere() {
        let shared: Vec<&str> = TELEGRAM_BOT_COMMANDS
            .iter()
            .map(|c| c.command)
            .filter(|c| *c != "start")
            .collect();
        let mut expected = shared;
        expected.push("quit");
        assert_eq!(names(tui_commands()), expected);
    }

    #[test]
    fn adds_exactly_one_terminal_only_command_quit_which_the_other_channels_do_not_get() {
        assert_eq!(names(TERMINAL_ONLY_COMMANDS), ["quit"]);
        assert!(!TELEGRAM_BOT_COMMANDS.iter().any(|c| c.command == "quit"));
    }

    #[test]
    fn says_leaving_the_chat_does_not_stop_the_service() {
        let quit = tui_commands().iter().find(|c| c.name == "quit").unwrap();
        assert!(quit.description.contains("service keeps running"));
    }

    #[test]
    fn includes_the_lifecycle_commands() {
        let names = names(tui_commands());
        assert!(names.contains(&"update"));
        assert!(names.contains(&"restart"));
    }

    #[test]
    fn still_answers_start_it_just_does_not_advertise_it() {
        assert!(is_known_command("/start"));
        assert!(!tui_commands().iter().any(|c| c.name == "start"));
    }

    #[test]
    fn a_bare_command_word_is_a_command() {
        assert_eq!(command_name("/status").as_deref(), Some("status"));
        assert_eq!(command_name("  /Harness pi  ").as_deref(), Some("harness"));
        assert!(is_known_command("/harness pi"));
    }

    #[test]
    fn a_path_is_not_a_command_and_goes_to_the_phantom_untouched() {
        for text in [
            "/usr/bin/env is on PATH?",
            "/etc/hosts",
            "/home/andrew/notes.md needs a look",
            "/^ab+c$/ matches what?",
            "// commented out",
            "/",
        ] {
            assert_eq!(command_name(text), None, "{text:?}");
            assert!(!is_known_command(text), "{text:?}");
            assert!(!is_unknown_command(text), "{text:?}");
        }
    }

    #[test]
    fn text_that_merely_mentions_a_slash_is_not_a_command() {
        assert_eq!(command_name("what does /status do?"), None);
    }

    #[test]
    fn a_command_shaped_miss_is_answered_here_not_by_the_model() {
        assert!(is_unknown_command("/wat"));
        let reply = unknown_command_reply("/wat");
        assert!(reply.contains("/wat"));
        assert!(reply.contains("/help"));
        assert!(reply.to_lowercase().contains("slash"));
        assert_eq!(
            reply,
            "unknown command /wat. Type /help for the list, or drop the leading slash to send it to the phantom."
        );
    }

    #[test]
    fn a_lone_slash_offers_everything() {
        assert_eq!(command_hints("/").len(), tui_commands().len());
    }

    #[test]
    fn narrows_as_you_type() {
        assert_eq!(names(&command_hints("/st")), ["stop", "status"]);
        assert_eq!(names(&command_hints("/sta")), ["status"]);
    }

    #[test]
    fn goes_away_once_you_start_on_the_arguments() {
        assert!(command_hints("/harness ").is_empty());
        assert!(command_hints("hello").is_empty());
        assert!(command_hints("").is_empty());
    }

    #[test]
    fn tab_completes_to_the_longest_unambiguous_prefix() {
        assert_eq!(complete_command("/st"), "/st");
        assert_eq!(complete_command("/sta"), "/status ");
        assert_eq!(complete_command("/h"), "/h");
        assert_eq!(complete_command("/he"), "/help ");
    }

    #[test]
    fn tab_on_a_non_command_leaves_the_input_exactly_as_it_was() {
        assert_eq!(complete_command("/usr/bin"), "/usr/bin");
        assert_eq!(complete_command("hello there"), "hello there");
        assert_eq!(complete_command("/zzz"), "/zzz");
    }

    #[test]
    fn quit_aliases_quit_in_any_case_and_with_stray_spaces() {
        for text in ["/quit", "/q", "/exit", "/QUIT", "  /Q  ", "/exit now"] {
            assert!(is_quit_command(text), "{text:?}");
            assert!(is_known_command(text), "{text:?}");
            assert!(!is_unknown_command(text), "{text:?}");
        }
    }

    #[test]
    fn a_near_miss_or_a_path_does_not_quit() {
        for text in ["/quiet", "/question", "/qq", "/exits", "/q/x", "quit", "q"] {
            assert!(!is_quit_command(text), "{text:?}");
        }
        assert!(is_unknown_command("/quiet"));
    }

    #[test]
    fn q_offers_quit_and_tab_completes_it() {
        assert_eq!(names(&command_hints("/q")), ["quit"]);
        assert_eq!(complete_command("/q"), "/quit ");
    }

    #[test]
    fn with_terminal_commands_appends_the_quit_line_to_the_shared_help() {
        let help = crate::channels::commands::help_text();
        let out = with_terminal_commands(&help);
        let lines: Vec<&str> = out.split('\n').collect();
        assert_eq!(lines.len(), 1 + TELEGRAM_BOT_COMMANDS.len() + 1);
        assert_eq!(lines[0], help.split('\n').next().unwrap());
        assert_eq!(
            *lines.last().unwrap(),
            "/quit — Leave this chat (also /q, /exit); the phantombot service keeps running"
        );
    }

    #[test]
    fn command_name_uses_ecmascript_whitespace() {
        // U+0085 is NOT JS whitespace, so it stays inside the head and the
        // shape check rejects the text (Rust's str::trim would strip it and
        // the port would wrongly answer it).
        assert_eq!(command_name("/status\u{85}"), None);
        // U+FEFF IS JS whitespace, so the trimmed text is a command.
        assert_eq!(command_name("\u{FEFF}/status"), Some("status".into()));
        assert_eq!(command_name("/status\u{FEFF}"), Some("status".into()));
    }
}

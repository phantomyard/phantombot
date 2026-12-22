//! Slash commands on screen 0 (`src/tui/slash.ts`), R8.
//!
//! The surface half — which commands the terminal advertises, how a `/…` is
//! told apart from a path, what the type-ahead offers and what Tab completes.
//! The run itself is not here: it delegates to the shared dispatcher the
//! other channels call, so a command added there appears on every surface.
//!
//! `/quit` is the one terminal-only command: there is no chat to leave on
//! Telegram. It is an explicit, tested exception to "derived, never retyped".

use super::chat::TELEGRAM_BOT_COMMANDS;

/// One slash command in the terminal's menu (`TuiCommand`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TuiCommand {
    pub name: &'static str,
    pub description: &'static str,
}

/// Commands only meaningful in a terminal (`TERMINAL_ONLY_COMMANDS`).
pub const TERMINAL_ONLY_COMMANDS: &[TuiCommand] = &[TuiCommand {
    name: "quit",
    description: "Leave this chat (also /q, /exit); the phantombot service keeps running",
}];

/// `/quit` and the names people type for it out of habit (`QUIT_NAMES`).
const QUIT_NAMES: [&str; 3] = ["quit", "q", "exit"];

/// What the terminal advertises, in menu order (`TUI_COMMANDS`).
///
/// The full shared set, minus `/start` (accepted as an alias for `/help` but
/// not advertised — there is nothing to start in a terminal that is already
/// open), then the terminal-only commands.
pub fn tui_commands() -> Vec<TuiCommand> {
    TELEGRAM_BOT_COMMANDS
        .iter()
        .copied()
        .filter(|c| c.name != "start")
        .chain(TERMINAL_ONLY_COMMANDS.iter().copied())
        .collect()
}

/// JavaScript `\s`: Unicode White_Space minus U+0085 (NEL, category Cc, which
/// JS does not treat as whitespace), plus the BOM (which it does).
fn js_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{0085}') || c == '\u{FEFF}'
}

/// `KNOWN`: every advertised command, `/start` (answered, not advertised), and
/// the quit aliases.
fn known(name: &str) -> bool {
    name == "start" || QUIT_NAMES.contains(&name) || tui_commands().iter().any(|c| c.name == name)
}

/// The bare command name if `text` opens with something SHAPED like a command,
/// else `None` (`commandName`).
///
/// Shape, not membership: `/wat` is a command-shaped miss and gets an in-TUI
/// "unknown command" answer rather than being handed to the model. A path or
/// a regex is not command-shaped — a head containing a second `/`, a `.` or a
/// `~` (`/usr/bin/env`, `/etc/hosts`, `/^ab+c$/`) is prose about the
/// filesystem and must reach the phantom untouched.
pub fn command_name(text: &str) -> Option<String> {
    let trimmed = text.trim_matches(js_space);
    if !trimmed.starts_with('/') {
        return None;
    }
    let first_token = trimmed.split(js_space).next().unwrap_or("");
    let head = &first_token[1..];
    let mut chars = head.chars();
    let first = chars.next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return None;
    }
    Some(head.to_ascii_lowercase())
}

/// True if the dispatcher owns this text — i.e. it is one of ours
/// (`isKnownCommand`).
pub fn is_known_command(text: &str) -> bool {
    command_name(text).is_some_and(|name| known(&name))
}

/// `/quit`, `/q` or `/exit` (`isQuitCommand`, #731): the surface ends the
/// conversation.
pub fn is_quit_command(text: &str) -> bool {
    command_name(text).is_some_and(|name| QUIT_NAMES.contains(&name.as_str()))
}

/// Command-shaped but not ours (`isUnknownCommand`): answered in the app,
/// never sent to the model.
pub fn is_unknown_command(text: &str) -> bool {
    command_name(text).is_some_and(|name| !known(&name))
}

/// The reply for a command-shaped miss (`unknownCommandReply`). Names the
/// escape hatch.
pub fn unknown_command_reply(text: &str) -> String {
    let name = command_name(text).unwrap_or_default();
    format!(
        "unknown command /{name}. Type /help for the list, or drop the leading slash to send it to the phantom."
    )
}

/// The shared `/help` reply with the terminal-only commands added
/// (`withTerminalCommands`), in the same `/name — description` form, so the
/// terminal's `/help` lists everything the terminal answers.
pub fn with_terminal_commands(help: &str) -> String {
    let mut parts: Vec<String> = vec![help.to_string()];
    for c in TERMINAL_ONLY_COMMANDS {
        parts.push(format!("/{} — {}", c.name, c.description));
    }
    parts.join("\n")
}

/// The type-ahead list for a partially typed command (`commandHints`).
///
/// Only while the input is a lone `/word` with no argument yet: once a space
/// is typed the user is writing arguments, and a menu that stays up is a menu
/// in the way. An empty `/` offers everything.
pub fn command_hints(input: &str) -> Vec<TuiCommand> {
    let text = input.trim_start_matches(js_space);
    if !text.starts_with('/') || text.chars().any(js_space) {
        return Vec::new();
    }
    let prefix = text[1..].to_lowercase();
    tui_commands()
        .into_iter()
        .filter(|c| c.name.starts_with(&prefix))
        .collect()
}

/// Tab completion (`completeCommand`): the input with the command completed
/// as far as it can be unambiguously, or unchanged when there is nothing to
/// add. Completes to the longest COMMON prefix of the candidates, the shell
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
    let mut common = hints[0].name.to_string();
    for hint in &hints[1..] {
        while !common.is_empty() && !hint.name.starts_with(&common) {
            common.pop();
        }
    }
    format!("/{common}")
}

#[cfg(test)]
mod tests {
    use super::*;

    // -------------------------------------------- what the terminal advertises

    #[test]
    fn tui_commands_derives_from_the_shared_set() {
        let shared: Vec<&str> = TELEGRAM_BOT_COMMANDS
            .iter()
            .map(|c| c.name)
            .filter(|n| *n != "start")
            .chain(TERMINAL_ONLY_COMMANDS.iter().map(|c| c.name))
            .collect();
        let names: Vec<&str> = tui_commands().into_iter().map(|c| c.name).collect();
        assert_eq!(names, shared);
        // one terminal-only command, /quit, and the shared set never has it
        assert_eq!(TERMINAL_ONLY_COMMANDS.len(), 1);
        assert_eq!(TERMINAL_ONLY_COMMANDS[0].name, "quit");
        assert!(!TELEGRAM_BOT_COMMANDS.iter().any(|c| c.name == "quit"));
    }

    #[test]
    fn quit_says_the_service_keeps_running() {
        let quit = tui_commands()
            .into_iter()
            .find(|c| c.name == "quit")
            .unwrap();
        assert!(quit.description.contains("service keeps running"));
    }

    #[test]
    fn lifecycle_commands_are_advertised() {
        let names: Vec<&str> = tui_commands().into_iter().map(|c| c.name).collect();
        assert!(names.contains(&"update"));
        assert!(names.contains(&"restart"));
    }

    #[test]
    fn start_is_answered_but_not_advertised() {
        assert!(is_known_command("/start"));
        assert!(!tui_commands().iter().any(|c| c.name == "start"));
    }

    // ------------------------------------------- telling a command from a path

    #[test]
    fn a_bare_command_word_is_a_command() {
        assert_eq!(command_name("/status").as_deref(), Some("status"));
        assert_eq!(command_name("  /Harness pi  ").as_deref(), Some("harness"));
        assert!(is_known_command("/harness pi"));
    }

    #[test]
    fn a_path_is_not_and_reaches_the_phantom_untouched() {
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
        assert!(reply.contains("/wat"), "{reply}");
        assert!(reply.contains("/help"), "{reply}");
        assert!(reply.to_lowercase().contains("slash"), "{reply}");
    }

    // ------------------------------------------------------------ type-ahead

    #[test]
    fn a_lone_slash_offers_everything() {
        assert_eq!(command_hints("/").len(), tui_commands().len());
    }

    #[test]
    fn hints_narrow_as_you_type() {
        let names =
            |h: Vec<TuiCommand>| -> Vec<&'static str> { h.into_iter().map(|c| c.name).collect() };
        assert_eq!(names(command_hints("/st")), vec!["stop", "status"]);
        assert_eq!(names(command_hints("/sta")), vec!["status"]);
    }

    #[test]
    fn hints_go_away_once_arguments_start() {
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
    fn tab_on_a_non_command_leaves_the_input_alone() {
        assert_eq!(complete_command("/usr/bin"), "/usr/bin");
        assert_eq!(complete_command("hello there"), "hello there");
        assert_eq!(complete_command("/zzz"), "/zzz");
    }

    // ------------------------------------------------------------ /quit (#731)

    #[test]
    fn quit_family_quits_in_any_case_with_stray_spaces() {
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
        let names: Vec<&str> = command_hints("/q").into_iter().map(|c| c.name).collect();
        assert_eq!(names, vec!["quit"]);
        assert_eq!(complete_command("/q"), "/quit ");
    }

    // --------------------------------------------------------------- help row

    #[test]
    fn with_terminal_commands_appends_the_quit_row() {
        let out = with_terminal_commands("/help text");
        let lines: Vec<&str> = out.split('\n').collect();
        assert_eq!(lines[0], "/help text");
        assert_eq!(lines.len(), 2);
        assert_eq!(
            lines[1],
            "/quit — Leave this chat (also /q, /exit); the phantombot service keeps running"
        );
    }

    #[test]
    fn js_space_matches_javascript_not_unicode_white_space() {
        // U+0085 is Unicode White_Space but NOT JS \s; the BOM is the reverse.
        assert!(!js_space('\u{0085}'));
        assert!(js_space('\u{FEFF}'));
        assert!(js_space('\u{00A0}'));
        assert!(js_space(' '));
        // a NEL before the slash is not trimmed away, so this is not a command
        assert_eq!(command_name("\u{0085}/status"), None);
        // a BOM is, so this one is
        assert_eq!(command_name("\u{FEFF}/status").as_deref(), Some("status"));
    }
}

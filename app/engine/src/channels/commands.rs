//! The canonical slash-command list shared by every chat surface.
//!
//! Ported from `src/channels/commands.ts` (R8): the `TELEGRAM_BOT_COMMANDS`
//! table and the `/help` reply derived from it. The TUI advertises its
//! commands from this same list ([`crate::tui::slash`]) so a command added
//! once appears on every surface — the dispatcher (`handleSlashCommand`) is
//! still TypeScript.

/// One advertised slash command: the bare name (no leading slash) and its
/// menu description.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BotCommand {
    pub command: &'static str,
    pub description: &'static str,
}

/// The canonical list of slash commands phantombot actually implements.
///
/// Single source of truth for the `/help` reply text ([`help_text`]) and the
/// Telegram `setMyCommands` registration at channel startup, which OVERWRITES
/// whatever is in the bot's command menu. Keep descriptions short: Telegram
/// renders them inline in the menu and caps them at 256 chars.
pub const TELEGRAM_BOT_COMMANDS: &[BotCommand] = &[
    BotCommand {
        command: "start",
        description: "Show this command list",
    },
    BotCommand {
        command: "stop",
        description: "Abort the current turn and drop anything queued behind it",
    },
    BotCommand {
        command: "reset",
        description: "Start a fresh context window here (history is kept and stays searchable)",
    },
    BotCommand {
        command: "status",
        description: "Show harness, uptime, context usage",
    },
    BotCommand {
        command: "harness",
        description: "List or switch the active harness",
    },
    BotCommand {
        command: "update",
        description: "Install the latest phantombot release (resign — macOS-only: re-sign the current binary in place, no update/restart)",
    },
    BotCommand {
        command: "restart",
        description: "Restart the phantombot service",
    },
    BotCommand {
        command: "coder",
        description: "Force the coding brain on for this chat (off | default to revert)",
    },
    BotCommand {
        command: "chattiness",
        description: "Show/hide progress bubbles here (on | off | <on|off> default)",
    },
    BotCommand {
        command: "model",
        description: "Show or switch the active harness model (list | <slug> | coding|image <slug> | clear)",
    },
    BotCommand {
        command: "help",
        description: "Show this command list",
    },
];

/// The shared `/help` reply text: `available commands:` followed by one
/// `/name — description` line per command.
pub fn help_text() -> String {
    let lines: Vec<String> = TELEGRAM_BOT_COMMANDS
        .iter()
        .map(|c| format!("/{} — {}", c.command, c.description))
        .collect();
    format!("available commands:\n{}", lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_is_the_shared_list_in_menu_order() {
        let names: Vec<&str> = TELEGRAM_BOT_COMMANDS.iter().map(|c| c.command).collect();
        assert_eq!(
            names,
            [
                "start",
                "stop",
                "reset",
                "status",
                "harness",
                "update",
                "restart",
                "coder",
                "chattiness",
                "model",
                "help",
            ]
        );
    }

    #[test]
    fn help_text_lists_every_command_in_the_shared_form() {
        let text = help_text();
        let lines: Vec<&str> = text.split('\n').collect();
        assert_eq!(lines[0], "available commands:");
        assert_eq!(lines.len(), TELEGRAM_BOT_COMMANDS.len() + 1);
        assert_eq!(lines[1], "/start — Show this command list");
        assert_eq!(*lines.last().unwrap(), "/help — Show this command list");
        // The em dash between name and description is the shared form.
        for (line, cmd) in lines[1..].iter().zip(TELEGRAM_BOT_COMMANDS) {
            assert_eq!(*line, format!("/{} — {}", cmd.command, cmd.description));
        }
    }
}

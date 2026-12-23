//! Root help (`phantombot --help`) in Rust (src/cli/help.ts, R7).
//!
//! The TypeScript renderer groups the surface by the job the user has, aligns
//! names in a fixed column and wraps each description to the terminal width
//! (clamped to 60..100 columns, default 80). The descriptions are the
//! `meta.description` of every top-level command, one source of truth; the
//! contract fixtures under `tests/fixtures/root-help/` are recorded from the
//! TypeScript renderer at 60, 80 and 100 columns so the two engines cannot
//! disagree, and `every_listed_command_has_a_description` keeps a command
//! wired into the table without a group from disappearing silently.
//!
//! `phantombot --help` and `-h` are served from here behind the R7 contract
//! route (`PHANTOMYARD_CONTRACT_ROUTE=root-help`), together with the root
//! invocation that names no command: `--version` and the citty error forms
//! (root help on stdout, the error on stderr, exit 1). Openly routed at R9.

/// One section of the root help, in display order.
pub struct HelpGroup {
    pub title: &'static str,
    pub commands: &'static [&'static str],
}

/// The command surface, grouped by intent (src/cli/help.ts HELP_GROUPS).
pub const HELP_GROUPS: &[HelpGroup] = &[
    HelpGroup {
        title: "GET STARTED",
        commands: &["persona", "init", "harness", "decision-model", "jev"],
    },
    HelpGroup {
        title: "CHANNELS",
        commands: &[
            "telegram",
            "phantomchat",
            "device",
            "group",
            "p2p",
            "voice",
            "notify",
            "reply-mode",
        ],
    },
    HelpGroup {
        title: "EDITORS & SCRIPTS",
        commands: &["acp", "ask"],
    },
    HelpGroup {
        title: "SERVICE",
        commands: &[
            "install",
            "start",
            "stop",
            "restart",
            "run",
            "logs",
            "uninstall",
        ],
    },
    HelpGroup {
        title: "MEMORY",
        commands: &["memory", "embedding", "heartbeat", "nightly", "doctor"],
    },
    HelpGroup {
        title: "WORK",
        commands: &["task", "tick", "workspace"],
    },
    HelpGroup {
        title: "SECRETS & TOOLS",
        commands: &["vault", "env", "mcp", "browser", "judge"],
    },
    HelpGroup {
        title: "MAINTAIN",
        commands: &["update", "fix-signing", "backfill-identity"],
    },
];

/// Every top-level command's `meta.description`, keyed by its subcommand name.
pub const DESCRIPTIONS: &[(&str, &str)] = &[
    ("persona", "Create, import, list or switch personas. With no arguments it opens the persona TUI."),
    ("init", "Launch the unified setup wizard for a fresh install."),
    ("harness", "Set the harness chain — primary then fallbacks — from binaries detected on PATH."),
    ("decision-model", "Configure the decision model (TypeSafe Jev) that scores the threat judge."),
    ("jev", "Deprecated alias for `phantombot decision-model`."),
    ("telegram", "Configure the Telegram channel: bot token and owner allowlist. Validates before saving."),
    ("phantomchat", "Configure PhantomChat: Nostr keypair, relays and allowed npubs in the persona directory."),
    ("device", "Run tools on your principal's PC via the PhantomChat desktop app (needs Local tools ON for this persona there)."),
    ("group", "Post into a PhantomChat group, or ask your principal's app to add or remove a phantom or rename this session."),
    ("p2p", "Run the relay-free P2P transport node used by PhantomChat."),
    ("voice", "Configure speech-to-text and text-to-speech providers. Validates the key before saving."),
    ("notify", "Send a message to every authorised owner on every configured channel."),
    ("reply-mode", "Set or clear this turn's text/voice reply override."),
    ("acp", "Run as an ACP agent over stdio, or register with VS Code, Zed, JetBrains or OpenCode."),
    ("ask", "Run one prompt through the persona and harness chain and print the reply."),
    ("install", "Install and start the host service unit — systemd, launchd or Task Scheduler."),
    ("start", "Start the installed background service."),
    ("stop", "Stop the background service; it stays down until `phantombot start`."),
    ("restart", "Restart the installed background service."),
    ("run", "Run in the foreground: channels and harness loop. Ctrl-C to stop."),
    ("logs", "Tail service logs. Follows by default; `--no-follow` prints and exits."),
    ("uninstall", "Stop, disable and remove the phantombot service units on this host."),
    ("memory", "Search, read, capture, list, index or back up this persona's memory."),
    ("embedding", "Configure semantic-memory embeddings: Gemini, an OpenAI-compatible endpoint, or none."),
    ("heartbeat", "Mechanical 30-minute upkeep: promote captures, refresh the index, embed notes. No model call."),
    ("nightly", "Distil changed daily notes into the drawers, MEMORY.md and the knowledge base."),
    ("doctor", "Report memory, channel, timer and harness health. Repairs nothing; the nightly sweep does."),
    ("task", "Add, list, inspect or cancel scheduled tasks that survive restarts."),
    ("tick", "Fire the scheduled tasks that are due. Runs every minute; safe to run by hand."),
    ("workspace", "Advisory locks on shared checkouts so two concurrent turns never trample each other."),
    ("vault", "Manage the encrypted secrets vault. Pipe values in to keep them out of argv."),
    ("env", "Deprecated alias for `phantombot vault`; secrets no longer live in plaintext ~/.env."),
    ("mcp", "Connect this persona to MCP servers; the agent manages them, not a config file."),
    ("browser", "Browse rendered pages with Chrome: text, screenshots, clicks and typing via Bun.WebView."),
    ("judge", "The principal's rulings on requests the threat judge held."),
    ("update", "Fetch the latest release, verify its SHA256, swap the binary, optionally restart."),
    ("fix-signing", "macOS: install a stable signing identity so permissions stop re-prompting after updates."),
    ("backfill-identity", "Fill gaps in every persona's SOUL.md and IDENTITY.md. Never overwrites; idempotent."),

];

/// The clients the perimeter treats as trusted, shown in the footer.
pub const TRUSTED_CLIENTS: &str =
    "Telegram, PhantomChat, terminal, VS Code, Zed, JetBrains, OpenCode";

const USAGE: &[(&str, &str)] = &[
    ("phantombot", "open the terminal app"),
    ("phantombot <command>", "run one command"),
    ("phantombot <command> --help", "flags and subcommands"),
];

const INDENT: &str = "  ";

const NAME: &str = "phantombot";

const TAGLINE: &str =
    "Giving the harness a Soul. The harness can do its own tools — let it. Personality-first chat agent CLI.";

const FOOTER: &str = "`phantombot <command> --help` lists every flag; a command with subcommands also answers `phantombot <command> <sub> --help`.";

/// A string's length as JavaScript counts it (UTF-16 code units), which is
/// what `padEnd` and the wrap budget compare against.
fn js_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// Greedy word wrap as `wrapText` in src/cli/help.ts: the column budget is at
/// least 20, words split on whitespace, continuation prefixes are the
/// caller's business.
pub fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let budget = width.max(20);
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        if line.is_empty() {
            line.push_str(word);
        } else if js_len(&line) + 1 + js_len(word) <= budget {
            line.push(' ');
            line.push_str(word);
        } else {
            lines.push(std::mem::take(&mut line));
            line.push_str(word);
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

fn pad_end(text: &str, width: usize) -> String {
    let len = js_len(text);
    if len >= width {
        return text.to_string();
    }
    format!("{text}{}", " ".repeat(width - len))
}

fn description(key: &str) -> &'static str {
    DESCRIPTIONS
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, d)| *d)
        .unwrap_or("")
}

/// A top-level command named anywhere in the surface table.
pub fn is_known_command(name: &str) -> bool {
    HELP_GROUPS
        .iter()
        .any(|group| group.commands.contains(&name))
}

/// Commands the entrypoint dispatches before citty runs (src/cliMain.ts):
/// the `_complete` tab-completion backend and the `__*` entrypoints (`__native`,
/// `__body_guard`, `__browser`, `__browser_probe`, `__sandbox_run`,
/// `__sandbox_exec`, `__security_mcp`). None are in HELP_GROUPS and the
/// TypeScript engine owns them until their areas are ported, so the root
/// hands them over instead of calling them unknown commands.
pub fn is_entrypoint_command(name: &str) -> bool {
    name == "_complete" || name.starts_with("__")
}

/// Root `--help` / `-h`: citty renders the root surface when `--help` or
/// `-h` is in argv and no known subcommand (nor a pre-citty entrypoint
/// command) is named. A named command (`--help workspace`,
/// `workspace --help`) gets its own usage from that command's branch instead.
pub fn requested(args: &[String]) -> bool {
    let wants_help = args.iter().any(|a| a == "--help" || a == "-h");
    wants_help
        && !args
            .iter()
            .any(|a| !a.starts_with('-') && (is_known_command(a) || is_entrypoint_command(a)))
}

/// What the root invocation is, as citty's `runMain` resolves it before any
/// subcommand runs (src/cliMain.ts, src/lib/cliInvocation.ts).
#[derive(Debug, PartialEq, Eq)]
pub enum RootInvocation {
    /// `phantombot --version`: the bare version on stdout, exit 0.
    Version,
    /// No subcommand named: root help on stdout, `No command specified.` on
    /// stderr, exit 1.
    NoCommand,
    /// A positional that names no command: root help, `Unknown command`, exit 1.
    Unknown(String),
}

/// Launch flags (`--prompt`, `--persona`, `--no-tui`): they open the TUI or
/// refuse without a terminal (src/lib/tuiGate.ts), never a command dispatch.
fn is_launch_flag(arg: &str) -> bool {
    let name = arg.split('=').next().unwrap_or(arg);
    matches!(name, "--prompt" | "--persona" | "--no-tui")
}

/// Classify `args` for the forms the root answers itself. `interactive` is a
/// terminal on stdin and stdout: a bare call there opens the TUI, so it is
/// not ours until R8.
///
/// `None` means an actual command invocation (or the TUI): another branch
/// owns it.
pub fn classify(args: &[String], interactive: bool) -> Option<RootInvocation> {
    // `--version` alone is answered by the entrypoint before citty: the bare
    // version on stdout, not consola's prefixed log (isVersionInvocation).
    if args.len() == 1 && args[0] == "--version" {
        return Some(RootInvocation::Version);
    }
    if args.iter().any(|a| is_launch_flag(a)) {
        return None;
    }
    let positional = args.iter().find(|a| !a.starts_with('-'));
    match positional {
        // A known command gets its own branch (or TypeScript, until R9), and
        // a pre-citty entrypoint command belongs to the TypeScript engine
        // (src/cliMain.ts) — never an unknown root command.
        Some(name) if is_known_command(name) || is_entrypoint_command(name) => None,
        Some(name) => Some(RootInvocation::Unknown(name.clone())),
        None if args.is_empty() && interactive => None,
        None => Some(RootInvocation::NoCommand),
    }
}

fn interactive() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// The root invocation without a command, behind the R7 contract route:
/// `phantombot`, `phantombot --version`, `phantombot <unknown>`.
///
/// The version goes to stdout bare (the TypeScript entrypoint writes it
/// directly, not through consola). The error forms print the root help on
/// stdout first, then consola's error line on stderr, exit 1: citty's
/// `runMain` catches the `CLIError` and shows the root usage through the
/// custom renderer before reporting it.
pub fn invocation(args: &[String]) -> Option<i32> {
    match classify(args, interactive())? {
        RootInvocation::Version => Some(show_version()),
        RootInvocation::NoCommand => Some(show_with_error(None)),
        RootInvocation::Unknown(name) => Some(show_with_error(Some(&name))),
    }
}

fn show_version() -> i32 {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(format!("{}\n", crate::version::VERSION).as_bytes());
    let _ = out.flush();
    0
}

fn show_with_error(unknown: Option<&str>) -> i32 {
    use std::io::Write;
    let text = render(stdout_columns(), crate::version::VERSION);
    {
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(text.as_bytes());
        let _ = out.flush();
    }
    match unknown {
        Some(name) => crate::cli::show_error(&format!("Unknown command `{name}`")),
        None => crate::cli::show_error("No command specified."),
    }
    1
}

/// `process.stdout.columns`: the terminal's width on a TTY, `None` on a pipe
/// (the renderer then uses 80), as Node reports it.
pub fn stdout_columns() -> Option<usize> {
    use std::io::IsTerminal;
    if !std::io::stdout().is_terminal() {
        return None;
    }
    #[cfg(unix)]
    {
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        // SAFETY: TIOCGWINSZ fills the winsize struct for the stdout fd.
        let ok = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) } == 0;
        if ok && ws.ws_col > 0 {
            return Some(usize::from(ws.ws_col));
        }
        None
    }
    #[cfg(windows)]
    {
        win::columns()
    }
    #[cfg(not(any(unix, windows)))]
    {
        None
    }
}

/// `phantombot --help`: write the root help at the terminal width, plain
/// (the TypeScript path writes the renderer's string directly, not through
/// consola, so reporter prefixes and colour never apply).
pub fn show() -> i32 {
    use std::io::Write;
    let text = render(stdout_columns(), crate::version::VERSION);
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
    0
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct Coord {
        x: i16,
        y: i16,
    }

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct SmallRect {
        left: i16,
        top: i16,
        right: i16,
        bottom: i16,
    }

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct ConsoleScreenBufferInfo {
        size: Coord,
        cursor_position: Coord,
        attributes: u16,
        window: SmallRect,
        maximum_window_size: Coord,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetStdHandle(std_handle: u32) -> *mut c_void;
        fn GetConsoleScreenBufferInfo(
            handle: *mut c_void,
            info: *mut ConsoleScreenBufferInfo,
        ) -> i32;
    }

    pub fn columns() -> Option<usize> {
        const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
        let mut info = ConsoleScreenBufferInfo::default();
        // SAFETY: the handle is this process's stdout and the struct is a
        // valid out-parameter for GetConsoleScreenBufferInfo.
        let ok = unsafe { GetConsoleScreenBufferInfo(GetStdHandle(STD_OUTPUT_HANDLE), &mut info) };
        if ok == 0 {
            return None;
        }
        let width = i32::from(info.window.right) - i32::from(info.window.left) + 1;
        (width > 0).then_some(width as usize)
    }
}

/// Render the root help at `columns` (clamped to 60..100, default 80).
pub fn render(columns: Option<usize>, version: &str) -> String {
    let width = columns.unwrap_or(80).clamp(60, 100);
    let mut lines: Vec<String> = Vec::new();

    lines.push(format!("{NAME} v{version}"));
    for line in wrap_text(TAGLINE, width - INDENT.len()) {
        lines.push(format!("{INDENT}{line}"));
    }

    let usage_column = USAGE
        .iter()
        .map(|(form, _)| js_len(form))
        .max()
        .unwrap_or(0)
        + 2;
    lines.push(String::new());
    lines.push("USAGE".to_string());
    for (form, note) in USAGE {
        lines.push(format!("{INDENT}{}{note}", pad_end(form, usage_column)));
    }

    let name_column = HELP_GROUPS
        .iter()
        .flat_map(|g| g.commands.iter())
        .map(|c| js_len(c))
        .max()
        .unwrap_or(0)
        + 2;
    let description_width = width - INDENT.len() - name_column;

    for group in HELP_GROUPS {
        let rows: Vec<&str> = group
            .commands
            .iter()
            .copied()
            .filter(|key| !description(key).trim().is_empty())
            .collect();
        if rows.is_empty() {
            continue;
        }
        lines.push(String::new());
        lines.push(group.title.to_string());
        for key in rows {
            let mut wrapped = wrap_text(description(key).trim(), description_width).into_iter();
            let first = wrapped.next().unwrap_or_default();
            lines.push(format!("{INDENT}{}{first}", pad_end(key, name_column)));
            for line in wrapped {
                lines.push(format!("{INDENT}{}{line}", " ".repeat(name_column)));
            }
        }
    }

    let footer = [
        FOOTER.to_string(),
        format!("Trusted clients: {TRUSTED_CLIENTS}."),
    ];
    for paragraph in footer {
        lines.push(String::new());
        for line in wrap_text(&paragraph, width - INDENT.len()) {
            lines.push(format!("{INDENT}{line}"));
        }
    }

    format!("{}\n", lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::version::VERSION;

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/root-help")
                .join(name),
        )
        .expect("root-help fixture")
    }

    #[test]
    fn matches_the_recorded_typescript_help_at_every_width() {
        assert_eq!(render(Some(80), VERSION), fixture("80.txt"));
        assert_eq!(render(Some(60), VERSION), fixture("60.txt"));
        assert_eq!(render(Some(100), VERSION), fixture("100.txt"));
        // Widths outside the window clamp, and no width means 80.
        assert_eq!(render(Some(40), VERSION), fixture("60.txt"));
        assert_eq!(render(Some(200), VERSION), fixture("100.txt"));
        assert_eq!(render(None, VERSION), fixture("80.txt"));
    }

    #[test]
    fn wrap_text_greedy_and_minimum_budget() {
        assert_eq!(wrap_text("a b c", 20), vec!["a b c"]);
        assert_eq!(
            wrap_text("one two three four five six", 10),
            vec!["one two three four", "five six"]
        );
        // The budget never drops below 20 columns: 18 characters fit even
        // when the caller asks for 3.
        assert_eq!(
            wrap_text("one two three four", 3),
            vec!["one two three four"]
        );
    }

    #[test]
    fn every_listed_command_has_a_description() {
        for group in HELP_GROUPS {
            for key in group.commands {
                assert!(!description(key).is_empty(), "{key} has no description");
            }
        }
    }

    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn requested_only_when_help_and_no_command_is_named() {
        assert!(requested(&argv(&["--help"])));
        assert!(requested(&argv(&["-h"])));
        // citty shows the root surface for an unknown positional too.
        assert!(requested(&argv(&["bogus", "--help"])));
        assert!(requested(&argv(&["--foo", "--help"])));
        // A named command gets its own usage, ported or not.
        assert!(!requested(&argv(&["workspace", "--help"])));
        assert!(!requested(&argv(&["--help", "workspace"])));
        assert!(!requested(&argv(&["install", "--help"])));
        // No help flag at all.
        assert!(!requested(&argv(&["workspace"])));
        assert!(!requested(&argv(&[])));
        // Entrypoint commands are not root commands, even with --help.
        assert!(!requested(&argv(&["__native", "--help"])));
        assert!(!requested(&argv(&["_complete", "--", "--help"])));
    }

    #[test]
    fn pre_citty_entrypoint_commands_are_never_unknown_root_commands() {
        assert!(is_entrypoint_command("_complete"));
        for name in [
            "__native",
            "__body_guard",
            "__browser",
            "__browser_probe",
            "__sandbox_run",
            "__sandbox_exec",
            "__security_mcp",
        ] {
            assert!(is_entrypoint_command(name), "{name}");
            assert_eq!(classify(&argv(&[name]), false), None, "{name}");
        }
        assert_eq!(classify(&argv(&["_complete", "--", "foo"]), false), None);
        assert!(!is_entrypoint_command("workspace"));
        assert!(!is_entrypoint_command("_other"));
    }

    #[test]
    fn classify_the_root_invocations_citty_answers() {
        use RootInvocation::*;
        assert_eq!(classify(&argv(&["--version"]), false), Some(Version));
        // Not the version probe: citty dispatches and finds no command.
        assert_eq!(classify(&argv(&["-v"]), false), Some(NoCommand));
        assert_eq!(
            classify(&argv(&["--version", "x"]), false),
            Some(Unknown("x".into()))
        );
        assert_eq!(
            classify(&argv(&["bogus"]), false),
            Some(Unknown("bogus".into()))
        );
        assert_eq!(
            classify(&argv(&["--foo", "x"]), false),
            Some(Unknown("x".into()))
        );
        // A bare call without a terminal is usage; with one it is the TUI.
        assert_eq!(classify(&argv(&[]), false), Some(NoCommand));
        assert_eq!(classify(&argv(&[]), true), None);
        // A known command, and every launch-flag form, belong elsewhere.
        assert_eq!(classify(&argv(&["workspace"]), false), None);
        assert_eq!(classify(&argv(&["--prompt", "hi"]), false), None);
        assert_eq!(classify(&argv(&["--persona=kai"]), false), None);
        assert_eq!(classify(&argv(&["--no-tui"]), false), None);
    }

    #[test]
    fn known_commands_come_from_the_groups() {
        assert!(is_known_command("workspace"));
        assert!(is_known_command("backfill-identity"));
        assert!(!is_known_command("bogus"));
        assert!(!is_known_command(""));
    }
}

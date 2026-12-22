//! What a live activity surface may say about a tool call — and whether the
//! call is worth showing at all (`src/lib/toolActivity.ts`).
//!
//! Two rules live here so every surface agrees:
//!
//!   - WHAT a step may say: the short description the model wrote for the
//!     call (redacted, clipped), else the fixed phrasebook line for a known
//!     command, else the kind plus the program name or a file basename. Never
//!     the title or any argument: a command line or a URL can hold a secret.
//!
//!   - WHETHER it is shown: only a call with a USEFUL description (something
//!     naming what runs — not a bare kind or name: "Running a command",
//!     "Using a tool", "tool"), and only once it has been running for
//!     `TOOL_STEP_MIN_MS`, so a quick call never flashes past.

use super::tool_note::ToolCallDetail;
use crate::log::redact;
use regex::Regex;
use std::sync::OnceLock;

/// How long a tool call must have been running before a surface shows it.
pub const TOOL_STEP_MIN_MS: u64 = 3000;

/// Longest model-written step description shown, in characters.
pub const MAX_DESCRIPTION_CHARS: usize = 60;

/// ECMAScript whitespace: Rust's `char::is_whitespace` minus U+0085 (NEL),
/// plus U+FEFF (BOM/ZWNBSP).
fn is_js_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{FEFF}'
}

fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// The first `max` UTF-16 code units of `s` (a split surrogate pair drops the
/// dangling half).
fn utf16_slice(s: &str, max: usize) -> String {
    let mut out = String::new();
    let mut units = 0usize;
    for c in s.chars() {
        let n = c.len_utf16();
        if units + n > max {
            break;
        }
        out.push(c);
        units += n;
    }
    out
}

/// `clip` shared by the activity surfaces.
pub fn clip(s: &str, n: usize) -> String {
    if utf16_len(s) <= n {
        return s.to_string();
    }
    let head = utf16_slice(s, n.saturating_sub(1));
    format!("{}…", head.trim_end_matches(is_js_space))
}

/// `s.replace(/\s+/g, " ").trim()` with ECMAScript's `\s`.
pub fn collapse(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut pending_space = false;
    for c in s.chars() {
        if is_js_space(c) {
            pending_space = !out.is_empty();
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(c);
        }
    }
    out
}

fn tidy_name_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^\p{L}\p{N} .:-]").expect("tidyName class"))
}

/// Keep a name readable and harmless: letters, digits and a little punctuation.
fn tidy_name(s: &str) -> String {
    let spaced = s.replace('_', " ");
    let cleaned = tidy_name_regex().replace_all(&spaced, "");
    clip(&collapse(&cleaned), 40)
}

/// `"mcp__phantombot__pbot_memory"` → `"memory"`; `"mcp__github__create_pr"` →
/// `"github create pr"`.
pub fn friendly_tool_name(raw: Option<&str>) -> Option<String> {
    let raw = raw?;
    if raw.is_empty() {
        return None;
    }
    let parts: Vec<&str> = raw.split("__").filter(|p| !p.is_empty()).collect();
    if parts.first() == Some(&"mcp") && parts.len() >= 3 {
        let server = parts[1];
        let tool = parts[2..].join(" ");
        let tool = tool.strip_prefix("pbot_").unwrap_or(&tool);
        let name = if server == "phantombot" {
            tool.to_string()
        } else {
            format!("{server} {tool}")
        };
        let tidy = tidy_name(&name);
        return (!tidy.is_empty()).then_some(tidy);
    }
    let stripped = raw.strip_prefix("pbot_").unwrap_or(raw);
    let tidy = tidy_name(stripped);
    (!tidy.is_empty()).then_some(tidy)
}

fn basename(p: &str) -> String {
    p.split(['\\', '/'])
        .rfind(|s| !s.is_empty())
        .unwrap_or("")
        .to_string()
}

fn control_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[\p{Cc}\p{Cf}]").expect("control class"))
}

fn markup_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[`<>*_~|\\]").expect("markup class"))
}

/// `/[.\s]+$/` with ECMAScript's `\s` class, end of input only.
fn trailing_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"[.\t\n\u{000B}\u{000C}\r \u{00A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}]+$",
        )
        .expect("trailing class")
    })
}

/// The model's own description of a call, made safe to show: redacted,
/// stripped of control and markup characters, clipped. Empty when nothing
/// readable is left.
pub fn safe_description(raw: Option<&str>) -> String {
    let raw = match raw {
        Some(r) if !r.is_empty() => r,
        _ => return String::new(),
    };
    let redacted = redact(raw);
    let spaced = control_regex().replace_all(&redacted, " ");
    let stripped = markup_regex().replace_all(&spaced, "");
    let collapsed = collapse(&stripped);
    let trimmed = trailing_regex().replace(&collapsed, "");
    clip(&trimmed, MAX_DESCRIPTION_CHARS)
}

/// The line a step shows, and whether that line tells the reader anything.
fn describe_tool_step(tool: &ToolCallDetail) -> (String, bool) {
    let vault = friendly_tool_name(tool.name.as_deref()).as_deref() == Some("vault");
    let described = if vault {
        String::new()
    } else {
        safe_description(tool.description.as_deref())
    };
    if !described.is_empty() {
        return (described, true);
    }
    let file = match tool.locations.first() {
        Some(loc) if !loc.path.is_empty() => tidy_name(&basename(&loc.path)),
        _ => String::new(),
    };
    let program = match tool.program.as_deref() {
        Some(p) if !p.is_empty() => tidy_name(p),
        _ => String::new(),
    };
    if vault && tool.kind == "execute" {
        return if !program.is_empty() {
            (format!("Running {program} with vault secrets"), true)
        } else {
            ("Running with vault secrets".to_string(), false)
        };
    }
    match tool.kind.as_str() {
        "execute" => {
            let phrase = match tool.phrase.as_deref() {
                Some(p) if !p.is_empty() => tidy_name(p),
                _ => String::new(),
            };
            if !phrase.is_empty() {
                return (phrase, true);
            }
            if !program.is_empty() {
                return (format!("Running {program}"), true);
            }
            ("Running a command".to_string(), false)
        }
        "read" | "edit" | "delete" | "move" => {
            let verb = match tool.kind.as_str() {
                "read" => "Reading",
                "edit" => "Editing",
                "delete" => "Deleting",
                _ => "Moving",
            };
            if !file.is_empty() {
                (format!("{verb} {file}"), true)
            } else {
                (format!("{verb} a file"), false)
            }
        }
        "search" => ("Searching".to_string(), false),
        "fetch" => ("Fetching from the web".to_string(), false),
        _ => match friendly_tool_name(tool.name.as_deref()) {
            Some(name) => (format!("Using {name}"), true),
            None => ("Using a tool".to_string(), false),
        },
    }
}

/// The line for one tool call, generic fallbacks included.
pub fn tool_activity_line(tool: &ToolCallDetail) -> String {
    describe_tool_step(tool).0
}

/// The line to SHOW for one tool call, or `None` when the call has no useful
/// description (only its kind or name).
pub fn useful_tool_activity_line(tool: &ToolCallDetail) -> Option<String> {
    let (line, useful) = describe_tool_step(tool);
    useful.then_some(line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::tool_note::build_tool_call;
    use serde_json::json;

    fn tool(kind: &str, name: Option<&str>, path: Option<&str>) -> ToolCallDetail {
        ToolCallDetail {
            title: format!("{}: secret-args --token=abc", name.unwrap_or("tool")),
            name: name.map(str::to_string),
            kind: kind.to_string(),
            locations: path
                .map(|p| {
                    vec![super::super::tool_note::ToolLocation {
                        path: p.to_string(),
                        line: None,
                    }]
                })
                .unwrap_or_default(),
            ..Default::default()
        }
    }

    fn from_input(name: &str, input: serde_json::Value) -> String {
        tool_activity_line(&build_tool_call(Some(name), Some(&input)))
    }

    #[test]
    fn per_kind_lines_never_carry_arguments() {
        assert_eq!(
            tool_activity_line(&tool("execute", Some("Bash"), None)),
            "Running a command"
        );
        assert_eq!(
            tool_activity_line(&tool("read", Some("Read"), Some("/home/x/.ssh/config"))),
            "Reading config"
        );
        assert_eq!(
            tool_activity_line(&tool("edit", Some("Edit"), Some("src/a.ts"))),
            "Editing a.ts"
        );
        assert_eq!(
            tool_activity_line(&tool("read", Some("Read"), None)),
            "Reading a file"
        );
        assert_eq!(
            tool_activity_line(&tool("search", Some("Grep"), None)),
            "Searching"
        );
        assert_eq!(
            tool_activity_line(&tool("fetch", Some("WebFetch"), None)),
            "Fetching from the web"
        );
        assert_eq!(
            tool_activity_line(&tool("other", Some("mcp__phantombot__pbot_memory"), None)),
            "Using memory"
        );
        assert_eq!(
            tool_activity_line(&tool(
                "other",
                Some("mcp__github__create_pull_request"),
                None
            )),
            "Using github create pull request"
        );
        assert_eq!(
            tool_activity_line(&tool("other", None, None)),
            "Using a tool"
        );
        for k in ["execute", "read", "other"] {
            assert!(!tool_activity_line(&tool(k, Some("Bash"), None)).contains("secret"));
        }
    }

    #[test]
    fn delete_and_move_file_lines() {
        assert_eq!(
            tool_activity_line(&tool("delete", Some("Delete"), Some("a/b/c.txt"))),
            "Deleting c.txt"
        );
        assert_eq!(
            tool_activity_line(&tool("delete", Some("Delete"), None)),
            "Deleting a file"
        );
        assert_eq!(
            tool_activity_line(&tool("move", Some("Move"), Some("dir/x.rs"))),
            "Moving x.rs"
        );
        assert_eq!(
            tool_activity_line(&tool("move", Some("Move"), None)),
            "Moving a file"
        );
    }

    #[test]
    fn description_first_then_phrasebook_program_generic() {
        assert_eq!(
            from_input(
                "Bash",
                json!({"command": "gh pr checks 539 --repo x/y", "description": "Show CI status for PR 539."})
            ),
            "Show CI status for PR 539"
        );
        assert_eq!(
            from_input(
                "Bash",
                json!({"command": "cd /tmp/pc && GH_TOKEN=ghp_abc gh pr view 1"})
            ),
            "Checking a PR"
        );
        assert_eq!(
            from_input(
                "Bash",
                json!({"command": "timeout 25 /usr/local/bin/kubectl get pods"})
            ),
            "Checking the cluster"
        );
        assert_eq!(
            from_input("shell", json!({"command": ["bash", "-lc", "git status"]})),
            "Checking git status"
        );
        assert_eq!(
            from_input("Bash", json!({"command": "cd /x && mytool --go"})),
            "Running mytool"
        );
        assert_eq!(
            from_input("Bash", json!({"command": "$(cat secret) --flag"})),
            "Running a command"
        );
        assert_eq!(
            from_input("Bash", json!({"command": ""})),
            "Running a command"
        );
        let leaky = from_input(
            "Bash",
            json!({"command": "curl x", "description": "Call API with ghp_0123456789abcdefghijABCDEFGHIJ0123456789"}),
        );
        assert!(!leaky.contains("ghp_0123456789"));
        let long = from_input(
            "Bash",
            json!({"command": "ls", "description": "x".repeat(200)}),
        );
        assert!(utf16_len(&long) <= MAX_DESCRIPTION_CHARS);
        assert_eq!(
            safe_description(Some("  `rm`  <b>hi</b>\u{202e} ")),
            "rm bhi/b"
        );
    }

    #[test]
    fn vault_runs_never_show_model_text_or_secret_names() {
        let line = tool_activity_line(&build_tool_call(
            Some("mcp__phantombot__pbot_vault"),
            Some(&json!({
                "action": "exec",
                "secrets": ["GITHUB_CLASSIC_TOKEN"],
                "command": "gh pr view 837",
                "description": "Use GITHUB_CLASSIC_TOKEN",
            })),
        ));
        assert_eq!(line, "Running gh with vault secrets");
        assert!(!line.contains("GITHUB"));
        assert_eq!(
            tool_activity_line(&build_tool_call(
                Some("mcp__phantombot__pbot_vault"),
                Some(&json!({"action": "list"}))
            )),
            "Using vault"
        );
    }

    #[test]
    fn friendly_tool_names() {
        assert_eq!(friendly_tool_name(None), None);
        assert_eq!(friendly_tool_name(Some("")), None);
        assert_eq!(
            friendly_tool_name(Some("mcp__phantombot__pbot_memory")),
            Some("memory".into())
        );
        assert_eq!(
            friendly_tool_name(Some("mcp__github__create_pr")),
            Some("github create pr".into())
        );
        assert_eq!(friendly_tool_name(Some("pbot_task")), Some("task".into()));
        assert_eq!(friendly_tool_name(Some("___")), None);
        assert_eq!(friendly_tool_name(Some("mcp__phantombot__pbot_")), None);
        assert_eq!(friendly_tool_name(Some("Read")), Some("Read".into()));
        assert_eq!(
            friendly_tool_name(Some("my__tool__name")),
            Some("my tool name".into())
        );
        assert_eq!(
            friendly_tool_name(Some("weird!@#$_name")),
            Some("weird name".into())
        );
    }

    #[test]
    fn tidy_name_keeps_letters_digits_and_punctuation() {
        assert_eq!(tidy_name("a_b__c"), "a b c");
        assert_eq!(tidy_name("foo.bar:baz-qux"), "foo.bar:baz-qux");
        assert_eq!(tidy_name("über_werkzeug"), "über werkzeug");
        assert_eq!(tidy_name("日本語_テスト"), "日本語 テスト");
        let long = "x".repeat(100);
        assert_eq!(utf16_len(&tidy_name(&long)), 40);
        assert!(tidy_name(&long).ends_with('…'));
        assert_eq!(tidy_name("-"), "-");
        assert_eq!(tidy_name(""), "");
        assert_eq!(tidy_name("!!!"), "");
    }

    #[test]
    fn safe_description_redacts_controls_markup_and_clips() {
        assert_eq!(safe_description(None), "");
        assert_eq!(safe_description(Some("")), "");
        assert_eq!(
            safe_description(Some("token ghp_0123456789abcdefghijABCDEFGHIJ0123456789")),
            "token ghp[REDACTED]"
        );
        assert_eq!(safe_description(Some("hello... ")), "hello");
        assert_eq!(safe_description(Some("a\u{0007}b\u{200e}c")), "a b c");
        assert_eq!(
            safe_description(Some("`code` *bold* ~x~ |y| \\z")),
            "code bold x y z"
        );
        assert_eq!(
            safe_description(Some("line1\nline2\t\tline3")),
            "line1 line2 line3"
        );
        assert_eq!(safe_description(Some("   ")), "");
        assert_eq!(safe_description(Some("dots....")), "dots");
        let clipped = safe_description(Some(&"y".repeat(100)));
        assert_eq!(utf16_len(&clipped), MAX_DESCRIPTION_CHARS);
        assert!(clipped.ends_with('…'));
        // U+FEFF (Cf) and U+0085 (Cc) are both replaced with a space.
        assert_eq!(safe_description(Some("\u{feff}hi\u{feff}")), "hi");
        assert_eq!(safe_description(Some("a\u{85}b")), "a b");
    }

    #[test]
    fn clip_matches_js_semantics() {
        assert_eq!(clip("hello", 5), "hello");
        assert_eq!(clip("hello!", 5), "hell…");
        assert_eq!(clip("hello world", 8), "hello w…");
        assert_eq!(clip("áéíóú", 5), "áéíóú");
        assert_eq!(clip("😀😀😀", 5), "😀😀…");
        assert_eq!(clip("😀😀", 4), "😀😀");
        assert_eq!(clip("", 40), "");
    }

    #[test]
    fn collapse_uses_js_whitespace() {
        assert_eq!(collapse("  a   b\t\nc  "), "a b c");
        assert_eq!(collapse("a\u{feff}b"), "a b");
        assert_eq!(collapse("a\u{85}b"), "a\u{85}b");
        assert_eq!(collapse("a\u{2028}b"), "a b");
    }

    #[test]
    fn useful_line_only_when_it_names_something() {
        assert_eq!(
            useful_tool_activity_line(&tool("execute", Some("Bash"), None)),
            None
        );
        assert_eq!(useful_tool_activity_line(&tool("other", None, None)), None);
        assert_eq!(
            useful_tool_activity_line(&tool("search", Some("Grep"), None)),
            None
        );
        assert_eq!(
            useful_tool_activity_line(&tool("fetch", Some("WebFetch"), None)),
            None
        );
        assert_eq!(
            useful_tool_activity_line(&tool("other", Some("mcp__phantombot__pbot_memory"), None)),
            Some("Using memory".into())
        );
        assert_eq!(
            useful_tool_activity_line(&tool("read", Some("Read"), Some("/a/b/c.ts"))),
            Some("Reading c.ts".into())
        );
        assert_eq!(
            useful_tool_activity_line(&tool("execute", Some("Bash"), None)),
            None
        );
        let mut described = tool("execute", Some("Bash"), None);
        described.description = Some("Run the tests".into());
        assert_eq!(
            useful_tool_activity_line(&described),
            Some("Run the tests".into())
        );
        let mut vault_plain = tool("execute", None, None);
        vault_plain.name = Some("mcp__phantombot__pbot_vault".into());
        assert_eq!(useful_tool_activity_line(&vault_plain), None);
    }

    #[test]
    fn vault_exec_with_no_program_is_not_useful() {
        let mut call = build_tool_call(
            Some("mcp__phantombot__pbot_vault"),
            Some(&json!({"action": "exec", "secrets": ["X"], "command": "$(cat secret)"})),
        );
        assert_eq!(tool_activity_line(&call), "Running with vault secrets");
        assert_eq!(useful_tool_activity_line(&call), None);
        call.description = Some("use the secret".into());
        assert_eq!(tool_activity_line(&call), "Running with vault secrets");
    }

    #[test]
    fn step_min_is_three_seconds() {
        assert_eq!(TOOL_STEP_MIN_MS, 3000);
        assert_eq!(MAX_DESCRIPTION_CHARS, 60);
    }

    #[test]
    fn basename_handles_windows_and_posix_paths() {
        assert_eq!(basename("/home/x/.ssh/config"), "config");
        assert_eq!(basename("C:\\Users\\x\\file.rs"), "file.rs");
        assert_eq!(basename("plain.txt"), "plain.txt");
        assert_eq!(basename("/a/b/"), "b");
        assert_eq!(basename(""), "");
        assert_eq!(basename("///"), "");
    }
}

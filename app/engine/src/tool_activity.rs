//! What a live activity surface (the PhantomChat activity bubble, the TUI's
//! tool rows and activity line) may say about a tool call — and whether the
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
//!     [`TOOL_STEP_MIN_MS`], so a quick call never flashes past. `useful` is a
//!     property of the line, not of the call: the vault run's line never
//!     carries the model's description, so it is only useful when it names a
//!     program.
//!
//! The PhantomChat wire format and feed stay in `src/channels/phantomchat/activity.ts`.

use regex::Regex;
use std::sync::OnceLock;

use crate::log;
use crate::turn::tool_note::ToolCallDetail;

/// How long a tool call must have been running before a surface shows it.
/// Short calls are noise; only the slow step explains the wait.
pub const TOOL_STEP_MIN_MS: u64 = 3000;

/// Longest model-written step description shown, in characters.
pub const MAX_DESCRIPTION_CHARS: usize = 60;

/// JS white space: ECMAScript WhiteSpace + LineTerminator (no U+0085).
fn is_js_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{FEFF}'
}

fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// JS `s.slice(0, max)` in UTF-16 units; a split surrogate pair drops the
/// dangling half.
fn utf16_prefix(s: &str, max: usize) -> String {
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

/// `clip(s, n)`: trim to `n` UTF-16 units with a trailing `…`.
pub fn clip(s: &str, n: usize) -> String {
    if utf16_len(s) > n {
        let head = if n <= 1 {
            String::new()
        } else {
            utf16_prefix(s, n - 1)
        };
        format!("{}…", head.trim_end_matches(is_js_space))
    } else {
        s.to_string()
    }
}

/// `collapse(s)`: runs of white space to single spaces, trimmed.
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

fn control_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[\p{Cc}\p{Cf}]").expect("control-char class"))
}

fn name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^\p{L}\p{N} .:-]").expect("tidy-name class"))
}

/// Keep a name readable and harmless: letters, digits and a little punctuation.
fn tidy_name(s: &str) -> String {
    let spaces = s.replace('_', " ");
    let kept = name_re().replace_all(&spaces, "");
    clip(&collapse(&kept), 40)
}

/// `"mcp__phantombot__pbot_memory"` → `"memory"`;
/// `"mcp__github__create_pr"` → `"github create pr"`.
pub fn friendly_tool_name(raw: Option<&str>) -> Option<String> {
    let raw = raw?;
    if raw.is_empty() {
        return None;
    }
    let parts: Vec<&str> = raw.split("__").filter(|p| !p.is_empty()).collect();
    let name = if parts.first() == Some(&"mcp") && parts.len() >= 3 {
        let server = parts[1];
        let joined = parts[2..].join(" ");
        let tool = joined.strip_prefix("pbot_").unwrap_or(&joined);
        if server == "phantombot" {
            tool.to_string()
        } else {
            format!("{server} {tool}")
        }
    } else {
        raw.strip_prefix("pbot_").unwrap_or(raw).to_string()
    };
    let tidied = tidy_name(&name);
    (!tidied.is_empty()).then_some(tidied)
}

fn basename(p: &str) -> String {
    p.rsplit(['\\', '/'])
        .find(|s| !s.is_empty())
        .unwrap_or("")
        .to_string()
}

/// The model's own description of a call, made safe to show: redacted,
/// stripped of control and markup characters, clipped. Empty when nothing
/// readable is left.
pub fn safe_description(raw: Option<&str>) -> String {
    let Some(raw) = raw else { return String::new() };
    if raw.is_empty() {
        return String::new();
    }
    let cleaned = log::redact(raw);
    let no_control = control_re().replace_all(&cleaned, " ");
    let no_markup: String = no_control
        .chars()
        .filter(|c| !matches!(c, '`' | '<' | '>' | '*' | '_' | '~' | '|' | '\\'))
        .collect();
    let collapsed = collapse(&no_markup);
    let trimmed = collapsed.trim_end_matches(|c| c == '.' || is_js_space(c));
    clip(trimmed, MAX_DESCRIPTION_CHARS)
}

/// The line a step shows, and whether that line tells the reader anything.
struct StepLine {
    line: String,
    useful: bool,
}

fn describe_tool_step(tool: &ToolCallDetail) -> StepLine {
    let vault = friendly_tool_name(tool.name.as_deref()).as_deref() == Some("vault");
    let described = if vault {
        String::new()
    } else {
        safe_description(tool.description.as_deref())
    };
    if !described.is_empty() {
        return StepLine {
            line: described,
            useful: true,
        };
    }
    let file = tool
        .locations
        .first()
        .map(|l| l.path.as_str())
        .filter(|p| !p.is_empty())
        .map(|p| tidy_name(&basename(p)))
        .unwrap_or_default();
    let program = tool
        .program
        .as_deref()
        .filter(|p| !p.is_empty())
        .map(tidy_name)
        .unwrap_or_default();
    if vault && tool.kind == "execute" {
        return if !program.is_empty() {
            StepLine {
                line: format!("Running {program} with vault secrets"),
                useful: true,
            }
        } else {
            StepLine {
                line: "Running with vault secrets".to_string(),
                useful: false,
            }
        };
    }
    match tool.kind.as_str() {
        "execute" => {
            // A phrasebook line is a fixed string from toolNote's table, never
            // command text, so it is shown as-is (tidied like any name).
            let phrase = tool
                .phrase
                .as_deref()
                .filter(|p| !p.is_empty())
                .map(tidy_name)
                .unwrap_or_default();
            if !phrase.is_empty() {
                return StepLine {
                    line: phrase,
                    useful: true,
                };
            }
            if !program.is_empty() {
                StepLine {
                    line: format!("Running {program}"),
                    useful: true,
                }
            } else {
                StepLine {
                    line: "Running a command".to_string(),
                    useful: false,
                }
            }
        }
        "read" => StepLine {
            line: if !file.is_empty() {
                format!("Reading {file}")
            } else {
                "Reading a file".to_string()
            },
            useful: !file.is_empty(),
        },
        "edit" => StepLine {
            line: if !file.is_empty() {
                format!("Editing {file}")
            } else {
                "Editing a file".to_string()
            },
            useful: !file.is_empty(),
        },
        "delete" => StepLine {
            line: if !file.is_empty() {
                format!("Deleting {file}")
            } else {
                "Deleting a file".to_string()
            },
            useful: !file.is_empty(),
        },
        "move" => StepLine {
            line: if !file.is_empty() {
                format!("Moving {file}")
            } else {
                "Moving a file".to_string()
            },
            useful: !file.is_empty(),
        },
        "search" => StepLine {
            line: "Searching".to_string(),
            useful: false,
        },
        "fetch" => StepLine {
            line: "Fetching from the web".to_string(),
            useful: false,
        },
        _ => match friendly_tool_name(tool.name.as_deref()) {
            Some(name) => StepLine {
                line: format!("Using {name}"),
                useful: true,
            },
            None => StepLine {
                line: "Using a tool".to_string(),
                useful: false,
            },
        },
    }
}

/// The line for one tool call, generic fallbacks included.
pub fn tool_activity_line(tool: &ToolCallDetail) -> String {
    describe_tool_step(tool).line
}

/// The line to SHOW for one tool call, or `None` when the call has no useful
/// description (only its kind or name). A surface drops the call rather than
/// print "Running a command".
pub fn useful_tool_activity_line(tool: &ToolCallDetail) -> Option<String> {
    let d = describe_tool_step(tool);
    d.useful.then_some(d.line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::tool_note::{build_tool_call, ToolLocation};
    use serde_json::json;

    fn tool(kind: &str, name: Option<&str>, path: Option<&str>) -> ToolCallDetail {
        ToolCallDetail {
            title: format!("{}: secret-args --token=abc", name.unwrap_or("tool")),
            name: name.map(str::to_string),
            kind: kind.to_string(),
            locations: path
                .map(|p| {
                    vec![ToolLocation {
                        path: p.to_string(),
                        line: None,
                    }]
                })
                .unwrap_or_default(),
            ..Default::default()
        }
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
            let line = tool_activity_line(&tool(k, Some("Bash"), None));
            assert!(!line.contains("secret"));
        }
        for k in ["edit", "delete", "move"] {
            let line = tool_activity_line(&tool(k, Some("Bash"), None));
            assert!(!line.contains("secret"));
        }
    }

    #[test]
    fn delete_and_move_kinds() {
        assert_eq!(
            tool_activity_line(&tool("delete", None, Some("/a/b.txt"))),
            "Deleting b.txt"
        );
        assert_eq!(
            tool_activity_line(&tool("move", None, Some("/a/b.txt"))),
            "Moving b.txt"
        );
        assert_eq!(
            tool_activity_line(&tool("delete", None, None)),
            "Deleting a file"
        );
        assert_eq!(
            tool_activity_line(&tool("move", None, None)),
            "Moving a file"
        );
    }

    #[test]
    fn step_text_model_description_then_phrasebook_then_program_then_generic() {
        let from = |name: &str, input: serde_json::Value| {
            tool_activity_line(&build_tool_call(Some(name), Some(&input)))
        };
        assert_eq!(
            from(
                "Bash",
                json!({"command": "gh pr checks 539 --repo x/y", "description": "Show CI status for PR 539."})
            ),
            "Show CI status for PR 539"
        );
        assert_eq!(
            from(
                "Bash",
                json!({"command": "cd /tmp/pc && GH_TOKEN=ghp_abc gh pr view 1"})
            ),
            "Checking a PR"
        );
        assert_eq!(
            from(
                "Bash",
                json!({"command": "timeout 25 /usr/local/bin/kubectl get pods"})
            ),
            "Checking the cluster"
        );
        assert_eq!(
            from("shell", json!({"command": ["bash", "-lc", "git status"]})),
            "Checking git status"
        );
        assert_eq!(
            from("Bash", json!({"command": "cd /x && mytool --go"})),
            "Running mytool"
        );
        assert_eq!(
            from("Bash", json!({"command": "$(cat secret) --flag"})),
            "Running a command"
        );
        assert_eq!(from("Bash", json!({"command": ""})), "Running a command");
        // A description is redacted and clipped.
        let leaky = from(
            "Bash",
            json!({"command": "curl x", "description": "Call API with ghp_0123456789abcdefghijABCDEFGHIJ0123456789"}),
        );
        assert!(!leaky.contains("ghp_0123456789"));
        let long = from(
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
    fn vault_runs_never_show_the_model_text_or_secret_names() {
        let line = tool_activity_line(&build_tool_call(
            Some("mcp__phantombot__pbot_vault"),
            Some(&json!({
                "action": "exec",
                "secrets": ["GITHUB_CLASSIC_TOKEN"],
                "command": "gh pr view 837",
                "description": "Use GITHUB_CLASSIC_TOKEN"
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
    fn friendly_names_are_tidied_and_clipped() {
        assert_eq!(
            friendly_tool_name(Some("pbot_vault")).as_deref(),
            Some("vault")
        );
        assert_eq!(
            friendly_tool_name(Some("x$(rm -rf)`y`")).as_deref(),
            Some("xrm -rfy")
        );
        let long = "a".repeat(100);
        let clipped = friendly_tool_name(Some(&long)).unwrap();
        assert!(utf16_len(&clipped) <= 40);
        assert_eq!(friendly_tool_name(None), None);
        assert_eq!(friendly_tool_name(Some("")), None);
    }

    #[test]
    fn a_call_with_only_its_kind_or_name_to_show_is_not_useful() {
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
            useful_tool_activity_line(&tool("read", Some("Read"), None)),
            None
        );
        assert_eq!(
            useful_tool_activity_line(&tool("read", Some("Read"), Some("/home/x/.ssh/config")))
                .as_deref(),
            Some("Reading config")
        );
        assert_eq!(
            useful_tool_activity_line(&tool("other", Some("mcp__phantombot__pbot_memory"), None))
                .as_deref(),
            Some("Using memory")
        );
        assert_eq!(
            useful_tool_activity_line(&build_tool_call(
                Some("Bash"),
                Some(&json!({"command": "git push"}))
            ))
            .as_deref(),
            Some("Pushing a branch")
        );
        assert_eq!(
            useful_tool_activity_line(&build_tool_call(
                Some("Bash"),
                Some(&json!({"command": "mytool --go"}))
            ))
            .as_deref(),
            Some("Running mytool")
        );
        assert_eq!(
            useful_tool_activity_line(&build_tool_call(
                Some("mcp__phantombot__pbot_vault"),
                Some(&json!({
                    "action": "exec",
                    "secrets": ["X"],
                    "command": "gh pr view 1",
                    "description": "Checking"
                }))
            ))
            .as_deref(),
            Some("Running gh with vault secrets")
        );
        assert_eq!(
            useful_tool_activity_line(&build_tool_call(
                Some("mcp__phantombot__pbot_vault"),
                Some(&json!({
                    "action": "exec",
                    "secrets": ["X"],
                    "description": "Checking"
                }))
            ))
            .as_deref(),
            Some("Using vault")
        );
    }

    #[test]
    fn description_strips_control_markup_and_trailing_dots() {
        assert_eq!(safe_description(None), "");
        assert_eq!(safe_description(Some("")), "");
        assert_eq!(safe_description(Some("hello.world..  ")), "hello.world");
        assert_eq!(safe_description(Some("a\u{0007}b")), "a b");
        assert_eq!(safe_description(Some("keep:safe-name")), "keep:safe-name");
        // Emoji counts in UTF-16 units for the clip.
        let emoji = "😀".repeat(40);
        let out = safe_description(Some(&emoji));
        assert!(utf16_len(&out) <= MAX_DESCRIPTION_CHARS);
    }

    #[test]
    fn basename_and_collapse_match_javascript() {
        assert_eq!(basename("/a/b/c.txt"), "c.txt");
        assert_eq!(basename("C:\\dir\\file.ts"), "file.ts");
        assert_eq!(basename(""), "");
        assert_eq!(collapse("  a\t\n b  "), "a b");
        assert_eq!(collapse("\u{feff}x\u{feff}"), "x");
        assert_eq!(clip("abcdef", 4), "abc…");
        assert_eq!(clip("abc", 4), "abc");
    }
}

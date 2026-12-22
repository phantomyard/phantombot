//! What a live activity surface (the PhantomChat activity bubble, the TUI's
//! tool rows and activity line) may say about a tool call — and whether the
//! call is worth showing at all (src/lib/toolActivity.ts, R8).
//!
//! Two rules live here so every surface agrees:
//!
//!   - WHAT a step may say: the short description the model wrote for the
//!     call (redacted, clipped), else the fixed phrasebook line for a known
//!     command, else the kind plus the program name or a file basename. Never
//!     the title or any argument: a command line or a URL can hold a secret.
//!
//!   - WHETHER it is shown: only a call with a USEFUL description (something
//!     naming what runs — not a bare kind or name), and only once it has been
//!     running for `TOOL_STEP_MIN_MS`.

use crate::log::redact as redact_for_log;
use crate::turn::tool_note::ToolCallDetail;

/// How long a tool call must have been running before a surface shows it.
pub const TOOL_STEP_MIN_MS: u64 = 3000;

/// Longest model-written step description shown, in characters.
pub const MAX_DESCRIPTION_CHARS: usize = 60;

/// `s.length` in UTF-16 code units.
fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `s.slice(0, n)` in UTF-16 code units.
fn slice_utf16(s: &str, n: usize) -> String {
    let u: Vec<u16> = s.encode_utf16().take(n).collect();
    String::from_utf16_lossy(&u)
}

/// `String.prototype.trim` whitespace: ECMAScript white space and line
/// terminators, NOT Rust's `trim` (which strips U+0085 and keeps U+FEFF).
fn is_js_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{FEFF}'
}

/// `s.length > n ? s.slice(0, n - 1).trimEnd() + "…" : s`.
pub fn clip(s: &str, n: usize) -> String {
    if js_len(s) > n {
        let head = slice_utf16(s, n - 1);
        format!("{}…", head.trim_end_matches(is_js_space))
    } else {
        s.to_string()
    }
}

/// `s.replace(/\s+/g, " ").trim()`.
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

/// Keep a name readable and harmless: letters, digits and a little punctuation.
fn tidy_name(s: &str) -> String {
    use std::sync::LazyLock;
    static UNDERSCORES: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"_+").expect("underscores"));
    static NOT_NAME: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"[^\p{L}\p{N} .:-]").expect("not a name char"));
    let spaced = UNDERSCORES.replace_all(s, " ");
    let cleaned = NOT_NAME.replace_all(&spaced, "");
    clip(&collapse(&cleaned), 40)
}

/// `"mcp__phantombot__pbot_memory"` → `"memory"`;
/// `"mcp__github__create_pr"` → `"github create pr"`.
pub fn friendly_tool_name(raw: Option<&str>) -> Option<String> {
    let raw = raw.filter(|s| !s.is_empty())?;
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
    let tidy = tidy_name(raw.strip_prefix("pbot_").unwrap_or(raw));
    (!tidy.is_empty()).then_some(tidy)
}

fn basename(p: &str) -> String {
    p.rsplit(['\\', '/'])
        .find(|part| !part.is_empty())
        .unwrap_or("")
        .to_string()
}

/// The model's own description of a call, made safe to show: redacted,
/// stripped of control and markup characters, clipped.
pub fn safe_description(raw: Option<&str>) -> String {
    use std::sync::LazyLock;
    static CONTROL_OR_FORMAT: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"[\p{Cc}\p{Cf}]").expect("control or format"));
    static MARKUP: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"[`<>*_~|\\]").expect("markup"));
    let raw = match raw {
        Some(r) if !r.is_empty() => r,
        _ => return String::new(),
    };
    let redacted = redact_for_log(raw);
    let spaced = CONTROL_OR_FORMAT.replace_all(&redacted, " ");
    let stripped = MARKUP.replace_all(&spaced, "");
    let collapsed = collapse(&stripped);
    let text = collapsed.trim_end_matches(|c| c == '.' || is_js_space(c));
    clip(text, MAX_DESCRIPTION_CHARS)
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
            let phrase = match tool.phrase.as_deref() {
                Some(p) if !p.is_empty() => tidy_name(p),
                _ => String::new(),
            };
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
        "read" | "edit" | "delete" | "move" => {
            let verb = match tool.kind.as_str() {
                "read" => "Reading",
                "edit" => "Editing",
                "delete" => "Deleting",
                _ => "Moving",
            };
            if !file.is_empty() {
                StepLine {
                    line: format!("{verb} {file}"),
                    useful: true,
                }
            } else {
                StepLine {
                    line: format!("{verb} a file"),
                    useful: false,
                }
            }
        }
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
/// description (only its kind or name).
pub fn useful_tool_activity_line(tool: &ToolCallDetail) -> Option<String> {
    let d = describe_tool_step(tool);
    d.useful.then_some(d.line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::tool_note::ToolLocation;

    fn detail(name: Option<&str>, kind: &str) -> ToolCallDetail {
        ToolCallDetail {
            title: "t".to_string(),
            name: name.map(str::to_string),
            kind: kind.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn friendly_tool_name_follows_the_mcp_shape() {
        assert_eq!(
            friendly_tool_name(Some("mcp__phantombot__pbot_memory")).as_deref(),
            Some("memory")
        );
        assert_eq!(
            friendly_tool_name(Some("mcp__github__create_pr")).as_deref(),
            Some("github create pr")
        );
        assert_eq!(
            friendly_tool_name(Some("pbot_tasks")).as_deref(),
            Some("tasks")
        );
        assert_eq!(friendly_tool_name(Some("Bash")).as_deref(), Some("Bash"));
        assert_eq!(
            friendly_tool_name(Some("my_weird tool!!")).as_deref(),
            Some("my weird tool")
        );
        assert_eq!(friendly_tool_name(Some("")), None);
        assert_eq!(friendly_tool_name(None), None);
    }

    #[test]
    fn tidy_name_keeps_only_unicode_letters_and_numbers() {
        // U+0345 is a combining mark (Other_Alphabetic), not a letter.
        assert_eq!(
            friendly_tool_name(Some("a\u{0345}b")).as_deref(),
            Some("ab")
        );
        assert_eq!(
            friendly_tool_name(Some("my\u{0345}_tool")).as_deref(),
            Some("my tool")
        );
        assert_eq!(
            friendly_tool_name(Some("mcp__github__create_pr")).as_deref(),
            Some("github create pr")
        );
    }

    #[test]
    fn safe_description_redacts_strips_and_clips() {
        assert_eq!(
            safe_description(Some("Checking deploy logs")),
            "Checking deploy logs"
        );
        assert_eq!(
            safe_description(Some("  lots   of   space \n\n here  ")),
            "lots of space here"
        );
        assert_eq!(
            safe_description(Some(
                "line with `code` *bold* <tag> _u_ ~s~ |pipe| \\slash\\"
            )),
            "line with code bold tag u s pipe slash"
        );
        assert_eq!(
            safe_description(Some("trailing dots...  ")),
            "trailing dots"
        );
        let long = "a".repeat(80);
        assert_eq!(
            safe_description(Some(&long)),
            format!("{}…", "a".repeat(59))
        );
        assert_eq!(safe_description(Some("\u{1}\u{7}")), "");
        assert_eq!(
            safe_description(Some("secret ghp_abcdef1234567890abcdef here")),
            "secret ghp[REDACTED] here"
        );
    }

    #[test]
    fn vault_run_lines_never_carry_the_description() {
        let mut t = detail(Some("mcp__phantombot__pbot_vault"), "execute");
        t.description = Some("hide me".to_string());
        t.program = Some("vault".to_string());
        assert_eq!(tool_activity_line(&t), "Running vault with vault secrets");
        assert_eq!(
            useful_tool_activity_line(&t).as_deref(),
            Some("Running vault with vault secrets")
        );

        let mut t = detail(Some("mcp__phantombot__pbot_vault"), "execute");
        t.description = Some("hide me".to_string());
        assert_eq!(tool_activity_line(&t), "Running with vault secrets");
        assert_eq!(useful_tool_activity_line(&t), None);
    }

    #[test]
    fn execute_lines_prefer_description_then_phrase_then_program() {
        let mut t = detail(Some("Bash"), "execute");
        t.description = Some("Checking deploy logs".to_string());
        t.program = Some("kubectl".to_string());
        assert_eq!(tool_activity_line(&t), "Checking deploy logs");
        assert_eq!(
            useful_tool_activity_line(&t).as_deref(),
            Some("Checking deploy logs")
        );

        let mut t = detail(Some("Bash"), "execute");
        t.program = Some("kubectl".to_string());
        t.phrase = Some("Running kubectl".to_string());
        assert_eq!(tool_activity_line(&t), "Running kubectl");
        assert_eq!(
            useful_tool_activity_line(&t).as_deref(),
            Some("Running kubectl")
        );

        let t = detail(Some("Bash"), "execute");
        assert_eq!(tool_activity_line(&t), "Running a command");
        assert_eq!(useful_tool_activity_line(&t), None);
    }

    #[test]
    fn file_kinds_use_the_basename() {
        let mut t = detail(Some("Read"), "read");
        t.locations = vec![ToolLocation {
            path: "/a/b/c/foo.ts".to_string(),
            line: None,
        }];
        assert_eq!(tool_activity_line(&t), "Reading foo.ts");
        assert_eq!(
            useful_tool_activity_line(&t).as_deref(),
            Some("Reading foo.ts")
        );

        let t = detail(Some("Read"), "read");
        assert_eq!(tool_activity_line(&t), "Reading a file");
        assert_eq!(useful_tool_activity_line(&t), None);

        let mut t = detail(Some("Edit"), "edit");
        t.locations = vec![ToolLocation {
            path: "C:\\x\\y\\note.md".to_string(),
            line: None,
        }];
        assert_eq!(tool_activity_line(&t), "Editing note.md");

        let mut t = detail(Some("Delete"), "delete");
        t.locations = vec![ToolLocation {
            path: "/tmp/gone".to_string(),
            line: None,
        }];
        assert_eq!(tool_activity_line(&t), "Deleting gone");

        let t = detail(Some("Move"), "move");
        assert_eq!(tool_activity_line(&t), "Moving a file");
        assert_eq!(useful_tool_activity_line(&t), None);
    }

    #[test]
    fn search_fetch_and_other_kinds() {
        assert_eq!(
            tool_activity_line(&detail(Some("Grep"), "search")),
            "Searching"
        );
        assert_eq!(
            useful_tool_activity_line(&detail(Some("Grep"), "search")),
            None
        );
        assert_eq!(
            tool_activity_line(&detail(Some("WebFetch"), "fetch")),
            "Fetching from the web"
        );
        assert_eq!(
            tool_activity_line(&detail(Some("mcp__github__create_pr"), "other")),
            "Using github create pr"
        );
        assert_eq!(
            useful_tool_activity_line(&detail(Some("mcp__github__create_pr"), "other")).as_deref(),
            Some("Using github create pr")
        );
        assert_eq!(tool_activity_line(&detail(None, "other")), "Using a tool");
        assert_eq!(useful_tool_activity_line(&detail(None, "other")), None);

        let mut t = detail(Some("Bash"), "execute");
        t.description = Some("  \u{1}  ".to_string());
        assert_eq!(tool_activity_line(&t), "Running a command");
        assert_eq!(useful_tool_activity_line(&t), None);
    }

    #[test]
    fn tool_step_minimum_is_three_seconds() {
        assert_eq!(TOOL_STEP_MIN_MS, 3000);
    }
}

//! What a live activity surface may say about a tool call (`src/lib/toolActivity.ts`)
//! — and whether the call is worth showing at all.
//!
//! Two rules live here so every surface agrees:
//!
//!   - WHAT a step may say: the short description the model wrote for the
//!     call (redacted, clipped), else the fixed phrasebook line for a known
//!     command, else the kind plus the program name or a file basename. Never
//!     the title or any argument: a command line or a URL can hold a secret.
//!   - WHETHER it is shown: only a call with a USEFUL description (something
//!     naming what runs — not a bare kind or name: "Running a command",
//!     "Using a tool", "tool"), and only once it has been running for
//!     `TOOL_STEP_MIN_MS`, so a quick call never flashes past. `useful` is a
//!     property of the line, not of the call: the vault run's line never
//!     carries the model's description, so it is only useful when it names a
//!     program.

use std::sync::OnceLock;

use regex::Regex;

use crate::turn::tool_note::ToolCallDetail;

/// How long a tool call must have been running before a surface shows it.
pub const TOOL_STEP_MIN_MS: u64 = 3000;

/// Longest model-written step description shown, in characters.
pub const MAX_DESCRIPTION_CHARS: usize = 60;

/// `String.prototype.trim`'s notion of white space: ECMAScript white space
/// (incl. U+FEFF) and line terminators, NOT U+0085 (Rust's `is_whitespace`
/// includes NEL and excludes FEFF).
fn is_js_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{FEFF}'
}

fn trim_end_js(s: &str) -> &str {
    s.trim_end_matches(is_js_space)
}

fn utf16_len(s: &str) -> usize {
    s.chars().map(|c| c.len_utf16()).sum()
}

/// JS `s.slice(0, max)` in UTF-16 units; a split surrogate pair drops the
/// dangling half (like `turn/tool_note.rs`).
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

/// `const clip = (s, n) => s.length > n ? s.slice(0, n - 1).trimEnd() + "…" : s;`
pub fn clip(s: &str, n: usize) -> String {
    if utf16_len(s) <= n {
        return s.to_string();
    }
    if n == 0 {
        return "…".to_string();
    }
    format!("{}…", trim_end_js(&utf16_prefix(s, n - 1)))
}

/// `s.replace(/\s+/g, " ").trim()` in ECMAScript white space.
fn collapse(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut pending = false;
    for c in s.chars() {
        if is_js_space(c) {
            pending = true;
        } else {
            if pending && !out.is_empty() {
                out.push(' ');
            }
            pending = false;
            out.push(c);
        }
    }
    out
}

fn re_underscores() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"_+").expect("static regex"))
}

fn re_non_name() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^\p{L}\p{N} .:-]").expect("static regex"))
}

/// Keep a name readable and harmless: letters, digits and a little punctuation.
fn tidy_name(s: &str) -> String {
    let step = re_underscores().replace_all(s, " ");
    let step = re_non_name().replace_all(&step, "");
    clip(&collapse(&step), 40)
}

/// `"mcp__phantombot__pbot_memory"` → `"memory"`; `"mcp__github__create_pr"`
/// → `"github create pr"`.
pub fn friendly_tool_name(raw: Option<&str>) -> Option<String> {
    let raw = raw.filter(|r| !r.is_empty())?;
    let parts: Vec<&str> = raw.split("__").filter(|p| !p.is_empty()).collect();
    if parts.first().copied() == Some("mcp") && parts.len() >= 3 {
        let server = parts[1];
        let joined = parts[2..].join(" ");
        let tool = joined.strip_prefix("pbot_").unwrap_or(&joined);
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

fn basename(p: &str) -> &str {
    p.split(['/', '\\']).rfind(|s| !s.is_empty()).unwrap_or("")
}

fn re_control() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[\p{Cc}\p{Cf}]").expect("static regex"))
}

fn re_markup() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[`<>*_~|\\]").expect("static regex"))
}

/// The model's own description of a call, made safe to show: redacted,
/// stripped of control and markup characters, clipped. Empty when nothing
/// readable is left.
pub fn safe_description(raw: Option<&str>) -> String {
    let raw = match raw {
        Some(r) if !r.is_empty() => r,
        _ => return String::new(),
    };
    let redacted = crate::log::redact(raw);
    let step = re_control().replace_all(&redacted, " ");
    let step = re_markup().replace_all(&step, "");
    let collapsed = collapse(&step);
    let stripped: String = collapsed
        .trim_end_matches(|c: char| c == '.' || is_js_space(c))
        .to_string();
    clip(&stripped, MAX_DESCRIPTION_CHARS)
}

/// The line a step shows, and whether that line tells the reader anything.
struct StepLine {
    line: String,
    useful: bool,
}

fn named(file: &str, verb: &str, fallback: &str) -> StepLine {
    if file.is_empty() {
        StepLine {
            line: fallback.to_string(),
            useful: false,
        }
    } else {
        StepLine {
            line: format!("{verb} {file}"),
            useful: true,
        }
    }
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
        Some(loc) if !loc.path.is_empty() => tidy_name(basename(&loc.path)),
        _ => String::new(),
    };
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
        "read" => named(&file, "Reading", "Reading a file"),
        "edit" => named(&file, "Editing", "Editing a file"),
        "delete" => named(&file, "Deleting", "Deleting a file"),
        "move" => named(&file, "Moving", "Moving a file"),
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
    use crate::turn::tool_note::build_tool_call;
    use serde_json::json;

    fn tool(kind: &str, name: Option<&str>, path: Option<&str>) -> ToolCallDetail {
        ToolCallDetail {
            title: format!("{}: secret-args --token=abc", name.unwrap_or("tool")),
            name: name.map(str::to_string),
            kind: kind.to_string(),
            locations: path
                .map(|p| {
                    vec![crate::turn::tool_note::ToolLocation {
                        path: p.to_string(),
                        line: None,
                    }]
                })
                .unwrap_or_default(),
            ..Default::default()
        }
    }

    #[test]
    fn lines_never_carry_arguments() {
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
    fn step_text_description_then_phrasebook_then_program_then_generic() {
        let line = |name: &str, input: serde_json::Value| {
            tool_activity_line(&build_tool_call(Some(name), Some(&input)))
        };
        assert_eq!(
            line(
                "Bash",
                json!({"command": "gh pr checks 539 --repo x/y", "description": "Show CI status for PR 539."})
            ),
            "Show CI status for PR 539"
        );
        assert_eq!(
            line(
                "Bash",
                json!({"command": "cd /tmp/pc && GH_TOKEN=ghp_abc gh pr view 1"})
            ),
            "Checking a PR"
        );
        assert_eq!(
            line(
                "Bash",
                json!({"command": "timeout 25 /usr/local/bin/kubectl get pods"})
            ),
            "Checking the cluster"
        );
        assert_eq!(
            line("shell", json!({"command": ["bash", "-lc", "git status"]})),
            "Checking git status"
        );
        assert_eq!(
            line("Bash", json!({"command": "cd /x && mytool --go"})),
            "Running mytool"
        );
        assert_eq!(
            line("Bash", json!({"command": "$(cat secret) --flag"})),
            "Running a command"
        );
        assert_eq!(line("Bash", json!({"command": ""})), "Running a command");
        let leaky = line(
            "Bash",
            json!({"command": "curl x", "description": "Call API with ghp_0123456789abcdefghijABCDEFGHIJ0123456789"}),
        );
        assert!(!leaky.contains("ghp_0123456789"));
        let long = line(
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
    fn friendly_names_are_tidied_and_clipped() {
        assert_eq!(
            friendly_tool_name(Some("pbot_vault")).as_deref(),
            Some("vault")
        );
        assert_eq!(
            friendly_tool_name(Some("x$(rm -rf)`y`")).as_deref(),
            Some("xrm -rfy")
        );
        let long = friendly_tool_name(Some(&"a".repeat(100))).unwrap();
        assert!(utf16_len(&long) <= 40);
        assert_eq!(friendly_tool_name(None), None);
        assert_eq!(friendly_tool_name(Some("")), None);
        // A name that tidies to nothing is not a name.
        assert_eq!(friendly_tool_name(Some("$$$")), None);
    }

    #[test]
    fn a_call_with_only_kind_or_name_is_not_useful() {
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
                Some(&json!({"action": "exec", "secrets": ["X"], "command": "gh pr view 1", "description": "Checking"}))
            ))
            .as_deref(),
            Some("Running gh with vault secrets")
        );
        assert_eq!(
            useful_tool_activity_line(&build_tool_call(
                Some("mcp__phantombot__pbot_vault"),
                Some(&json!({"action": "exec", "secrets": ["X"], "description": "Checking"}))
            ))
            .as_deref(),
            Some("Using vault")
        );
    }

    #[test]
    fn edit_delete_move_named_and_default_kinds() {
        assert_eq!(
            tool_activity_line(&tool("delete", Some("Bash"), Some("a/b.txt"))),
            "Deleting b.txt"
        );
        assert_eq!(
            tool_activity_line(&tool("move", Some("Bash"), Some("a\\b.txt"))),
            "Moving b.txt"
        );
        assert_eq!(
            tool_activity_line(&tool("delete", Some("Bash"), None)),
            "Deleting a file"
        );
        assert_eq!(
            tool_activity_line(&tool("move", Some("Bash"), None)),
            "Moving a file"
        );
        // An empty location path is falsy in TS: fall back to the generic line.
        assert_eq!(
            tool_activity_line(&tool("read", Some("Read"), Some(""))),
            "Reading a file"
        );
    }

    #[test]
    fn clip_and_whitespace_match_javascript() {
        assert_eq!(clip("update", 6), "update");
        assert_eq!(clip("update", 5), "upda…");
        // Trailing space before the ellipsis is trimmed (trimEnd).
        assert_eq!(clip("abc def", 5), "abc…");
        // Astral characters count 2 UTF-16 units, like JS .length.
        assert_eq!(clip("😀😀😀", 4), "😀…");
        assert_eq!(clip("😀😀", 4), "😀😀");
        // NEL is not JS whitespace; FEFF is.
        assert_eq!(collapse("a\u{85}b"), "a\u{85}b");
        assert_eq!(collapse("a\u{FEFF}b"), "a b");
        assert_eq!(collapse("  a \n\t b  "), "a b");
        assert_eq!(safe_description(Some("do it...  ")), "do it");
        assert_eq!(safe_description(Some("")), "");
        assert_eq!(safe_description(None), "");
    }
}

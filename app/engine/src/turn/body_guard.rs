//! Body-path guard (#718), ported from src/lib/bodyPathGuard.ts.
//!
//! Refuses a shell command that would publish a file PATH as the body of a
//! GitHub review, comment, issue or PR: `gh`'s string flags do no `@file`
//! expansion, so `--body @/tmp/r.md` posts the literal text. The working forms
//! (`--body-file <path>`, `gh api -F body=@<path>`) are not matched.
//!
//! Deterministic and always on: every turn gets the claude `PreToolUse` hook
//! (`<phantombot> __body_guard`) and the inline pi extension.

use serde_json::{json, Map, Value};

/// Hidden argv[2] that runs the claude PreToolUse hook (src/index.ts).
pub const BODY_GUARD_SUBCOMMAND: &str = "__body_guard";

/// `@/x`, `@~/x`, `@./x`, `@../x`: path-shaped however the value goes on.
const ROOTED_PATH: &str = r#"['"]?@(?:/|~/|\./|\.\./)[^\s'"]*"#;

/// `review.md`, `dir/r.md`: needs a slash or a FILE extension from a fixed
/// list, so `@lena` and `@kai.eriksen` are mentions, not paths.
const REL_PATH: &str =
    r#"[\w-][\w.-]*(?:\.(?:md|markdown|txt|json|ya?ml|html?|log|diff|patch)|/[^\s'"]*)"#;

/// `String.raw` of the TS `PATH_VALUE`, with the trailing lookahead turned
/// into a consuming delimiter (the fragment is rebuilt from the named group).
fn literal_path_flag_pattern() -> String {
    format!(
        r#"(?:^|\s)(?:--body(?:=|\s+)|-b(?:=|\s+)?|(?:-f|--raw-field)(?:=|\s+)?['"]?[A-Za-z_][\w.\[\]]*=)(?:(?P<rooted>{ROOTED_PATH})|'(?P<q1>@{REL_PATH})'|"(?P<q2>@{REL_PATH})"|(?P<bare>@{REL_PATH})(?:[\s;&|)]|$))"#
    )
}

fn is_js_space(c: char) -> bool {
    c.is_whitespace() || c == '\u{FEFF}'
}

/// True when the command invokes `gh`: bare or path-qualified (`/usr/bin/gh`,
/// `./gh`), in pipelines, `&&`, subshells and `$(which gh)`. Not `gh-pages`.
fn invokes_gh(command: &str) -> bool {
    let mut idx = 0usize;
    while let Some(pos) = command[idx..].find("gh") {
        let i = idx + pos;
        let prev_ok = match command[..i].chars().next_back() {
            None => true,
            Some(c) => is_js_space(c) || matches!(c, ';' | '&' | '|' | '(' | '`' | '$' | '/'),
        };
        let next_ok = match command[i + 2..].chars().next() {
            None => true,
            Some(c) => !(c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-'),
        };
        if prev_ok && next_ok {
            return true;
        }
        idx = i + 1;
    }
    false
}

/// The offending fragment when `command` would publish a literal `@path` body
/// through `gh`, else None.
pub fn find_literal_body_path(command: &str) -> Option<String> {
    if !invokes_gh(command) {
        return None;
    }
    let re = regex::Regex::new(&literal_path_flag_pattern()).expect("static regex");
    let caps = re.captures(command)?;
    let whole = caps.get(0)?;
    let fragment = if let Some(bare) = caps.name("bare") {
        // The bare alternative consumed the trailing delimiter; keep the path
        // value only (TS uses a lookahead, so the delimiter is not matched).
        &command[whole.start()..bare.end()]
    } else {
        whole.as_str()
    };
    Some(fragment.trim().to_string())
}

/// What the turn's model is told when a command is refused.
pub fn body_path_guard_message(fragment: &str) -> String {
    format!(
        "Blocked by phantombot: `{fragment}` would publish the literal path text, \
         not the file's contents (gh string flags do no @file expansion). This \
         command was not run. Use `--body-file <path>` for gh pr/issue \
         review/comment/create/edit, or `-F body=@<path>` (capital F) for gh api. \
         After posting, read the body back to confirm it published."
    )
}

/// The command a tool call would run, for the shell tools of either harness.
fn command_of<'a>(tool: &str, input: Option<&'a Value>) -> Option<&'a str> {
    if !tool.eq_ignore_ascii_case("bash") {
        return None;
    }
    input?.get("command")?.as_str()
}

/// Decide one tool call: None = run it, Some = the refusal.
pub fn body_path_guard_check(tool: &str, input: Option<&Value>) -> Option<String> {
    let command = command_of(tool, input)?;
    let fragment = find_literal_body_path(command)?;
    Some(body_path_guard_message(&fragment))
}

/// The claude `PreToolUse` hook: 0 runs the call, 2 blocks it.
pub fn run_body_guard_hook<F: FnMut(&str)>(stdin_text: &str, mut stderr: F) -> i32 {
    let Ok(event) = serde_json::from_str::<Value>(stdin_text) else {
        return 0;
    };
    let Some(obj) = event.as_object() else {
        return 0;
    };
    let Some(tool_name) = obj.get("tool_name").and_then(Value::as_str) else {
        return 0;
    };
    let refusal = body_path_guard_check(tool_name, obj.get("tool_input"));
    match refusal {
        None => 0,
        Some(msg) => {
            stderr(&format!("{msg}\n"));
            2
        }
    }
}

/// POSIX-sh double-quote one argv word.
fn quote_arg(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        if matches!(c, '"' | '\\' | '$' | '`') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// The quoted shell command the claude PreToolUse hook runs.
pub fn claude_body_guard_hook_command(command: &[String]) -> String {
    let mut words: Vec<String> = command.to_vec();
    words.push(BODY_GUARD_SUBCOMMAND.to_string());
    words
        .iter()
        .map(|w| quote_arg(w))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The claude PreToolUse hook entry with TypeScript's key order, for a
/// byte-identical `--settings` payload.
pub fn claude_body_guard_hook_entry_json(command: &[String]) -> String {
    let joined = claude_body_guard_hook_command(command);
    format!(
        "{{\"matcher\":\"Bash\",\"hooks\":[{{\"type\":\"command\",\"command\":{},\"timeout\":10}}]}}",
        serde_json::to_string(&joined).expect("string serializes")
    )
}

/// The claude PreToolUse entry for the guard: Bash calls only.
pub fn claude_body_guard_hook_entry(command: &[String]) -> Value {
    let joined = claude_body_guard_hook_command(command);
    json!({
        "matcher": "Bash",
        "hooks": [
            {
                "type": "command",
                "command": joined,
                "timeout": 10,
            }
        ],
    })
}

/// The slice of pi's ExtensionAPI the guard touches (inline pi extension).
pub fn phantombot_body_guard_check(tool_name: &str, input: &Value) -> Option<Map<String, Value>> {
    let refusal = body_path_guard_check(tool_name, Some(input))?;
    let mut out = Map::new();
    out.insert("block".into(), Value::Bool(true));
    out.insert("reason".into(), Value::String(refusal));
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLOCKED: &[&str] = &[
        "gh pr review 715 --request-changes --body @/home/lena/scratch/review-body.md",
        "gh api -f body=@/tmp/kai-715-repost-ack.md repos/phantomyard/phantombot/issues/715/comments",
        "gh api repos/o/r/issues/717/comments -f body=@/tmp/lena717reply.md",
        "gh pr comment 301 --body \"@/tmp/c301.md\"",
        "gh pr comment 1 --body=@./notes.md",
        "gh issue comment 9 -b @~/r.md",
        "gh api --raw-field body=@/tmp/x.md repos/o/r/pulls/1/reviews",
        "cd /tmp && gh pr review 1 --approve --body @/tmp/r.md",
        "gh pr comment 419 -b@/tmp/x.md",
        "gh pr comment 419 -b=@/tmp/x.md",
        "gh pr review 419 --body @review.md",
        "gh pr review 419 --body \"@review.md\"",
        "gh pr comment 1 --body @scratch/r754.md && echo ok",
        "gh api repos/o/r/issues/1/comments -f body=@reply.md",
        "/usr/local/bin/gh pr review 1 --body @/tmp/x.md",
        "./gh pr comment 1 --body @/tmp/x.md",
        "/opt/homebrew/bin/gh api -f body=@/tmp/x.md repos/o/r/issues/1/comments",
        "$(which gh) pr review 1 --body @/tmp/x.md",
    ];

    const ALLOWED: &[&str] = &[
        "gh pr review 715 --request-changes --body-file /tmp/review.md",
        "gh api -F body=@/tmp/review.md repos/o/r/issues/1/comments",
        "gh pr comment 1 --body \"@kaieriksen thanks, fixed in abc123\"",
        "gh api -f body=@lena repos/o/r/issues/1/comments",
        "gh pr comment 1 --body \"@andrew please look\"",
        "gh pr comment 1 --body \"@kai.eriksen thanks\"",
        "gh pr comment 1 -b@kaieriksen",
        "gh pr comment 1 --body-file -",
        "curl -d @/tmp/payload.json https://example.com --body @/tmp/x",
        "echo --body @/tmp/x",
        "gh pr comment 1 --body \"@kai.eriksen\"",
        "gh pr comment 1 --body @kai.eriksen",
        "gh-pages deploy --body @/tmp/x.md",
    ];

    #[test]
    fn blocks_literal_body_paths() {
        for cmd in BLOCKED {
            assert!(
                find_literal_body_path(cmd).is_some(),
                "expected blocked: {cmd}"
            );
        }
    }

    #[test]
    fn allows_file_forms_and_mentions() {
        for cmd in ALLOWED {
            assert!(
                find_literal_body_path(cmd).is_none(),
                "expected allowed: {cmd} (got {:?})",
                find_literal_body_path(cmd)
            );
        }
    }

    #[test]
    fn fragment_is_the_offending_command_text() {
        let f = find_literal_body_path("gh pr comment 1 --body @/tmp/x.md").unwrap();
        assert_eq!(f, "--body @/tmp/x.md");
        let f = find_literal_body_path("gh api -f body=@/tmp/x.md repos/o/r/issues/1").unwrap();
        assert_eq!(f, "-f body=@/tmp/x.md");
    }

    #[test]
    fn only_shell_tools_are_checked() {
        let input = json!({ "command": "gh pr comment 1 --body @/tmp/x" });
        assert!(body_path_guard_check("Write", Some(&input)).is_none());
        assert!(body_path_guard_check("bash", Some(&input))
            .unwrap()
            .contains("--body-file"));
        assert!(body_path_guard_check("Bash", Some(&input))
            .unwrap()
            .contains("--body-file"));
    }

    #[test]
    fn hook_blocks_with_exit_2_and_tells_the_right_flag() {
        let mut err = String::new();
        let code = run_body_guard_hook(
            &json!({
                "tool_name": "Bash",
                "tool_input": { "command": "gh pr review 1 --body @/tmp/r.md" }
            })
            .to_string(),
            |s| err.push_str(s),
        );
        assert_eq!(code, 2);
        assert!(err.contains("--body-file"));
    }

    #[test]
    fn hook_allows_ordinary_command_and_unreadable_event() {
        assert_eq!(
            run_body_guard_hook(
                &json!({"tool_name": "Bash", "tool_input": {"command": "ls"}}).to_string(),
                |_| {}
            ),
            0
        );
        assert_eq!(run_body_guard_hook("not json", |_| {}), 0);
    }

    #[test]
    fn hook_entry_matches_bash_and_reenters_phantombot() {
        let e = claude_body_guard_hook_entry(&["/bin/pb".into()]);
        assert_eq!(e["matcher"], "Bash");
        assert_eq!(e["hooks"][0]["command"], "\"/bin/pb\" \"__body_guard\"");
        assert_eq!(e["hooks"][0]["timeout"], 10);
    }

    #[test]
    fn extension_blocks_literal_and_allows_capital_f() {
        let blocked = phantombot_body_guard_check(
            "bash",
            &json!({"command": "gh api -f body=@/tmp/x.md repos/o/r/issues/1/comments"}),
        )
        .unwrap();
        assert_eq!(blocked["block"], true);
        assert!(phantombot_body_guard_check(
            "bash",
            &json!({"command": "gh api -F body=@/tmp/x.md repos/o/r/issues/1/comments"}),
        )
        .is_none());
    }
}

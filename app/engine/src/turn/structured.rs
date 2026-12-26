//! Structured (JSON) output for a turn (src/engine/structured.ts): the
//! instruction that asks for it, the parser that recovers it from a model
//! reply, and the validator-bridge message format.
//!
//! Validation itself is the application's schema's job; this module only gets
//! a JSON value out of free text reliably and reports precisely why an answer
//! was rejected, because that report is what the retry shows the model.
//!
//! `JSON.stringify` keeps member order, serde_json's default map sorts keys;
//! the instruction's schema text follows that sort order (the schema is
//! expanded for the model, not compared byte-for-byte).

use serde_json::Value;

/// Appended to the system prompt of a structured turn
/// (`structuredOutputInstruction`).
pub fn structured_output_instruction(json_schema: Option<&Value>) -> String {
    let mut lines = vec![
        "## Output format".to_string(),
        "Reply with exactly ONE JSON value and nothing else: no prose before or after it, no markdown code fence, no comments.".to_string(),
    ];
    if let Some(schema) = json_schema {
        lines.push("The value MUST validate against this JSON Schema:".to_string());
        lines.push(serde_json::to_string(schema).unwrap_or_else(|_| "null".to_string()));
    }
    lines.join("\n")
}

/// `String.prototype.slice(0, n)` for the previous answer: counts UTF-16 code
/// units and stops at `n`. A split surrogate pair becomes U+FFFD (Rust strings
/// cannot hold a lone surrogate).
fn slice_utf16(s: &str, n: usize) -> String {
    let units: Vec<u16> = s.encode_utf16().take(n).collect();
    String::from_utf16_lossy(&units)
}

/// The follow-up message for a retry after an invalid answer
/// (`structuredRetryMessage`).
pub fn structured_retry_message(
    original_message: &str,
    previous_answer: &str,
    problem: &str,
) -> String {
    [
        original_message,
        "",
        "Your previous answer was rejected:",
        problem,
        "",
        "Previous answer (for reference only):",
        &slice_utf16(previous_answer, 4000),
        "",
        "Answer again with ONLY the corrected JSON value.",
    ]
    .join("\n")
}

/// `parseJsonReply` result.
#[derive(Debug, Clone, PartialEq)]
pub enum ParseOutcome {
    Ok { value: Value },
    Invalid { problem: String },
}

/// Recover a JSON value from a reply. Accepts a bare value, a value wrapped
/// in a ```json fence, or — as a last resort — the first balanced object or
/// array in the text. Never evaluates anything.
pub fn parse_json_reply(text: &str) -> ParseOutcome {
    let trimmed = crate::js::trim(text);
    if trimmed.is_empty() {
        return ParseOutcome::Invalid {
            problem: "the reply was empty".to_string(),
        };
    }

    let mut candidates: Vec<&str> = vec![trimmed];
    if let Some(fenced) = first_fence_capture(trimmed) {
        if !fenced.is_empty() {
            candidates.push(crate::js::trim(fenced));
        }
    }
    if let Some(balanced) = first_balanced(trimmed) {
        candidates.push(balanced);
    }

    let mut last_error = "no JSON value found".to_string();
    for candidate in candidates {
        match parse_json(candidate) {
            Ok(value) => return ParseOutcome::Ok { value },
            Err(message) => last_error = format!("invalid JSON: {message}"),
        }
    }
    ParseOutcome::Invalid {
        problem: last_error,
    }
}

/// `JSON.parse`: serde_json accepts the same JSON grammar. Numbers outside
/// f64's range are rejected here where JavaScript yields Infinity; such a
/// value is not a usable structured answer either way.
fn parse_json(candidate: &str) -> Result<Value, String> {
    serde_json::from_str(candidate).map_err(|e| e.to_string())
}

/// JavaScript `\s` (the regex class): ECMAScript WhiteSpace + LineTerminator,
/// which excludes Rust's U+0085 and includes U+FEFF.
fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'
            | '\u{000A}'
            | '\u{000B}'
            | '\u{000C}'
            | '\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// The capture group of `/```(?:json|JSON)?\s*\n?([\s\S]*?)```/`: the found
/// fence (the first start position that reaches a closing fence). The caller
/// decides whether a present-but-empty capture is pushed (JS truthiness).
fn first_fence_capture(text: &str) -> Option<&str> {
    let mut from = 0;
    while let Some(idx) = text[from..].find("```") {
        let start = from + idx + 3;
        let rest = &text[start..];
        let rest = rest
            .strip_prefix("json")
            .or_else(|| rest.strip_prefix("JSON"))
            .unwrap_or(rest);
        // `\s*` is greedy over whitespace, so `\n?` has nothing left to eat.
        let rest = rest.trim_start_matches(is_js_space);
        if let Some(close) = rest.find("```") {
            return Some(&rest[..close]);
        }
        from = start;
    }
    None
}

/// The first balanced `{…}` or `[…]` span, string-literal aware. `None` when
/// the text holds no opening bracket or the span is never closed.
fn first_balanced(text: &str) -> Option<&str> {
    let start = text.find(['[', '{'])?;
    let open = text[start..].chars().next()?;
    let close = if open == '{' { '}' } else { ']' };
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escaped = false;
    for (offset, c) in text[start..].char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        if c == '"' {
            in_string = true;
        } else if c == open {
            depth += 1;
        } else if c == close {
            depth -= 1;
            if depth == 0 {
                return Some(&text[start..start + offset + c.len_utf8()]);
            }
        }
    }
    None
}

/// One rejection from the application's schema validator, already unwrapped
/// from the schema library's path shape: each segment's `String(...)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationIssue {
    pub path: Vec<String>,
    pub message: String,
}

/// `validateOutput`'s rejection report: `- path: message` lines joined by
/// newline, at most the first ten issues, a top-level issue without a path
/// printed as `- message`.
pub fn format_validation_issues(issues: &[ValidationIssue]) -> String {
    issues
        .iter()
        .take(10)
        .map(|issue| {
            let path = issue.path.join(".");
            if path.is_empty() {
                format!("- {}", issue.message)
            } else {
                format!("- {path}: {}", issue.message)
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `validateOutput` result.
#[derive(Debug, Clone, PartialEq)]
pub enum ValidateOutcome {
    Ok { value: Value },
    Invalid { problem: String },
}

impl ValidateOutcome {
    /// A validator that rejected the value with structured issues.
    pub fn rejected(issues: &[ValidationIssue]) -> Self {
        ValidateOutcome::Invalid {
            problem: format_validation_issues(issues),
        }
    }

    /// A validator that threw: `validator threw: <message>`.
    pub fn threw(message: &str) -> Self {
        ValidateOutcome::Invalid {
            problem: format!("validator threw: {message}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn instruction_without_schema_is_the_two_lines() {
        assert_eq!(
            structured_output_instruction(None),
            "## Output format\nReply with exactly ONE JSON value and nothing else: no prose before or after it, no markdown code fence, no comments."
        );
    }

    #[test]
    fn instruction_with_schema_appends_the_schema_text() {
        // Keys chosen so the sorted serde_json map order equals the order
        // JSON.stringify would print for an object written in this order.
        let schema = json!({"a": {"type": "string"}, "b": 2});
        assert_eq!(
            structured_output_instruction(Some(&schema)),
            "## Output format\n\
Reply with exactly ONE JSON value and nothing else: no prose before or after it, no markdown code fence, no comments.\n\
The value MUST validate against this JSON Schema:\n\
{\"a\":{\"type\":\"string\"},\"b\":2}"
        );
    }

    #[test]
    fn retry_message_matches_typescript_shape() {
        assert_eq!(
            structured_retry_message("do it", "{\"a\":1}", "invalid JSON: x"),
            "do it\n\nYour previous answer was rejected:\ninvalid JSON: x\n\nPrevious answer (for reference only):\n{\"a\":1}\n\nAnswer again with ONLY the corrected JSON value."
        );
    }

    #[test]
    fn retry_message_truncates_the_previous_answer_at_4000_utf16_units() {
        let long = "x".repeat(5000);
        let msg = structured_retry_message("q", &long, "p");
        assert!(msg.contains(&format!(
            "\n\nPrevious answer (for reference only):\n{}\n\nAnswer again",
            "x".repeat(4000)
        )));
        assert!(!msg.contains(&"x".repeat(4001)));
        // UTF-16 units, not bytes: a 4001-unit emoji string stops at 4000
        // units (2000 emoji), where a byte-based cut would stop much earlier.
        let emoji = "😀".repeat(2500);
        let msg = structured_retry_message("q", &emoji, "p");
        assert!(msg.contains(&format!(
            "\n\nPrevious answer (for reference only):\n{}\n\nAnswer again",
            "😀".repeat(2000)
        )));
    }

    #[test]
    fn empty_reply_is_reported_as_empty() {
        for text in ["", "   ", "\n\t "] {
            assert_eq!(
                parse_json_reply(text),
                ParseOutcome::Invalid {
                    problem: "the reply was empty".into()
                }
            );
        }
    }

    #[test]
    fn bare_values_parse() {
        assert_eq!(
            parse_json_reply("  {\"a\":1}  "),
            ParseOutcome::Ok {
                value: json!({"a": 1})
            }
        );
        assert_eq!(
            parse_json_reply("\"quoted string\""),
            ParseOutcome::Ok {
                value: json!("quoted string")
            }
        );
        assert_eq!(
            parse_json_reply("123"),
            ParseOutcome::Ok { value: json!(123) }
        );
        assert_eq!(
            parse_json_reply("true"),
            ParseOutcome::Ok { value: json!(true) }
        );
        assert_eq!(
            parse_json_reply("null"),
            ParseOutcome::Ok { value: Value::Null }
        );
    }

    #[test]
    fn fenced_replies_parse_with_json_or_plain_fences() {
        for text in [
            "```json\n{\"a\":1}\n```",
            "```JSON\n{\"a\":1}\n```",
            "```\n{\"a\":1}\n```",
            "pre ```json\n{\"a\":1}\n``` suf",
            "text before ```json\n\n{\"k\":\"v\"}\n\n``` after",
        ] {
            let got = parse_json_reply(text);
            match got {
                ParseOutcome::Ok { value } => {
                    assert!(value.is_object(), "{text} -> {value}");
                }
                other => panic!("{text} -> {other:?}"),
            }
        }
        // The empty-capture fence is not pushed as a candidate: the bare
        // value inside the fence is reached through the balanced scan.
        assert_eq!(
            parse_json_reply("text before ```json\n\n{\"k\":\"v\"}\n\n``` after"),
            ParseOutcome::Ok {
                value: json!({"k": "v"})
            }
        );
        // A fence containing prose fails, and the next candidate (the
        // balanced span outside the fence) answers.
        assert_eq!(
            parse_json_reply("```json\nnot json\n```\n{\"a\":1}"),
            ParseOutcome::Ok {
                value: json!({"a": 1})
            }
        );
        // A fence holding only prose with no JSON anywhere is a parse error,
        // not "no JSON value found" — the fenced candidate's error is last.
        match parse_json_reply("```json\nnot json\n```") {
            ParseOutcome::Invalid { problem } => {
                assert!(problem.starts_with("invalid JSON: "), "{problem}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn balanced_scan_is_string_literal_aware_and_handles_nesting() {
        assert_eq!(
            parse_json_reply("Here you go:\n{\"a\": [1,2,{}], \"b\": \"}\"}\nDone"),
            ParseOutcome::Ok {
                value: json!({"a": [1, 2, {}], "b": "}"})
            }
        );
        assert_eq!(
            parse_json_reply("escaped {\"a\":\"\\\"}\"} ok"),
            ParseOutcome::Ok {
                value: json!({"a": "\"}"})
            }
        );
        assert_eq!(
            parse_json_reply("Array [1, 2, 3] ok"),
            ParseOutcome::Ok {
                value: json!([1, 2, 3])
            }
        );
    }

    #[test]
    fn invalid_json_reports_the_last_parse_error() {
        let got = parse_json_reply("{bad json}");
        match got {
            ParseOutcome::Invalid { problem } => {
                assert!(problem.starts_with("invalid JSON: "), "{problem}");
            }
            other => panic!("{other:?}"),
        }
        // The first balanced span is `{good}` (not valid JSON), and the
        // unclosed second brace is never a candidate: the first candidate's
        // parse error is the reported one.
        match parse_json_reply("first {good} then {bad") {
            ParseOutcome::Invalid { problem } => {
                assert!(problem.starts_with("invalid JSON: "), "{problem}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn plain_prose_is_a_parse_error() {
        // The trimmed reply is always candidate 0, so "no JSON value found"
        // is unreachable unless there is no text at all (empty is handled
        // earlier) — matches bun.
        match parse_json_reply("plain prose") {
            ParseOutcome::Invalid { problem } => {
                assert!(problem.starts_with("invalid JSON: "), "{problem}")
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn validation_issues_format_paths_and_cap_at_ten() {
        let issues = vec![
            ValidationIssue {
                path: vec!["items".into(), "2".into(), "name".into()],
                message: "Required".into(),
            },
            ValidationIssue {
                path: vec![],
                message: "Unrecognized key".into(),
            },
        ];
        assert_eq!(
            format_validation_issues(&issues),
            "- items.2.name: Required\n- Unrecognized key"
        );
        let many: Vec<ValidationIssue> = (0..12)
            .map(|i| ValidationIssue {
                path: vec![format!("k{i}")],
                message: "bad".into(),
            })
            .collect();
        let rendered = format_validation_issues(&many);
        assert_eq!(rendered.lines().count(), 10);
        assert!(rendered.contains("- k0: bad"));
        assert!(rendered.contains("- k9: bad"));
        assert!(!rendered.contains("- k10: bad"));
    }

    #[test]
    fn validate_outcome_helpers_format_like_validate_output() {
        assert_eq!(
            ValidateOutcome::rejected(&[ValidationIssue {
                path: vec![],
                message: "wrong type".into()
            }]),
            ValidateOutcome::Invalid {
                problem: "- wrong type".into()
            }
        );
        assert_eq!(
            ValidateOutcome::threw("boom"),
            ValidateOutcome::Invalid {
                problem: "validator threw: boom".into()
            }
        );
    }
}

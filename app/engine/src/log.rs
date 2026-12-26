//! `lib/logger.ts`: one JSON line per event on stderr, `{ts, level, msg,
//! ...fields}`, filtered by `PHANTOMBOT_LOG_LEVEL` (default `info`) and passed
//! through the same redaction as `lib/redact.ts`'s `redactForLog`.

use regex::Regex;
use serde_json::{Map, Value};
use std::sync::OnceLock;

#[derive(Clone, Copy)]
pub enum Level {
    Debug = 10,
    Info = 20,
    Warn = 30,
    Error = 40,
}

impl Level {
    fn name(self) -> &'static str {
        match self {
            Level::Debug => "debug",
            Level::Info => "info",
            Level::Warn => "warn",
            Level::Error => "error",
        }
    }
}

/// The threshold. An unknown level name makes every comparison false in the
/// TypeScript logger, so everything is logged; that is kept.
fn min_level() -> Option<i32> {
    match std::env::var("PHANTOMBOT_LOG_LEVEL").as_deref() {
        Err(_) | Ok("info") => Some(20),
        Ok("debug") => Some(10),
        Ok("warn") => Some(30),
        Ok("error") => Some(40),
        Ok(_) => None,
    }
}

pub fn emit(level: Level, msg: &str, fields: &[(&str, Value)]) {
    if min_level().is_some_and(|min| (level as i32) < min) {
        return;
    }
    let mut line = Map::new();
    line.insert(
        "ts".into(),
        Value::String(crate::js::iso(crate::js::now_ms())),
    );
    line.insert("level".into(), Value::String(level.name().into()));
    line.insert("msg".into(), Value::String(msg.into()));
    for (k, v) in fields {
        line.insert((*k).into(), v.clone());
    }
    let text = serialize_in_order(&line, &["ts", "level", "msg"], fields);
    crate::log_sink::write_log_line(&format!("{}\n", redact(&text)));
}

/// serde_json's map sorts keys; the TypeScript line is in insertion order.
fn serialize_in_order(map: &Map<String, Value>, head: &[&str], fields: &[(&str, Value)]) -> String {
    let mut out = String::from("{");
    let keys = head.iter().copied().chain(fields.iter().map(|(k, _)| *k));
    let mut seen = Vec::new();
    for k in keys {
        if seen.contains(&k) {
            continue;
        }
        seen.push(k);
        if out.len() > 1 {
            out.push(',');
        }
        out.push_str(&Value::String(k.into()).to_string());
        out.push(':');
        out.push_str(&map[k].to_string());
    }
    out.push('}');
    out
}

pub fn debug(msg: &str, fields: &[(&str, Value)]) {
    emit(Level::Debug, msg, fields);
}

pub fn info(msg: &str, fields: &[(&str, Value)]) {
    emit(Level::Info, msg, fields);
}

pub fn warn(msg: &str, fields: &[(&str, Value)]) {
    emit(Level::Warn, msg, fields);
}

pub fn error(msg: &str, fields: &[(&str, Value)]) {
    emit(Level::Error, msg, fields);
}

/// `redactForLog`, rule for rule. JavaScript's `\b` is ASCII-only, hence
/// `(?-u:\b)`.
pub fn redact(text: &str) -> String {
    static RULES: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    let rules = RULES.get_or_init(|| {
        let b = r"(?-u:\b)";
        let ws = crate::js::WS;
        [
            (format!(r"{b}(ghp|github_pat|sk|xox[baprs])[-_][-A-Za-z0-9_]{{16,}}{b}"), "${1}_[REDACTED]"),
            (format!(r"(?i){b}(bearer)[{ws}]+[A-Za-z0-9._~+/=-]{{12,}}"), "${1} [REDACTED]"),
            (
                format!(r"{b}(?:A3T[A-Z0-9]|AKIA|ASIA|AGPA|AIDA|AROA|AIPA|ANPA|ANVA)[A-Z0-9]{{16}}{b}"),
                "[AWS_KEY_REDACTED]",
            ),
            (
                format!(r"(?i){b}(aws_secret_access_key|aws_secret)[{ws}]*[:=][{ws}]*([A-Za-z0-9/+=]{{40}})"),
                "${1}=[REDACTED]",
            ),
            (format!(r"(?i){b}[A-Z0-9._%+-]+@[A-Z0-9.-]+\.[A-Z]{{2,}}{b}"), "[EMAIL_REDACTED]"),
            (
                format!(r#"(?i){b}([A-Z0-9_]*(?:TOKEN|SECRET|PASSWORD|API_KEY|WEBHOOK|KEY)[A-Z0-9_]*)[{ws}]*=[{ws}]*([^{ws}"'`]+)"#),
                "${1}=[REDACTED]",
            ),
            (
                format!(r#"(?i)("[A-Z0-9_]*(?:TOKEN|SECRET|PASSWORD|API_KEY|WEBHOOK|KEY)[A-Z0-9_]*"[{ws}]*:[{ws}]*)(?:"(?:[^"\\]|\\.)*"|-?\d[\d.eE+-]*|true|false|null)"#),
                r#"${1}"[REDACTED]""#,
            ),
        ]
        .into_iter()
        .map(|(re, to)| (Regex::new(&re).expect("redaction rule"), to))
        .collect()
    });
    let mut out = text.to_string();
    for (re, to) in rules {
        out = re.replace_all(&out, *to).into_owned();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::redact;

    #[test]
    fn redaction_matches_redact_for_log() {
        assert_eq!(redact("ghp_abcdefghijklmnop1234"), "ghp_[REDACTED]");
        assert_eq!(redact("Bearer abcdefghijkl12"), "Bearer [REDACTED]");
        assert_eq!(redact("mail a.b@example.com"), "mail [EMAIL_REDACTED]");
        assert_eq!(redact("API_KEY=xyz rest"), "API_KEY=[REDACTED] rest");
        assert_eq!(
            redact(r#"{"MY_TOKEN":"a\"b","x":1}"#),
            r#"{"MY_TOKEN":"[REDACTED]","x":1}"#
        );
        assert_eq!(redact("/tmp/plain/path"), "/tmp/plain/path");
        // Provider token shapes.
        assert_eq!(
            redact("token ghp_abcdef1234567890abcdef end"),
            "token ghp_[REDACTED] end"
        );
        assert_eq!(redact("sk-proj-1234567890abcdefghij"), "sk_[REDACTED]");
        assert_eq!(redact("xoxb-12345678901234567890"), "xoxb_[REDACTED]");
        assert_eq!(
            redact("github_pat_11ABCDEFG0123456789abcdef"),
            "github_pat_[REDACTED]"
        );
        // Case-insensitive bearer forms.
        assert_eq!(
            redact("Authorization: Bearer abcdef1234567890"),
            "Authorization: Bearer [REDACTED]"
        );
        assert_eq!(redact("bearer abcdef1234567890"), "bearer [REDACTED]");
        // AWS key id + secret assignment.
        assert_eq!(
            redact("key AKIAIOSFODNN7EXAMPLE here"),
            "key [AWS_KEY_REDACTED] here"
        );
        assert_eq!(
            redact("aws_secret_access_key=0123456789012345678901234567890123456789"),
            "aws_secret_access_key=[REDACTED]"
        );
        // JSON credential fields: string and scalar values.
        assert_eq!(
            redact(r#"{"TELEGRAM_BOT_TOKEN":"123:abc","x":1}"#),
            r#"{"TELEGRAM_BOT_TOKEN":"[REDACTED]","x":1}"#
        );
        assert_eq!(
            redact(r#"{"API_KEY": 12345}"#),
            r#"{"API_KEY": "[REDACTED]"}"#
        );
        // `\b` is ASCII-only, so a boundary still fires next to a non-ASCII
        // word character (matches JS).
        assert_eq!(
            redact("エラーGITHUB_TOKEN=abc ok"),
            "エラーGITHUB_TOKEN=[REDACTED] ok"
        );
        assert_eq!(redact("ñAKIAIOSFODNN7EXAMPLE x"), "ñ[AWS_KEY_REDACTED] x");
        assert_eq!(redact("\u{0301}TOKEN=abc"), "\u{0301}TOKEN=[REDACTED]");
        // JS `\s` in the redaction rules: U+FEFF is whitespace, U+0085 is not.
        assert_eq!(
            redact("secret_key=abc\u{FEFF}def"),
            "secret_key=[REDACTED]\u{FEFF}def"
        );
        assert_eq!(redact("TOKEN=abg\u{0085}def"), "TOKEN=[REDACTED]");
        assert_eq!(redact("bearer\u{FEFF}abcdefghijkl"), "bearer [REDACTED]");
        assert_eq!(redact("API_KEY\u{0085}=abc"), "API_KEY\u{0085}=abc");
    }
}

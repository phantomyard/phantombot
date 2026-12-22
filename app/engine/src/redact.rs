//! Secret redaction for anything that lands in a log line or the task_runs
//! audit table (src/lib/redact.ts, R7).
//!
//! This is a defence-in-depth net, NOT a guarantee — its job is to stop the
//! obvious, high-frequency leaks (a token echoed into command output, an env
//! var dumped into an error message) from being written verbatim to disk.
//! Patterns are intentionally broad and may over-redact; that is the correct
//! trade-off for a log redactor.

use std::sync::LazyLock;

use regex::Regex;

static PROVIDER_TOKENS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(ghp|github_pat|sk|xox[baprs])[-_][-A-Za-z0-9_]{16,}\b")
        .expect("provider tokens")
});

static BEARER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(bearer)\s+[A-Za-z0-9._~+/=-]{12,}").expect("bearer"));

static AWS_KEY_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:A3T[A-Z0-9]|AKIA|ASIA|AGPA|AIDA|AROA|AIPA|ANPA|ANVA)[A-Z0-9]{16}\b")
        .expect("aws key id")
});

static AWS_SECRET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(aws_secret_access_key|aws_secret)\s*[:=]\s*([A-Za-z0-9/+=]{40})")
        .expect("aws secret")
});

static EMAIL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b[A-Z0-9._%+-]+@[A-Z0-9.-]+\.[A-Z]{2,}\b").expect("email"));

static NAME_VALUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)\b([A-Z0-9_]*(?:TOKEN|SECRET|PASSWORD|API_KEY|WEBHOOK|KEY)[A-Z0-9_]*)\s*=\s*([^\s"'`]+)"#,
    )
    .expect("name value")
});

static JSON_FIELD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)("[A-Z0-9_]*(?:TOKEN|SECRET|PASSWORD|API_KEY|WEBHOOK|KEY)[A-Z0-9_]*"\s*:\s*)(?:"(?:[^"\\]|\\.)*"|-?\d[\d.eE+-]*|true|false|null)"#,
    )
    .expect("json field")
});

/// `redactForLog(text)` from `src/lib/redact.ts`.
pub fn redact_for_log(text: &str) -> String {
    let s = PROVIDER_TOKENS.replace_all(text, "${1}_[REDACTED]");
    let s = BEARER.replace_all(&s, "${1} [REDACTED]");
    let s = AWS_KEY_ID.replace_all(&s, "[AWS_KEY_REDACTED]");
    let s = AWS_SECRET.replace_all(&s, "${1}=[REDACTED]");
    let s = EMAIL.replace_all(&s, "[EMAIL_REDACTED]");
    let s = NAME_VALUE.replace_all(&s, "${1}=[REDACTED]");
    let s = JSON_FIELD.replace_all(&s, r#"${1}"[REDACTED]""#);
    s.into_owned()
}

#[cfg(test)]
mod tests {
    use super::redact_for_log;

    #[test]
    fn redacts_provider_tokens() {
        assert_eq!(
            redact_for_log("token ghp_abcdef1234567890abcdef end"),
            "token ghp_[REDACTED] end"
        );
        assert_eq!(
            redact_for_log("sk-proj-1234567890abcdefghij"),
            "sk_[REDACTED]"
        );
        assert_eq!(
            redact_for_log("xoxb-12345678901234567890"),
            "xoxb_[REDACTED]"
        );
        assert_eq!(
            redact_for_log("github_pat_11ABCDEFG0123456789abcdef"),
            "github_pat_[REDACTED]"
        );
    }

    #[test]
    fn redacts_bearer_tokens_case_insensitively() {
        assert_eq!(
            redact_for_log("Authorization: Bearer abcdef1234567890"),
            "Authorization: Bearer [REDACTED]"
        );
        assert_eq!(
            redact_for_log("bearer abcdef1234567890"),
            "bearer [REDACTED]"
        );
    }

    #[test]
    fn redacts_aws_keys_and_secrets() {
        assert_eq!(
            redact_for_log("key AKIAIOSFODNN7EXAMPLE here"),
            "key [AWS_KEY_REDACTED] here"
        );
        assert_eq!(
            redact_for_log("aws_secret_access_key=0123456789012345678901234567890123456789"),
            "aws_secret_access_key=[REDACTED]"
        );
    }

    #[test]
    fn redacts_emails() {
        assert_eq!(
            redact_for_log("mail andrew@hodges.nl now"),
            "mail [EMAIL_REDACTED] now"
        );
    }

    #[test]
    fn redacts_credential_looking_name_value_pairs() {
        assert_eq!(
            redact_for_log("GITHUB_TOKEN=supersecret123 ok"),
            "GITHUB_TOKEN=[REDACTED] ok"
        );
    }

    #[test]
    fn redacts_quoted_json_credential_fields() {
        assert_eq!(
            redact_for_log(r#"{"TELEGRAM_BOT_TOKEN":"123:abc","x":1}"#),
            r#"{"TELEGRAM_BOT_TOKEN":"[REDACTED]","x":1}"#
        );
        assert_eq!(
            redact_for_log(r#"{"API_KEY": 12345}"#),
            r#"{"API_KEY": "[REDACTED]"}"#
        );
    }

    #[test]
    fn leaves_plain_text_alone() {
        assert_eq!(
            redact_for_log("no secrets here at all"),
            "no secrets here at all"
        );
    }
}

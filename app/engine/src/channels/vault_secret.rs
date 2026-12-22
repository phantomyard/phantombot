//! PhantomChat vault-secret intake (`src/channels/phantomchat/vaultSecret.ts`).
//!
//! A secret pasted into a normal chat message becomes a turn: it lands in the
//! `turns` table, the search index, the durable-fact pool and the harness
//! payload file. This module is the path that skips all of that: the app's
//! `{type: "vault-secret", content}` envelope and the typed `/secret NAME value`
//! command both become a request the server stores in the persona vault, and
//! the next turns only ever see [`secret_note_turns`] — the name, never the
//! value.
//!
//! Ported here in full: the two parsers, the two refusals and the note turns.
//! [`store_vault_secret`] is the write half, over a [`SecretVault`] seam so the
//! channel layer binds it to the real vault (and tests bind it to a fake); the
//! TypeScript `openPersonaVault` call that would CREATE a missing vault and
//! identity is not reproduced here — a caller that cannot open an existing
//! vault goes back to TypeScript.

use crate::vault::resolve::{is_config_owned_mirror, is_routing_name};
use serde_json::Value;

/// The app envelope type for a secret.
pub const SECRET_ENVELOPE_TYPE: &str = "vault-secret";
/// Longest value accepted (UTF-16 units). A token or a key fits easily.
pub const SECRET_MAX_VALUE_CHARS: usize = 16_384;

/// The usage line the phantom sends back.
pub const SECRET_USAGE: &str = "Not saved. Send it as: /secret NAME value. NAME is letters, digits and underscores. The value is stored only in the encrypted vault.";

/// The refusal for a secret that arrived in a group.
pub const SECRET_GROUP_REFUSAL: &str = "Not saved. You sent a secret in a group, so every member received it. Replace (rotate) that secret, then send the new one to me in a direct chat.";

/// The refusal for a sender who may not write the vault.
pub const SECRET_NOT_OWNER: &str =
    "Not saved. Only the owner of this phantom can write to its vault.";

/// `PROCESS_ENV_NAMES`: names that change how a process starts or finds its
/// tools. The vault injects every entry into the harness environment, so a
/// chat message must not be able to set one of these.
const PROCESS_ENV_NAMES: [&str; 43] = [
    "PATH",
    "HOME",
    "SHELL",
    "USER",
    "LOGNAME",
    "PWD",
    "TMPDIR",
    "TMP",
    "TEMP",
    "NODE_OPTIONS",
    "NODE_PATH",
    "BUN_INSTALL",
    "BUN_OPTIONS",
    "PYTHONPATH",
    "PYTHONSTARTUP",
    "PERL5LIB",
    "RUBYOPT",
    "BASH_ENV",
    "ENV",
    "IFS",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_RUNTIME_DIR",
    "PYTHONHOME",
    "PROMPT_COMMAND",
    "EDITOR",
    "VISUAL",
    "PAGER",
    "BROWSER",
    // Where traffic goes and which certificates it trusts.
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "NODE_EXTRA_CA_CERTS",
    "NODE_TLS_REJECT_UNAUTHORIZED",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    // Where the harness CLIs send the model traffic and keep their logins.
    "ANTHROPIC_BASE_URL",
    "OPENAI_BASE_URL",
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
];

const PROCESS_ENV_PREFIXES: [&str; 6] =
    ["LD_", "DYLD_", "GIT_", "SSH_", "PHANTOMBOT_", "NPM_CONFIG_"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaultSecretProblem {
    Usage,
    Group,
}

/// A parsed secret request. `value` is absent when the request is unusable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultSecretRequest {
    pub name: String,
    pub value: Option<String>,
    pub problem: Option<VaultSecretProblem>,
}

impl VaultSecretRequest {
    fn usage(name: &str) -> Self {
        VaultSecretRequest {
            name: name.to_string(),
            value: None,
            problem: Some(VaultSecretProblem::Usage),
        }
    }

    fn ok(name: &str, value: &str) -> Self {
        VaultSecretRequest {
            name: name.to_string(),
            value: Some(value.to_string()),
            problem: None,
        }
    }
}

/// ECMAScript `\s` (the `js::trim` set): Rust's `is_whitespace` also strips
/// U+0085, which JS does not, and JS strips U+FEFF, which Rust does not.
fn is_js_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{FEFF}'
}

fn trim_js(s: &str) -> &str {
    s.trim_matches(is_js_space)
}

fn trim_start_js(s: &str) -> &str {
    s.trim_start_matches(is_js_space)
}

fn is_env_var_name(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// `^\/secret(?:@[^\s]+)?(?=\s|$)` case-insensitively: the byte length of the
/// matched head, or `None` when the text is not a secret command.
fn command_head_len(body: &str) -> Option<usize> {
    let prefix = body.get(..7)?;
    if !prefix.eq_ignore_ascii_case("/secret") {
        return None;
    }
    let rest = &body[7..];
    let mut it = rest.chars();
    match it.next() {
        // End of input, or a space: the lookahead holds and there is no @.
        None => Some(7),
        Some(c) if is_js_space(c) => Some(7),
        Some('@') => {
            // `@[^\s]+` is greedy: it takes every following non-space char.
            let mut len = 7 + 1;
            let mut taken = 0usize;
            for c in it {
                if is_js_space(c) {
                    break;
                }
                len += c.len_utf8();
                taken += 1;
            }
            // `@` with nothing after it cannot match the optional group, and
            // then the lookahead sees `@` — not a space, not the end.
            if taken == 0 {
                return None;
            }
            Some(len)
        }
        Some(_) => None,
    }
}

/// `^(\S+)`: the first run of non-space chars of a string, and the rest.
fn split_word(s: &str) -> Option<(&str, &str)> {
    if s.is_empty() {
        return None;
    }
    match s.find(is_js_space) {
        Some(i) => Some((&s[..i], &s[i..])),
        None => Some((s, "")),
    }
}

/// Parse a typed `/secret NAME value` line. `None` when the text is not a
/// secret command at all (so it stays an ordinary message), and a `Usage`
/// problem when it is one but has no name or no value.
pub fn parse_secret_command(text: &str) -> Option<VaultSecretRequest> {
    let body = trim_start_js(text);
    let head_len = command_head_len(body)?;
    let rest = trim_start_js(&body[head_len..]);
    let Some((name, tail)) = split_word(rest) else {
        return Some(VaultSecretRequest::usage(""));
    };
    let value = trim_js(tail);
    if value.is_empty() {
        return Some(VaultSecretRequest::usage(name));
    }
    Some(VaultSecretRequest::ok(name, value))
}

/// Parse the app envelope's `content`: a JSON string `{name, value}`. Anything
/// else is a `Usage` problem — never `None`: the envelope type alone says the
/// sender meant a secret, so it must never fall through to a turn.
pub fn parse_secret_envelope(content: &Value) -> VaultSecretRequest {
    let parsed = match content {
        Value::String(s) => match serde_json::from_str::<Value>(s) {
            Ok(v) => v,
            Err(_) => return VaultSecretRequest::usage(""),
        },
        other => other.clone(),
    };
    let Value::Object(obj) = &parsed else {
        return VaultSecretRequest::usage("");
    };
    let n = obj
        .get("name")
        .and_then(Value::as_str)
        .map(trim_js)
        .unwrap_or("");
    let v = obj
        .get("value")
        .and_then(Value::as_str)
        .map(trim_js)
        .unwrap_or("");
    if n.is_empty() || v.is_empty() {
        return VaultSecretRequest::usage(n);
    }
    VaultSecretRequest::ok(n, v)
}

/// Why `name` cannot be stored, or `None` when it can. User-facing text.
pub fn secret_name_refusal(name: &str) -> Option<String> {
    if !is_env_var_name(name) || name.encode_utf16().count() > 128 {
        return Some(
            "The name must be letters, digits and underscores, and must not start with a digit."
                .to_string(),
        );
    }
    // The name is ASCII here, so uppercase folding is ASCII too.
    let upper = name.to_ascii_uppercase();
    if PROCESS_ENV_NAMES.contains(&upper.as_str())
        || PROCESS_ENV_PREFIXES.iter().any(|p| upper.starts_with(p))
    {
        return Some(format!(
            "{name} controls how programs start, so it cannot come from a chat message."
        ));
    }
    if is_config_owned_mirror(name) {
        return Some(format!("{name} is a setting in config.toml, not a secret."));
    }
    if is_routing_name(name) {
        return Some(format!(
            "{name} routes a process to a phantom, so the vault is never read for it."
        ));
    }
    None
}

/// Why `value` cannot be stored, or `None` when it can. A NUL cannot live in a
/// process environment: one in the vault would make every harness spawn of
/// this persona fail.
pub fn secret_value_refusal(value: &str) -> Option<String> {
    if value.encode_utf16().count() > SECRET_MAX_VALUE_CHARS {
        return Some(format!(
            "The value is longer than {SECRET_MAX_VALUE_CHARS} characters."
        ));
    }
    if value.contains('\0') {
        return Some("The value contains a NUL character.".to_string());
    }
    None
}

/// What the next turns see about a stored secret. Never carries the value.
pub fn secret_note_turns(name: &str, replaced: bool) -> (String, String) {
    let user = format!("[secret {name} sent to the vault; the value is not in the chat]");
    let assistant = if replaced {
        format!("Saved {name} in the vault. It replaced the old value.")
    } else {
        format!("Saved {name} in the vault.")
    };
    (user, assistant)
}

/// The vault operations `store_vault_secret` needs. The channel layer binds
/// this to the persona's real vault; tests bind it to a fake.
pub trait SecretVault {
    fn list(&self) -> Result<Vec<String>, String>;
    fn set(&mut self, name: &str, value: &str) -> Result<(), String>;
    fn get(&self, name: &str) -> Result<Option<String>, String>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreVaultSecretResult {
    pub ok: bool,
    /// The name already had a value, which this write replaced.
    pub replaced: Option<bool>,
    /// Error message without the value.
    pub error: Option<String>,
}

/// Write `name`=`value` to the persona vault and read it back. Never puts the
/// value in an error message.
pub fn store_vault_secret<V: SecretVault>(
    vault: &mut V,
    name: &str,
    value: &str,
) -> StoreVaultSecretResult {
    let mut write = || -> Result<bool, String> {
        let replaced = vault.list()?.iter().any(|n| n == name);
        vault.set(name, value)?;
        if vault.get(name)?.as_deref() != Some(value) {
            return Err("read-back mismatch".to_string());
        }
        Ok(replaced)
    };
    match write() {
        Ok(replaced) => StoreVaultSecretResult {
            ok: true,
            replaced: Some(replaced),
            error: None,
        },
        Err(e) => StoreVaultSecretResult {
            ok: false,
            replaced: None,
            // `msg.split(value).join("[value]")`
            error: Some(e.replace(value, "[value]")),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_typed_command() {
        let r = parse_secret_command("/secret GITHUB_TOKEN ghp_abc123").unwrap();
        assert_eq!(r.name, "GITHUB_TOKEN");
        assert_eq!(r.value.as_deref(), Some("ghp_abc123"));
        assert_eq!(r.problem, None);

        // Leading space, multi-line value, `/secret@persona`, case-insensitive.
        let r = parse_secret_command("  /SECRET@robbie  API_KEY  line1\nline2  ").unwrap();
        assert_eq!(r.name, "API_KEY");
        assert_eq!(r.value.as_deref(), Some("line1\nline2"));

        // A `/secret` with no value, and one with only a name.
        let r = parse_secret_command("/secret").unwrap();
        assert_eq!(r.name, "");
        assert_eq!(r.problem, Some(VaultSecretProblem::Usage));
        let r = parse_secret_command("/secret NAME").unwrap();
        assert_eq!(r.name, "NAME");
        assert_eq!(r.problem, Some(VaultSecretProblem::Usage));
    }

    #[test]
    fn non_commands_stay_ordinary_messages() {
        assert!(parse_secret_command("hello").is_none());
        assert!(parse_secret_command("/secrets NAME value").is_none());
        assert!(parse_secret_command("/secret@ NAME v").is_none());
        assert!(parse_secret_command("/secret@").is_none());
        // `/secret@a@b` is a valid handle (any non-space run).
        let r = parse_secret_command("/secret@a@b N v").unwrap();
        assert_eq!((r.name.as_str(), r.value.as_deref()), ("N", Some("v")));
    }

    #[test]
    fn unicode_spaces_follow_js() {
        // U+0085 is NOT JS whitespace, U+FEFF (BOM) IS.
        let r = parse_secret_command("/secret\u{85}NAME v");
        // `\u{85}` is not a JS space, so it is part of the handle: `/secret\u{85}NAME`
        assert!(r.is_none());
        let r = parse_secret_command("\u{FEFF}/secret NAME v").unwrap();
        assert_eq!((r.name.as_str(), r.value.as_deref()), ("NAME", Some("v")));
        let r = parse_secret_command("/secret NAME\u{2003}v").unwrap();
        assert_eq!(r.value.as_deref(), Some("v"));
    }

    #[test]
    fn parses_the_app_envelope() {
        let q = |s: &str| Value::String(s.to_string());
        let r = parse_secret_envelope(&q("{\"name\":\" NAME \",\"value\":\" v \"}"));
        assert_eq!(r.name, "NAME");
        assert_eq!(r.value.as_deref(), Some("v"));

        // The object itself (not a string) is accepted.
        let r = parse_secret_envelope(&serde_json::json!({"name": "A", "value": "1"}));
        assert_eq!(r.value.as_deref(), Some("1"));

        // Bad JSON, scalars, missing or empty parts: always a Usage problem.
        for bad in [
            q("{oops"),
            q("[]"),
            q("\"text\""),
            q("123"),
            q("{\"name\":\"A\"}"),
            q("{\"name\":\" \",\"value\":\"v\"}"),
            Value::Null,
            Value::Number(1.into()),
        ] {
            let r = parse_secret_envelope(&bad);
            assert_eq!(r.problem, Some(VaultSecretProblem::Usage), "{bad:?}");
        }
        // Non-string name/value are ignored (name falls back to "").
        let r = parse_secret_envelope(&serde_json::json!({"name": 1, "value": "v"}));
        assert_eq!(r.name, "");
        assert_eq!(r.problem, Some(VaultSecretProblem::Usage));
    }

    #[test]
    fn refuses_bad_names() {
        assert_eq!(secret_name_refusal("GITHUB_TOKEN"), None);
        assert_eq!(secret_name_refusal("_private1"), None);
        assert!(secret_name_refusal("1ABC")
            .unwrap()
            .starts_with("The name must be"));
        assert!(secret_name_refusal("has-dash")
            .unwrap()
            .starts_with("The name must be"));
        assert!(secret_name_refusal("has space")
            .unwrap()
            .starts_with("The name must be"));
        assert!(secret_name_refusal("")
            .unwrap()
            .starts_with("The name must be"));
        // 129 chars is too long, 128 is fine.
        let long_ok = format!("A{}", "B".repeat(127));
        assert_eq!(secret_name_refusal(&long_ok), None);
        let long_no = format!("A{}", "B".repeat(128));
        assert!(secret_name_refusal(&long_no)
            .unwrap()
            .starts_with("The name must be"));

        assert_eq!(
            secret_name_refusal("path").unwrap(),
            "path controls how programs start, so it cannot come from a chat message."
        );
        assert_eq!(
            secret_name_refusal("GIT_ASKPASS").unwrap(),
            "GIT_ASKPASS controls how programs start, so it cannot come from a chat message."
        );
        assert_eq!(
            secret_name_refusal("LD_PRELOAD").unwrap(),
            "LD_PRELOAD controls how programs start, so it cannot come from a chat message."
        );
        // The PHANTOMBOT_ prefix is checked before the mirror and routing
        // lists — the same order as the TS function, so those two branches
        // stay unreachable for a PHANTOMBOT_* name.
        assert_eq!(
            secret_name_refusal("PHANTOMBOT_PRIMARY_MODEL").unwrap(),
            "PHANTOMBOT_PRIMARY_MODEL controls how programs start, so it cannot come from a chat message."
        );
        assert_eq!(
            secret_name_refusal("PHANTOMBOT_PERSONA").unwrap(),
            "PHANTOMBOT_PERSONA controls how programs start, so it cannot come from a chat message."
        );
        assert_eq!(
            secret_name_refusal("NPM_CONFIG_REGISTRY").unwrap(),
            "NPM_CONFIG_REGISTRY controls how programs start, so it cannot come from a chat message."
        );
        // The name is echoed as typed; the match itself is case-insensitive.
        assert_eq!(
            secret_name_refusal("codex_home").unwrap(),
            "codex_home controls how programs start, so it cannot come from a chat message."
        );
    }

    #[test]
    fn refuses_bad_values() {
        assert_eq!(secret_value_refusal("ghp_abc"), None);
        assert_eq!(
            secret_value_refusal("a\u{0}b").unwrap(),
            "The value contains a NUL character."
        );
        // The cap counts UTF-16 units, like JS `value.length`.
        let at_cap = "x".repeat(SECRET_MAX_VALUE_CHARS);
        assert_eq!(secret_value_refusal(&at_cap), None);
        let over = "x".repeat(SECRET_MAX_VALUE_CHARS + 1);
        assert_eq!(
            secret_value_refusal(&over).unwrap(),
            "The value is longer than 16384 characters."
        );
        // 8,192 astral chars = 16,384 UTF-16 units -> still fits.
        let astral = "\u{1F600}".repeat(8192);
        assert_eq!(astral.encode_utf16().count(), SECRET_MAX_VALUE_CHARS);
        assert_eq!(secret_value_refusal(&astral), None);
        let astral_over = "\u{1F600}".repeat(8193);
        assert!(secret_value_refusal(&astral_over).is_some());
    }

    #[test]
    fn note_turns_carry_no_value() {
        assert_eq!(
            secret_note_turns("API_KEY", false),
            (
                "[secret API_KEY sent to the vault; the value is not in the chat]".to_string(),
                "Saved API_KEY in the vault.".to_string()
            )
        );
        assert_eq!(
            secret_note_turns("API_KEY", true).1,
            "Saved API_KEY in the vault. It replaced the old value."
        );
    }

    struct FakeVault {
        rows: Vec<(String, String)>,
        fail_set: Option<String>,
        eat_value: bool,
    }

    impl SecretVault for FakeVault {
        fn list(&self) -> Result<Vec<String>, String> {
            Ok(self.rows.iter().map(|(n, _)| n.clone()).collect())
        }
        fn set(&mut self, name: &str, value: &str) -> Result<(), String> {
            if let Some(e) = &self.fail_set {
                return Err(e.clone());
            }
            let stored = if self.eat_value { "" } else { value };
            self.rows.retain(|(n, _)| n != name);
            self.rows.push((name.to_string(), stored.to_string()));
            Ok(())
        }
        fn get(&self, name: &str) -> Result<Option<String>, String> {
            Ok(self
                .rows
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.clone()))
        }
    }

    #[test]
    fn stores_and_reports_whether_it_replaced() {
        let mut vault = FakeVault {
            rows: vec![],
            fail_set: None,
            eat_value: false,
        };
        let r = store_vault_secret(&mut vault, "API_KEY", "v1");
        assert_eq!(
            r,
            StoreVaultSecretResult {
                ok: true,
                replaced: Some(false),
                error: None
            }
        );
        let r = store_vault_secret(&mut vault, "API_KEY", "v2");
        assert_eq!(r.replaced, Some(true));
        assert_eq!(vault.get("API_KEY").unwrap().as_deref(), Some("v2"));
    }

    #[test]
    fn a_read_back_mismatch_is_a_failure() {
        let mut vault = FakeVault {
            rows: vec![],
            fail_set: None,
            eat_value: true,
        };
        let r = store_vault_secret(&mut vault, "API_KEY", "v1");
        assert!(!r.ok);
        assert_eq!(r.error.as_deref(), Some("read-back mismatch"));
        assert_eq!(r.replaced, None);
    }

    #[test]
    fn the_value_never_appears_in_an_error() {
        let mut vault = FakeVault {
            rows: vec![],
            fail_set: Some("cannot write s3cr3t twice: s3cr3t".to_string()),
            eat_value: false,
        };
        let r = store_vault_secret(&mut vault, "API_KEY", "s3cr3t");
        assert!(!r.ok);
        assert_eq!(
            r.error.as_deref(),
            Some("cannot write [value] twice: [value]")
        );
    }
}

//! The owner-authored security policy (src/security/policy.ts, R4).
//!
//! GHSA-w7w8: with no policy file, untrusted turns run sandboxed (network +
//! the persona's vault, no host files). `enabled: false` is the owner's
//! explicit opt-out. The policy is validated eagerly on read so a malformed
//! file can never downgrade the boundary to "no restrictions".

use regex::Regex;
use serde_json::{Map, Value};
use std::path::Path;
use std::sync::OnceLock;

pub const SECURITY_POLICY_FILE: &str = "security-policy.json";

/// One grant inside a [`SecurityPolicy`].
#[derive(Debug, Clone, PartialEq)]
pub enum NetworkGrant {
    NpmRegistry {
        id: String,
        expires_at: i64,
    },
    GithubTeamReview {
        id: String,
        repository: String,
        reviewer_login: String,
        requester_logins: Vec<String>,
        expires_at: i64,
    },
    GithubReview {
        id: String,
        repository: String,
        pull_request: i64,
        expires_at: i64,
    },
    Http {
        id: String,
        url: String,
        method: String,
        credential: Option<String>,
        expires_at: i64,
    },
    Mcp {
        id: String,
        server: String,
        tool: String,
        arguments: Map<String, Value>,
        expires_at: i64,
    },
}

impl NetworkGrant {
    pub fn id(&self) -> &str {
        match self {
            NetworkGrant::NpmRegistry { id, .. }
            | NetworkGrant::GithubTeamReview { id, .. }
            | NetworkGrant::GithubReview { id, .. }
            | NetworkGrant::Http { id, .. }
            | NetworkGrant::Mcp { id, .. } => id,
        }
    }

    pub fn expires_at(&self) -> i64 {
        match self {
            NetworkGrant::NpmRegistry { expires_at, .. }
            | NetworkGrant::GithubTeamReview { expires_at, .. }
            | NetworkGrant::GithubReview { expires_at, .. }
            | NetworkGrant::Http { expires_at, .. }
            | NetworkGrant::Mcp { expires_at, .. } => *expires_at,
        }
    }
}

/// Owner-authored authority. Never built from model text.
#[derive(Debug, Clone, PartialEq)]
pub struct SecurityPolicy {
    pub version: u32,
    pub enabled: bool,
    pub grants: Vec<NetworkGrant>,
}

/// `defaultSecurityPolicy`: sandboxed untrusted turns unless the owner opts
/// out in a policy file.
pub fn default_security_policy() -> SecurityPolicy {
    SecurityPolicy {
        version: 1,
        enabled: true,
        grants: Vec::new(),
    }
}

fn re_id() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-zA-Z0-9_-]{1,80}$").unwrap())
}

fn re_repo() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[a-zA-Z0-9][a-zA-Z0-9_.-]*/[a-zA-Z0-9][a-zA-Z0-9_.-]*$").unwrap()
    })
}

fn re_login() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-zA-Z0-9-]+$").unwrap())
}

fn re_credential() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Z][A-Z0-9_]*$").unwrap())
}

const HTTP_METHODS: [&str; 5] = ["GET", "POST", "PUT", "PATCH", "DELETE"];

/// `Number.isSafeInteger` on a JSON value.
fn safe_int(v: &Value) -> Option<i64> {
    const MAX_SAFE: i64 = 9_007_199_254_740_991;
    let n = v.as_i64()?;
    (n.abs() <= MAX_SAFE).then_some(n)
}

/// The pieces of a URL `new URL()` would accept that the policy inspects.
struct UrlParts {
    protocol: String,
    has_userinfo: bool,
    has_hash: bool,
}

/// Minimal `new URL(text)` acceptance: an absolute URL with a scheme, no
/// whitespace/control characters, and a usable authority for `https:`. The
/// policy only reads protocol/userinfo/hash, so nothing else is preserved.
fn parse_url(text: &str) -> Option<UrlParts> {
    if text.is_empty() || text.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let idx = text.find(':')?;
    let scheme = &text[..idx];
    if scheme.is_empty()
        || !scheme
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
        || !scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '-' || c == '.')
    {
        return None;
    }
    let protocol = format!("{}:", scheme.to_ascii_lowercase());
    let rest = &text[idx + 1..];
    let has_hash = rest.contains('#');
    // https: is special in WHATWG URL — it requires an authority.
    if !rest.starts_with("//") {
        return None;
    }
    let after = &rest[2..];
    let authority_end = after.find(['/', '?', '#']).unwrap_or(after.len());
    let authority = &after[..authority_end];
    if authority.is_empty() {
        return None;
    }
    let has_userinfo = authority.contains('@');
    // Host must be non-empty after any userinfo.
    let host_part = authority.rsplit('@').next().unwrap_or("");
    let host = host_part.split(':').next().unwrap_or("");
    if host.is_empty() {
        return None;
    }
    Some(UrlParts {
        protocol,
        has_userinfo,
        has_hash,
    })
}

/// `validatePolicy`: reject anything malformed; a valid policy is returned as
/// a fresh owned value (never a borrowed view of the caller's JSON).
/// Errors carry TypeScript's exact messages.
pub fn validate_policy(value: &Value) -> Result<SecurityPolicy, String> {
    let invalid_policy = || "invalid security policy".to_string();
    let Some(p) = value.as_object() else {
        return Err(invalid_policy());
    };
    let version = p.get("version").and_then(Value::as_u64);
    let enabled = p.get("enabled").and_then(Value::as_bool);
    let grants = p.get("grants").and_then(Value::as_array);
    let (Some(1), Some(enabled), Some(grants)) = (version, enabled, grants) else {
        return Err(invalid_policy());
    };

    let mut ids: Vec<String> = Vec::new();
    let mut out: Vec<NetworkGrant> = Vec::with_capacity(grants.len());
    for g in grants {
        let Some(g) = g.as_object() else {
            return Err("invalid or duplicate grant".into());
        };
        let Some(id) = g.get("id").and_then(Value::as_str) else {
            return Err("invalid or duplicate grant".into());
        };
        let expires_at = g.get("expiresAt").and_then(safe_int);
        if !re_id().is_match(id) || ids.iter().any(|x| x == id) || expires_at.is_none_or(|e| e <= 0)
        {
            return Err("invalid or duplicate grant".into());
        }
        let expires_at = expires_at.unwrap();
        ids.push(id.to_string());

        let kind = g.get("kind").and_then(Value::as_str);
        match kind {
            Some("npm-registry") => out.push(NetworkGrant::NpmRegistry {
                id: id.to_string(),
                expires_at,
            }),
            Some("github-team-review") => {
                let repository = g.get("repository").and_then(Value::as_str);
                let reviewer_login = g.get("reviewerLogin").and_then(Value::as_str);
                let requester_logins = g.get("requesterLogins").and_then(Value::as_array);
                let ok = match (repository, reviewer_login, requester_logins) {
                    (Some(repo), Some(reviewer), Some(reqs)) => {
                        re_repo().is_match(repo)
                            && re_login().is_match(reviewer)
                            && !reqs.is_empty()
                            && reqs
                                .iter()
                                .all(|s| s.as_str().is_some_and(|s| re_login().is_match(s)))
                    }
                    _ => false,
                };
                if !ok {
                    return Err("invalid team review grant".into());
                }
                out.push(NetworkGrant::GithubTeamReview {
                    id: id.to_string(),
                    repository: repository.unwrap().to_string(),
                    reviewer_login: reviewer_login.unwrap().to_string(),
                    requester_logins: requester_logins
                        .unwrap()
                        .iter()
                        .map(|s| s.as_str().unwrap().to_string())
                        .collect(),
                    expires_at,
                });
            }
            Some("github-review") => {
                let repository = g.get("repository").and_then(Value::as_str);
                let pull_request = g.get("pullRequest").and_then(safe_int);
                let ok = matches!(repository, Some(repo) if re_repo().is_match(repo))
                    && pull_request.is_some_and(|pr| pr >= 1);
                if !ok {
                    return Err("invalid GitHub grant".into());
                }
                out.push(NetworkGrant::GithubReview {
                    id: id.to_string(),
                    repository: repository.unwrap().to_string(),
                    pull_request: pull_request.unwrap(),
                    expires_at,
                });
            }
            Some("http") => {
                let url = g.get("url").and_then(Value::as_str);
                let method = g.get("method").and_then(Value::as_str);
                let credential = g.get("credential");
                let url_ok = match url.and_then(parse_url) {
                    Some(u) => u.protocol == "https:" && !u.has_userinfo && !u.has_hash,
                    None => false,
                };
                let credential_ok = match credential {
                    None => true,
                    Some(Value::String(s)) => re_credential().is_match(s),
                    Some(_) => false,
                };
                let ok =
                    url_ok && method.is_some_and(|m| HTTP_METHODS.contains(&m)) && credential_ok;
                if !ok {
                    return Err("invalid HTTP grant".into());
                }
                out.push(NetworkGrant::Http {
                    id: id.to_string(),
                    url: url.unwrap().to_string(),
                    method: method.unwrap().to_string(),
                    credential: credential.map(|v| v.as_str().unwrap().to_string()),
                    expires_at,
                });
            }
            Some("mcp") => {
                let server = g.get("server").and_then(Value::as_str);
                let tool = g.get("tool").and_then(Value::as_str);
                let arguments = g.get("arguments").and_then(Value::as_object);
                let ok = server.is_some_and(|s| !s.is_empty())
                    && tool.is_some_and(|s| !s.is_empty())
                    && arguments.is_some();
                if !ok {
                    return Err("invalid MCP grant".into());
                }
                out.push(NetworkGrant::Mcp {
                    id: id.to_string(),
                    server: server.unwrap().to_string(),
                    tool: tool.unwrap().to_string(),
                    arguments: arguments.unwrap().clone(),
                    expires_at,
                });
            }
            _ => return Err("unknown grant kind".into()),
        }
    }

    Ok(SecurityPolicy {
        version: 1,
        enabled,
        grants: out,
    })
}

/// `readSecurityPolicy`: a missing file means the sandboxed default; any other
/// error (unreadable file, invalid JSON, invalid policy) is a hard error —
/// never a silent downgrade.
pub fn read_security_policy(persona_dir: &Path) -> Result<SecurityPolicy, String> {
    let path = persona_dir.join(SECURITY_POLICY_FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(default_security_policy()),
        Err(e) => return Err(format!("could not read security policy: {e}")),
    };
    let value: Value =
        serde_json::from_str(&text).map_err(|e| format!("could not parse security policy: {e}"))?;
    validate_policy(&value)
}

/// `sameJson`: deep structural equality (key order irrelevant, arrays ordered).
pub fn same_json(a: &Value, b: &Value) -> bool {
    a == b
}

/// `JSON.stringify(policy)` — the exact shape [`validate_policy`] reads back,
/// so a policy can be re-validated after it has been parsed into Rust types.
impl SecurityPolicy {
    pub fn to_value(&self) -> Value {
        Value::Object(
            [
                ("version".to_string(), Value::from(self.version)),
                ("enabled".to_string(), Value::Bool(self.enabled)),
                (
                    "grants".to_string(),
                    Value::Array(self.grants.iter().map(grant_to_value).collect()),
                ),
            ]
            .into_iter()
            .collect(),
        )
    }
}

pub fn grant_to_value(g: &NetworkGrant) -> Value {
    let mut m = Map::new();
    match g {
        NetworkGrant::NpmRegistry { id, expires_at } => {
            m.insert("id".into(), Value::from(id.as_str()));
            m.insert("kind".into(), Value::from("npm-registry"));
            m.insert("expiresAt".into(), Value::from(*expires_at));
        }
        NetworkGrant::GithubTeamReview {
            id,
            repository,
            reviewer_login,
            requester_logins,
            expires_at,
        } => {
            m.insert("id".into(), Value::from(id.as_str()));
            m.insert("kind".into(), Value::from("github-team-review"));
            m.insert("repository".into(), Value::from(repository.as_str()));
            m.insert("reviewerLogin".into(), Value::from(reviewer_login.as_str()));
            m.insert(
                "requesterLogins".into(),
                Value::Array(
                    requester_logins
                        .iter()
                        .map(|s| Value::from(s.as_str()))
                        .collect(),
                ),
            );
            m.insert("expiresAt".into(), Value::from(*expires_at));
        }
        NetworkGrant::GithubReview {
            id,
            repository,
            pull_request,
            expires_at,
        } => {
            m.insert("id".into(), Value::from(id.as_str()));
            m.insert("kind".into(), Value::from("github-review"));
            m.insert("repository".into(), Value::from(repository.as_str()));
            m.insert("pullRequest".into(), Value::from(*pull_request));
            m.insert("expiresAt".into(), Value::from(*expires_at));
        }
        NetworkGrant::Http {
            id,
            url,
            method,
            credential,
            expires_at,
        } => {
            m.insert("id".into(), Value::from(id.as_str()));
            m.insert("kind".into(), Value::from("http"));
            m.insert("url".into(), Value::from(url.as_str()));
            m.insert("method".into(), Value::from(method.as_str()));
            if let Some(c) = credential {
                m.insert("credential".into(), Value::from(c.as_str()));
            }
            m.insert("expiresAt".into(), Value::from(*expires_at));
        }
        NetworkGrant::Mcp {
            id,
            server,
            tool,
            arguments,
            expires_at,
        } => {
            m.insert("id".into(), Value::from(id.as_str()));
            m.insert("kind".into(), Value::from("mcp"));
            m.insert("server".into(), Value::from(server.as_str()));
            m.insert("tool".into(), Value::from(tool.as_str()));
            m.insert("arguments".into(), Value::Object(arguments.clone()));
            m.insert("expiresAt".into(), Value::from(*expires_at));
        }
    }
    Value::Object(m)
}

/// `publicGrant`: the grant as any caller may see it — the credential NAME is
/// owner policy and stays out of descriptors handed to the sandbox.
pub fn public_grant(g: &NetworkGrant) -> Value {
    let mut v = grant_to_value(g);
    if let Some(m) = v.as_object_mut() {
        m.remove("credential");
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn base() -> Value {
        json!({ "version": 1, "enabled": true, "grants": [] })
    }

    fn with_grant(g: Value) -> Value {
        json!({ "version": 1, "enabled": true, "grants": [g] })
    }

    #[test]
    fn default_policy_is_enabled_version_one_no_grants() {
        assert_eq!(
            validate_policy(&base()).unwrap(),
            SecurityPolicy {
                version: 1,
                enabled: true,
                grants: vec![]
            }
        );
    }

    #[test]
    fn policy_envelope_is_validated() {
        assert!(validate_policy(&json!(null)).is_err());
        assert_eq!(
            validate_policy(&json!([])).unwrap_err(),
            "invalid security policy"
        );
        assert_eq!(
            validate_policy(&json!({ "version": 2, "enabled": true, "grants": [] })).unwrap_err(),
            "invalid security policy"
        );
        assert_eq!(
            validate_policy(&json!({ "version": 1, "enabled": "yes", "grants": [] })).unwrap_err(),
            "invalid security policy"
        );
        assert_eq!(
            validate_policy(&json!({ "version": 1, "enabled": true, "grants": {} })).unwrap_err(),
            "invalid security policy"
        );
        let mut disabled = base();
        disabled["enabled"] = json!(false);
        assert!(!validate_policy(&disabled).unwrap().enabled);
    }

    #[test]
    fn grant_identity_and_expiry() {
        assert_eq!(
            validate_policy(&with_grant(json!({
                "id": "bad id!", "kind": "npm-registry", "expiresAt": 1
            })))
            .unwrap_err(),
            "invalid or duplicate grant"
        );
        assert_eq!(
            validate_policy(&with_grant(json!({
                "id": "g", "kind": "npm-registry", "expiresAt": 0
            })))
            .unwrap_err(),
            "invalid or duplicate grant"
        );
        assert_eq!(
            validate_policy(&with_grant(json!({
                "id": "g", "kind": "npm-registry", "expiresAt": 1.5
            })))
            .unwrap_err(),
            "invalid or duplicate grant"
        );
        // Duplicate id across grants
        let dup = json!({
            "version": 1, "enabled": true,
            "grants": [
                { "id": "g", "kind": "npm-registry", "expiresAt": 1 },
                { "id": "g", "kind": "npm-registry", "expiresAt": 2 }
            ]
        });
        assert_eq!(
            validate_policy(&dup).unwrap_err(),
            "invalid or duplicate grant"
        );
    }

    #[test]
    fn unknown_grant_kind() {
        assert_eq!(
            validate_policy(&with_grant(json!({
                "id": "g", "kind": "carrier-pigeon", "expiresAt": 1
            })))
            .unwrap_err(),
            "unknown grant kind"
        );
    }

    #[test]
    fn github_review_and_team_review_grants() {
        let ok = validate_policy(&with_grant(json!({
            "id": "review", "kind": "github-review",
            "repository": "phantomyard/phantombot", "pullRequest": 866,
            "expiresAt": 100
        })))
        .unwrap();
        assert_eq!(
            ok.grants[0],
            NetworkGrant::GithubReview {
                id: "review".into(),
                repository: "phantomyard/phantombot".into(),
                pull_request: 866,
                expires_at: 100
            }
        );
        for bad in [
            json!({"id": "r", "kind": "github-review", "repository": "../evil", "pullRequest": 1, "expiresAt": 1}),
            json!({"id": "r", "kind": "github-review", "repository": "a/b", "pullRequest": 0, "expiresAt": 1}),
            json!({"id": "r", "kind": "github-review", "repository": "a/b", "expiresAt": 1}),
        ] {
            assert_eq!(
                validate_policy(&with_grant(bad)).unwrap_err(),
                "invalid GitHub grant"
            );
        }

        let ok = validate_policy(&with_grant(json!({
            "id": "team", "kind": "github-team-review",
            "repository": "phantomyard/phantombot",
            "reviewerLogin": "robbie",
            "requesterLogins": ["kai", "lena"],
            "expiresAt": 100
        })))
        .unwrap();
        assert_eq!(
            ok.grants[0],
            NetworkGrant::GithubTeamReview {
                id: "team".into(),
                repository: "phantomyard/phantombot".into(),
                reviewer_login: "robbie".into(),
                requester_logins: vec!["kai".into(), "lena".into()],
                expires_at: 100
            }
        );
        for bad in [
            json!({"id": "t", "kind": "github-team-review", "repository": "a/b", "reviewerLogin": "bad_login", "requesterLogins": ["kai"], "expiresAt": 1}),
            json!({"id": "t", "kind": "github-team-review", "repository": "a/b", "reviewerLogin": "robbie", "requesterLogins": [], "expiresAt": 1}),
            json!({"id": "t", "kind": "github-team-review", "repository": "a/b", "reviewerLogin": "robbie", "requesterLogins": ["ok", 3], "expiresAt": 1}),
        ] {
            assert_eq!(
                validate_policy(&with_grant(bad)).unwrap_err(),
                "invalid team review grant"
            );
        }
    }

    #[test]
    fn http_grant_rules() {
        let ok = validate_policy(&with_grant(json!({
            "id": "h", "kind": "http", "url": "https://api.github.com/repos/x/y",
            "method": "POST", "credential": "GITHUB_TOKEN", "expiresAt": 5
        })))
        .unwrap();
        assert_eq!(
            ok.grants[0],
            NetworkGrant::Http {
                id: "h".into(),
                url: "https://api.github.com/repos/x/y".into(),
                method: "POST".into(),
                credential: Some("GITHUB_TOKEN".into()),
                expires_at: 5
            }
        );
        // No credential is fine
        assert!(validate_policy(&with_grant(json!({
            "id": "h", "kind": "http", "url": "https://example.com/x",
            "method": "GET", "expiresAt": 5
        })))
        .is_ok());
        for bad in [
            json!({"id": "h", "kind": "http", "url": "http://example.com/x", "method": "GET", "expiresAt": 1}),
            json!({"id": "h", "kind": "http", "url": "https://user:pw@example.com/x", "method": "GET", "expiresAt": 1}),
            json!({"id": "h", "kind": "http", "url": "https://example.com/x#frag", "method": "GET", "expiresAt": 1}),
            json!({"id": "h", "kind": "http", "url": "https://example.com/x", "method": "HEAD", "expiresAt": 1}),
            json!({"id": "h", "kind": "http", "url": "https://example.com/x", "method": "GET", "credential": "lower", "expiresAt": 1}),
            json!({"id": "h", "kind": "http", "url": "https://example.com/x", "method": "GET", "credential": null, "expiresAt": 1}),
            json!({"id": "h", "kind": "http", "url": "not a url", "method": "GET", "expiresAt": 1}),
            json!({"id": "h", "kind": "http", "url": "https:///x", "method": "GET", "expiresAt": 1}),
        ] {
            assert_eq!(
                validate_policy(&with_grant(bad)).unwrap_err(),
                "invalid HTTP grant"
            );
        }
    }

    #[test]
    fn mcp_grant_rules() {
        let ok = validate_policy(&with_grant(json!({
            "id": "m", "kind": "mcp", "server": "github", "tool": "get_pr",
            "arguments": { "number": 866 }, "expiresAt": 3
        })))
        .unwrap();
        match &ok.grants[0] {
            NetworkGrant::Mcp {
                server,
                tool,
                arguments,
                ..
            } => {
                assert_eq!(server, "github");
                assert_eq!(tool, "get_pr");
                assert_eq!(arguments["number"], json!(866));
            }
            other => panic!("unexpected grant {other:?}"),
        }
        for bad in [
            json!({"id": "m", "kind": "mcp", "server": "", "tool": "t", "arguments": {}, "expiresAt": 1}),
            json!({"id": "m", "kind": "mcp", "server": "s", "tool": "", "arguments": {}, "expiresAt": 1}),
            json!({"id": "m", "kind": "mcp", "server": "s", "tool": "t", "arguments": [], "expiresAt": 1}),
            json!({"id": "m", "kind": "mcp", "server": "s", "tool": "t", "expiresAt": 1}),
        ] {
            assert_eq!(
                validate_policy(&with_grant(bad)).unwrap_err(),
                "invalid MCP grant"
            );
        }
    }

    #[test]
    fn read_policy_defaults_when_file_missing() {
        let dir = tempfile::tempdir().unwrap();
        let p = read_security_policy(dir.path()).unwrap();
        assert_eq!(p, default_security_policy());
    }

    #[test]
    fn read_policy_rejects_invalid_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(SECURITY_POLICY_FILE), "{ not json").unwrap();
        assert!(read_security_policy(dir.path()).is_err());
        std::fs::write(
            dir.path().join(SECURITY_POLICY_FILE),
            r#"{"version":1,"enabled":false,"grants":[]}"#,
        )
        .unwrap();
        let p = read_security_policy(dir.path()).unwrap();
        assert!(!p.enabled);
    }

    #[test]
    fn same_json_shapes() {
        assert!(same_json(&base(), &base()));
        assert!(!same_json(&base(), &with_grant(json!({}))));
    }
}

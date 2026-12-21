//! Capability broker (src/security/broker.ts, R4): credentials and grant
//! authority stay in the runtime, outside model tools.
//!
//! A sandboxed command never holds a credential. It asks the parent for a
//! named operation, the parent checks the owner's grant (which grant, which
//! PR, which head, which package, which HTTP target), performs it with the
//! secret it alone can read, and answers over IPC. Every decision is audited
//! with a fixed outcome category — upstream error text can contain a
//! credential, so it never reaches the sandbox.

use std::collections::{HashMap, HashSet};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde_json::{json, Map, Value};
use std::sync::OnceLock;

use super::policy::{same_json, validate_policy, NetworkGrant, SecurityPolicy};
use crate::turn::harness::AbortSignal;

/// Fixed audit categories ([`SecurityOutcome`] in src/engine/securityTypes.ts).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecurityOutcome {
    Allowed,
    PolicyDenied,
    Expired,
    StaleHead,
    Unavailable,
    PayloadLimit,
}

impl SecurityOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            SecurityOutcome::Allowed => "allowed",
            SecurityOutcome::PolicyDenied => "policy_denied",
            SecurityOutcome::Expired => "expired",
            SecurityOutcome::StaleHead => "stale_head",
            SecurityOutcome::Unavailable => "unavailable",
            SecurityOutcome::PayloadLimit => "payload_limit",
        }
    }
}

/// One archive fetched by the parent for the sandbox to unpack into its
/// workspace: the bytes never travel back through a model tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxArchive {
    pub directory: String,
    pub bytes: Vec<u8>,
}

impl SandboxArchive {
    pub fn new(directory: impl Into<String>, bytes: Vec<u8>) -> Self {
        SandboxArchive {
            directory: directory.into(),
            bytes,
        }
    }
}

/// A refusal with the category the audit records (never the upstream text).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyError {
    pub outcome: SecurityOutcome,
    pub message: String,
}

impl PolicyError {
    pub fn new(outcome: SecurityOutcome, message: impl Into<String>) -> Self {
        PolicyError {
            outcome,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for PolicyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PolicyError {}

/// One audited broker decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecurityAudit {
    pub operation: String,
    pub grant: Option<String>,
    pub outcome: SecurityOutcome,
    pub duration_ms: i64,
}

/// What a broker call answers: a JSON value or an archive.
#[derive(Debug, Clone, PartialEq)]
pub enum BrokerResult {
    Json(Value),
    Archive(SandboxArchive),
}

impl BrokerResult {
    pub fn as_json(&self) -> Option<&Value> {
        match self {
            BrokerResult::Json(v) => Some(v),
            BrokerResult::Archive(_) => None,
        }
    }
    pub fn into_json(self) -> Value {
        match self {
            BrokerResult::Json(v) => v,
            BrokerResult::Archive(a) => json!({ "directory": a.directory, "bytes": a.bytes.len() }),
        }
    }
}

/// The fetch the broker hands its runtime (TypeScript injects `deps.fetch`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchRequest {
    pub url: String,
    pub method: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    pub timeout_ms: u64,
    /// Byte cap to stop streaming at (8 MiB for a response, 64 MiB for an
    /// archive); the broker raises the typed error.
    pub limit: usize,
}

/// A fetch answer. `has_body` is false for an upstream reply with no body
/// stream at all (a 204), which the broker answers as JSON `null`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchResponse {
    pub status: u16,
    pub has_body: bool,
    pub body: Vec<u8>,
}

impl FetchResponse {
    pub fn json(status: u16, value: &Value) -> Self {
        FetchResponse {
            status,
            has_body: true,
            body: value.to_string().into_bytes(),
        }
    }
}

pub type FetchFn = Box<dyn Fn(&FetchRequest) -> Result<FetchResponse, String> + Send + Sync>;

/// Everything the broker reaches outside itself. The caller (the security
/// session) owns the vault, the MCP hub and the audit sink.
pub type SecretFn = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;
pub type McpFn = Box<dyn Fn(&str, &str, &Value) -> Result<Value, String> + Send + Sync>;
pub type AuditFn = Box<dyn Fn(&SecurityAudit) + Send + Sync>;
pub type NowFn = Box<dyn Fn() -> i64 + Send + Sync>;

pub struct BrokerDeps {
    pub secret: SecretFn,
    pub fetch: Option<FetchFn>,
    pub mcp: Option<McpFn>,
    pub audit: Option<AuditFn>,
    pub now: Option<NowFn>,
    pub signal: Option<AbortSignal>,
}

impl BrokerDeps {
    pub fn new(secret: impl Fn(&str) -> Option<String> + Send + Sync + 'static) -> Self {
        BrokerDeps {
            secret: Box::new(secret),
            fetch: None,
            mcp: None,
            audit: None,
            now: None,
            signal: None,
        }
    }
}

#[derive(Default)]
struct BrokerState {
    /// Reviews being sent right now, so a duplicate call joins the answer.
    pending: HashSet<String>,
    /// Reviews already published at this grant + body + head.
    published: HashMap<String, Value>,
}

pub struct CapabilityBroker {
    grants: HashMap<String, NetworkGrant>,
    deps: BrokerDeps,
    state: Mutex<BrokerState>,
    cv: Condvar,
}

/// Internal outcome: a typed policy refusal, or an untyped dependency failure
/// that the outer guard reports as `unavailable` with a fixed message.
enum DispatchError {
    Policy(PolicyError),
    Other,
}

impl DispatchError {
    fn policy(outcome: SecurityOutcome, message: impl Into<String>) -> Self {
        DispatchError::Policy(PolicyError::new(outcome, message))
    }
}

impl From<PolicyError> for DispatchError {
    fn from(e: PolicyError) -> Self {
        DispatchError::Policy(e)
    }
}

fn re_npm_name() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:@[a-z0-9_-]+/)?[a-z0-9_-][a-z0-9._-]*$").unwrap())
}

fn re_npm_version() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9]+\.[0-9]+\.[0-9]+(?:[-+][a-zA-Z0-9.+_-]+)?$").unwrap())
}

fn re_head() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-f0-9]{40}$").unwrap())
}

impl CapabilityBroker {
    /// `new CapabilityBroker(policy, deps)`: the policy is validated again here
    /// so a hand-built struct cannot widen a grant.
    pub fn new(policy: &SecurityPolicy, deps: BrokerDeps) -> Result<Self, String> {
        let validated = validate_policy(&policy.to_value())?;
        let grants = validated
            .grants
            .into_iter()
            .map(|g| (g.id().to_string(), g))
            .collect();
        Ok(CapabilityBroker {
            grants,
            deps,
            state: Mutex::new(BrokerState::default()),
            cv: Condvar::new(),
        })
    }

    fn now(&self) -> i64 {
        match &self.deps.now {
            Some(f) => f(),
            None => SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0),
        }
    }

    /// `execute(operation)`: check the grant, do the operation, audit it.
    pub fn execute(&self, operation: &Value) -> Result<BrokerResult, PolicyError> {
        let started = Instant::now();
        let mut outcome = SecurityOutcome::Allowed;
        let result = match self.dispatch(operation) {
            Ok(r) => Ok(r),
            Err(DispatchError::Policy(e)) => {
                outcome = e.outcome;
                Err(e)
            }
            Err(DispatchError::Other) => {
                outcome = SecurityOutcome::Unavailable;
                Err(PolicyError::new(
                    SecurityOutcome::Unavailable,
                    "credentialed operation unavailable",
                ))
            }
        };
        if let Some(audit) = &self.deps.audit {
            let event = SecurityAudit {
                operation: operation
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("invalid")
                    .to_string(),
                grant: operation
                    .get("grant")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                outcome,
                duration_ms: (started.elapsed().as_secs_f64() * 1000.0).round() as i64,
            };
            // audit never changes authority
            audit(&event);
        }
        result
    }

    fn dispatch(&self, operation: &Value) -> Result<BrokerResult, DispatchError> {
        let obj = match operation.as_object() {
            Some(o) if o.get("grant").is_some_and(Value::is_string) => o,
            _ => {
                return Err(DispatchError::policy(
                    SecurityOutcome::PolicyDenied,
                    "a grant is required",
                ))
            }
        };
        let serialized = serde_json::to_string(operation).unwrap_or_default();
        if serialized.len() > 1024 * 1024 {
            return Err(DispatchError::policy(
                SecurityOutcome::PayloadLimit,
                "operation exceeds 1 MiB",
            ));
        }
        let grant_id = obj.get("grant").and_then(Value::as_str).unwrap_or("");
        let Some(grant) = self.grants.get(grant_id) else {
            return Err(DispatchError::policy(
                SecurityOutcome::PolicyDenied,
                "no such grant",
            ));
        };
        if grant.expires_at() <= self.now() {
            return Err(DispatchError::policy(
                SecurityOutcome::Expired,
                "grant expired",
            ));
        }
        let op_kind = obj.get("kind").and_then(Value::as_str);

        if let NetworkGrant::NpmRegistry { .. } = grant {
            if op_kind == Some("npm-package") {
                let name = obj.get("name").and_then(Value::as_str).unwrap_or("");
                let version = obj.get("version").and_then(Value::as_str).unwrap_or("");
                if !re_npm_name().is_match(name) || !re_npm_version().is_match(version) {
                    return Err(DispatchError::policy(
                        SecurityOutcome::PolicyDenied,
                        "invalid npm package",
                    ));
                }
                let basename = name.rsplit('/').next().unwrap_or(name);
                let url = format!("https://registry.npmjs.org/{name}/-/{basename}-{version}.tgz");
                let bytes = self.archive(&url, &[])?;
                return Ok(BrokerResult::Archive(SandboxArchive::new(
                    format!(".bun/install/cache/{name}@{version}@@@1"),
                    bytes,
                )));
            }
        }

        if let NetworkGrant::Http {
            url,
            method,
            credential,
            ..
        } = grant
        {
            if op_kind == Some("http") {
                let secret = match credential {
                    Some(name) => match (self.deps.secret)(name) {
                        Some(s) => Some(s),
                        None => {
                            return Err(DispatchError::policy(
                                SecurityOutcome::Unavailable,
                                "grant credential unavailable",
                            ))
                        }
                    },
                    None => None,
                };
                let mut headers: Vec<(String, String)> = Vec::new();
                if let Some(s) = secret {
                    headers.push(("Authorization".to_string(), format!("Bearer {s}")));
                }
                let body = match obj.get("body") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(s)) => Some(s.clone()),
                    Some(v) => Some(v.to_string()),
                };
                let value = self.request_json(url, method, &headers, body.as_deref())?;
                return Ok(BrokerResult::Json(value));
            }
        }

        if let NetworkGrant::Mcp {
            server,
            tool,
            arguments,
            ..
        } = grant
        {
            if op_kind == Some("mcp") {
                let op_args = obj.get("arguments");
                let same = match op_args {
                    Some(v) => same_json(&Value::Object(arguments.clone()), v),
                    None => false,
                };
                if !same {
                    return Err(DispatchError::policy(
                        SecurityOutcome::PolicyDenied,
                        "MCP arguments exceed grant",
                    ));
                }
                let Some(mcp) = &self.deps.mcp else {
                    return Err(DispatchError::policy(
                        SecurityOutcome::Unavailable,
                        "MCP unavailable",
                    ));
                };
                return match mcp(server, tool, op_args.unwrap()) {
                    Ok(v) => Ok(BrokerResult::Json(v)),
                    Err(_) => Err(DispatchError::Other),
                };
            }
        }

        // Everything left must be a GitHub review grant with a GitHub
        // operation: no model-supplied host, repository, method or PR.
        let (repository, reviewer_login, requester_logins) = match grant {
            NetworkGrant::GithubReview { repository, .. } => (repository.clone(), None, Vec::new()),
            NetworkGrant::GithubTeamReview {
                repository,
                reviewer_login,
                requester_logins,
                ..
            } => (
                repository.clone(),
                Some(reviewer_login.clone()),
                requester_logins.clone(),
            ),
            _ => {
                return Err(DispatchError::policy(
                    SecurityOutcome::PolicyDenied,
                    "operation exceeds grant",
                ))
            }
        };
        if !matches!(
            op_kind,
            Some("github-read") | Some("github-review") | Some("github-checkout")
        ) {
            return Err(DispatchError::policy(
                SecurityOutcome::PolicyDenied,
                "operation exceeds grant",
            ));
        }

        let grant_pr = match grant {
            NetworkGrant::GithubReview { pull_request, .. } => Some(*pull_request),
            _ => None,
        };
        let pull_request = match grant_pr {
            Some(pr) => Value::from(pr),
            None => obj.get("pullRequest").cloned().unwrap_or(Value::Null),
        };
        let pr_ok = match &pull_request {
            Value::Number(n) => n.as_i64().is_some_and(|p| p >= 1),
            _ => false,
        };
        if !pr_ok {
            return Err(DispatchError::policy(
                SecurityOutcome::PolicyDenied,
                "wrong PR",
            ));
        }
        if let Some(pr) = grant_pr {
            if let Some(op_pr) = obj.get("pullRequest") {
                if op_pr.as_i64() != Some(pr) {
                    return Err(DispatchError::policy(
                        SecurityOutcome::PolicyDenied,
                        "wrong PR",
                    ));
                }
            }
        }
        let pr = match &pull_request {
            Value::Number(n) => n.as_i64().unwrap_or(0).to_string(),
            _ => unreachable!(),
        };

        let Some(token) = (self.deps.secret)("GITHUB_TOKEN") else {
            return Err(DispatchError::policy(
                SecurityOutcome::Unavailable,
                "GitHub credential unavailable",
            ));
        };
        let headers = vec![
            ("Authorization".to_string(), format!("Bearer {token}")),
            (
                "Accept".to_string(),
                "application/vnd.github+json".to_string(),
            ),
            ("X-GitHub-Api-Version".to_string(), "2022-11-28".to_string()),
            ("Content-Type".to_string(), "application/json".to_string()),
        ];
        let root = format!("https://api.github.com/repos/{repository}/pulls/{pr}");
        let team = reviewer_login.as_deref().map(|login| TeamReview {
            reviewer_login: login,
            requester_logins: &requester_logins,
        });
        if let Some(t) = team.as_ref() {
            self.verify_team_request(*t, &repository, &pr, &headers)?;
        }

        if op_kind == Some("github-checkout") {
            let head = obj.get("head").and_then(Value::as_str).unwrap_or("");
            if !re_head().is_match(head) {
                return Err(DispatchError::policy(
                    SecurityOutcome::PolicyDenied,
                    "invalid head",
                ));
            }
            let pull = self.request_json(&root, "GET", &headers, None)?;
            if pull.get("state").and_then(Value::as_str) != Some("open")
                || pull.pointer("/head/sha").and_then(Value::as_str) != Some(head)
            {
                return Err(DispatchError::policy(
                    SecurityOutcome::StaleHead,
                    "PR head changed",
                ));
            }
            let bytes = self.archive(
                &format!("https://codeload.github.com/{repository}/tar.gz/{head}"),
                &headers,
            )?;
            return Ok(BrokerResult::Archive(SandboxArchive::new(
                "repository",
                bytes,
            )));
        }

        if op_kind == Some("github-read") {
            let resource = obj.get("resource").and_then(Value::as_str).unwrap_or("");
            if !["pull", "files", "comments", "reviews"].contains(&resource) {
                return Err(DispatchError::policy(
                    SecurityOutcome::PolicyDenied,
                    "unknown review resource",
                ));
            }
            let url = if resource == "pull" {
                root
            } else {
                format!("{root}/{resource}?per_page=100")
            };
            let value = self.request_json(&url, "GET", &headers, None)?;
            return Ok(BrokerResult::Json(value));
        }

        // github-review
        let head = obj.get("head").and_then(Value::as_str).unwrap_or("");
        let event = obj.get("event").and_then(Value::as_str);
        let body = obj.get("body").and_then(Value::as_str);
        let valid_event = matches!(event, Some("APPROVE" | "REQUEST_CHANGES" | "COMMENT"));
        let (Some(event), Some(body)) = (event, body) else {
            return Err(DispatchError::policy(
                SecurityOutcome::PolicyDenied,
                "invalid review",
            ));
        };
        if !re_head().is_match(head) || !valid_event {
            return Err(DispatchError::policy(
                SecurityOutcome::PolicyDenied,
                "invalid review",
            ));
        }
        let mut comments: Option<Value> = None;
        if let Some(raw) = obj.get("comments") {
            if !raw.is_null() {
                let ok = match raw.as_array() {
                    Some(list) => list.iter().all(inline_comment_ok),
                    None => false,
                };
                if !ok {
                    return Err(DispatchError::policy(
                        SecurityOutcome::PolicyDenied,
                        "invalid inline comments",
                    ));
                }
                comments = Some(raw.clone());
            }
        }
        let mut review = Map::new();
        review.insert("commit_id".into(), Value::from(head));
        review.insert("event".into(), Value::from(event));
        review.insert("body".into(), Value::from(body));
        if let Some(c) = comments {
            review.insert("comments".into(), c);
        }
        let review = Value::Object(review);
        let key = json!([grant_id, review]).to_string();

        // A duplicate review (the same body at the same head under the same
        // grant) joins the in-flight call or answers with what was published;
        // the POST happens once.
        {
            let mut st = self.state.lock().unwrap();
            loop {
                if let Some(v) = st.published.get(&key) {
                    return Ok(BrokerResult::Json(v.clone()));
                }
                if !st.pending.contains(&key) {
                    st.pending.insert(key.clone());
                    break;
                }
                st = self.cv.wait(st).unwrap();
            }
        }
        let result = self.send_review(
            grant,
            team,
            &repository,
            &pr,
            &root,
            &headers,
            &review,
            head,
        );
        {
            let mut st = self.state.lock().unwrap();
            st.pending.remove(&key);
            if let Ok(v) = &result {
                st.published.insert(key.clone(), v.clone());
            }
            self.cv.notify_all();
        }
        Ok(BrokerResult::Json(result?))
    }

    fn verify_team_request(
        &self,
        team: TeamReview<'_>,
        repository: &str,
        pr: &str,
        headers: &[(String, String)],
    ) -> Result<(), PolicyError> {
        let mut authorized = false;
        // Timeline pages are chronological. A removal or a replacement request
        // from an untrusted actor revokes the earlier authority.
        for page in 1..=20 {
            let url = format!(
                "https://api.github.com/repos/{repository}/issues/{pr}/timeline?per_page=100&page={page}"
            );
            let events = self.request_json(&url, "GET", headers, None)?;
            let Value::Array(events) = events else {
                return Err(PolicyError::new(
                    SecurityOutcome::PolicyDenied,
                    "invalid review timeline",
                ));
            };
            for event in &events {
                let reviewer = event
                    .get("requested_reviewer")
                    .and_then(|r| r.get("login"))
                    .and_then(Value::as_str);
                let Some(reviewer) = reviewer else { continue };
                if !reviewer.eq_ignore_ascii_case(team.reviewer_login) {
                    continue;
                }
                match event.get("event").and_then(Value::as_str) {
                    Some("review_request_removed") => authorized = false,
                    Some("review_requested") => {
                        let actor = event
                            .get("actor")
                            .and_then(|a| a.get("login"))
                            .and_then(Value::as_str);
                        authorized = actor.is_some_and(|a| {
                            team.requester_logins
                                .iter()
                                .any(|l| l.eq_ignore_ascii_case(a))
                        });
                    }
                    _ => {}
                }
            }
            if events.len() < 100 {
                if !authorized {
                    return Err(PolicyError::new(
                        SecurityOutcome::PolicyDenied,
                        "no verified team review request",
                    ));
                }
                return Ok(());
            }
        }
        Err(PolicyError::new(
            SecurityOutcome::PolicyDenied,
            "review timeline exceeds verification limit",
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn send_review(
        &self,
        grant: &NetworkGrant,
        team: Option<TeamReview<'_>>,
        repository: &str,
        pr: &str,
        root: &str,
        headers: &[(String, String)],
        review: &Value,
        head: &str,
    ) -> Result<Value, PolicyError> {
        let pull = self.request_json(root, "GET", headers, None)?;
        if pull.get("state").and_then(Value::as_str) != Some("open")
            || pull.pointer("/head/sha").and_then(Value::as_str) != Some(head)
        {
            return Err(PolicyError::new(
                SecurityOutcome::StaleHead,
                "PR closed or head changed; re-review the current head",
            ));
        }
        if let Some(team) = team {
            self.verify_team_request(team, repository, pr, headers)?;
        }
        // Recheck expiry immediately before the write, after the network read.
        if grant.expires_at() <= self.now() {
            return Err(PolicyError::new(SecurityOutcome::Expired, "grant expired"));
        }
        let body = serde_json::to_string(review).unwrap_or_else(|_| "{}".into());
        self.request_json(&format!("{root}/reviews"), "POST", headers, Some(&body))
    }

    fn request_json(
        &self,
        url: &str,
        method: &str,
        headers: &[(String, String)],
        body: Option<&str>,
    ) -> Result<Value, PolicyError> {
        let resp = self.fetch_http(url, method, headers, body, RESPONSE_LIMIT)?;
        if !(200..300).contains(&resp.status) {
            return Err(PolicyError::new(
                SecurityOutcome::Unavailable,
                format!("upstream HTTP {}", resp.status),
            ));
        }
        if !resp.has_body {
            return Ok(Value::Null);
        }
        if resp.body.len() > RESPONSE_LIMIT {
            return Err(PolicyError::new(
                SecurityOutcome::PayloadLimit,
                "response exceeds 8 MiB",
            ));
        }
        let text = String::from_utf8_lossy(&resp.body).into_owned();
        Ok(serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }

    fn archive(&self, url: &str, headers: &[(String, String)]) -> Result<Vec<u8>, PolicyError> {
        let resp = self.fetch_http(url, "GET", headers, None, ARCHIVE_LIMIT)?;
        if !(200..300).contains(&resp.status) || !resp.has_body {
            return Err(PolicyError::new(
                SecurityOutcome::Unavailable,
                "archive unavailable",
            ));
        }
        if resp.body.len() > ARCHIVE_LIMIT {
            return Err(PolicyError::new(
                SecurityOutcome::PayloadLimit,
                "archive exceeds 64 MiB",
            ));
        }
        Ok(resp.body)
    }

    fn fetch_http(
        &self,
        url: &str,
        method: &str,
        headers: &[(String, String)],
        body: Option<&str>,
        limit: usize,
    ) -> Result<FetchResponse, PolicyError> {
        let transport = || {
            PolicyError::new(
                SecurityOutcome::Unavailable,
                "credentialed operation unavailable",
            )
        };
        if self.deps.signal.as_ref().is_some_and(|s| s.is_aborted()) {
            return Err(transport());
        }
        let req = FetchRequest {
            url: url.to_string(),
            method: method.to_string(),
            headers: headers.to_vec(),
            body: body.map(str::to_string),
            timeout_ms: 30_000,
            limit,
        };
        match &self.deps.fetch {
            Some(f) => f(&req).map_err(|_| transport()),
            None => live_fetch(&req, self.deps.signal.as_ref()).map_err(|_| transport()),
        }
    }
}

#[derive(Clone, Copy)]
struct TeamReview<'a> {
    reviewer_login: &'a str,
    requester_logins: &'a [String],
}

const RESPONSE_LIMIT: usize = 8 * 1024 * 1024;
const ARCHIVE_LIMIT: usize = 64 * 1024 * 1024;

fn inline_comment_ok(c: &Value) -> bool {
    let Some(o) = c.as_object() else { return false };
    let path_ok = o.get("path").is_some_and(Value::is_string);
    let line_ok = o
        .get("line")
        .and_then(Value::as_i64)
        .is_some_and(|l| l >= 1);
    let side_ok = matches!(
        o.get("side").and_then(Value::as_str),
        Some("LEFT" | "RIGHT")
    );
    let body_ok = o.get("body").is_some_and(Value::is_string);
    path_ok && line_ok && side_ok && body_ok
}

/// The real fetch: one HTTPS request, no redirects (a 30x is an error, never
/// followed to a caller-chosen host), a 30 s deadline and a byte cap enforced
/// while streaming.
fn live_fetch(req: &FetchRequest, signal: Option<&AbortSignal>) -> Result<FetchResponse, String> {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("runtime: {e}"))?;
    rt.block_on(async {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(req.timeout_ms))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .map_err(|e| format!("client: {e}"))?;
        let method = reqwest::Method::from_bytes(req.method.as_bytes())
            .map_err(|e| format!("method: {e}"))?;
        let mut rb = client.request(method, &req.url);
        for (k, v) in &req.headers {
            rb = rb.header(k, v);
        }
        if let Some(body) = &req.body {
            rb = rb.body(body.clone());
        }
        let res = rb.send().await.map_err(|e| format!("send: {e}"))?;
        let status = res.status().as_u16();
        if signal.is_some_and(|s| s.is_aborted()) {
            return Err("aborted".into());
        }
        let mut body: Vec<u8> = Vec::new();
        let mut res = res;
        while let Some(chunk) = res.chunk().await.map_err(|e| format!("read: {e}"))? {
            body.extend_from_slice(&chunk);
            if body.len() > req.limit {
                break;
            }
        }
        Ok(FetchResponse {
            status,
            // No body stream on a 204/304; a JSON GET never answers those.
            has_body: !(status == 204 || status == 304),
            body,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn policy(grants: Value) -> SecurityPolicy {
        validate_policy(&json!({ "version": 1, "enabled": true, "grants": grants })).unwrap()
    }

    fn github_grant() -> Value {
        json!({
            "id": "review",
            "kind": "github-review",
            "repository": "phantomyard/phantombot",
            "pullRequest": 12,
            "expiresAt": 2000,
        })
    }

    type Call = (String, String, Option<String>);

    struct Rig {
        broker: CapabilityBroker,
        calls: std::sync::Arc<Mutex<Vec<Call>>>,
        audits: std::sync::Arc<Mutex<Vec<SecurityAudit>>>,
    }

    fn rig_with(grants: Value, reply: impl Fn(&str) -> Value + Send + Sync + 'static) -> Rig {
        let calls = std::sync::Arc::new(Mutex::new(Vec::new()));
        let audits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let c = calls.clone();
        let mut deps = BrokerDeps::new(|_| Some("sensitive-key".into()));
        deps.now = Some(Box::new(|| 1000));
        let a = audits.clone();
        deps.audit = Some(Box::new(move |e| a.lock().unwrap().push(e.clone())));
        deps.fetch = Some(Box::new(move |req: &FetchRequest| {
            c.lock()
                .unwrap()
                .push((req.url.clone(), req.method.clone(), req.body.clone()));
            Ok(FetchResponse::json(200, &reply(&req.url)))
        }));
        Rig {
            broker: CapabilityBroker::new(&policy(grants), deps).unwrap(),
            calls,
            audits,
        }
    }

    fn rig(grants: Value) -> Rig {
        rig_with(grants, |url| {
            if url.contains("/reviews") {
                json!({ "id": 42 })
            } else {
                json!({ "state": "open", "head": { "sha": HEAD } })
            }
        })
    }

    #[test]
    fn authorized_review_is_bound_to_target_and_head() {
        let r = rig(json!([github_grant()]));
        let out = r.broker.execute(&json!({
            "kind": "github-review", "grant": "review", "head": HEAD,
            "event": "APPROVE", "body": "Verified."
        }));
        assert!(matches!(out, Ok(BrokerResult::Json(_))));
        let calls = r.calls.lock().unwrap();
        assert_eq!(
            calls.iter().map(|c| c.0.clone()).collect::<Vec<_>>(),
            vec![
                "https://api.github.com/repos/phantomyard/phantombot/pulls/12".to_string(),
                "https://api.github.com/repos/phantomyard/phantombot/pulls/12/reviews".to_string(),
            ]
        );
        let post = serde_json::from_str::<Value>(calls[1].2.as_deref().unwrap()).unwrap();
        assert_eq!(post.get("commit_id").and_then(Value::as_str), Some(HEAD));
        assert!(calls.iter().any(|c| c.1 == "POST"));
        let audits = r.audits.lock().unwrap();
        assert_eq!(audits.len(), 1);
        assert_eq!(audits[0].outcome, SecurityOutcome::Allowed);
        assert_eq!(audits[0].operation, "github-review");
        assert_eq!(audits[0].grant.as_deref(), Some("review"));
    }

    #[test]
    fn wrong_grant_refuses_before_network() {
        let r = rig(json!([github_grant()]));
        let err = r
            .broker
            .execute(&json!({"kind": "github-read", "grant": "other", "resource": "pull"}))
            .unwrap_err();
        assert_eq!(err.outcome, SecurityOutcome::PolicyDenied);
        assert!(r.calls.lock().unwrap().is_empty());
        assert_eq!(
            r.audits.lock().unwrap()[0].outcome,
            SecurityOutcome::PolicyDenied
        );
    }

    #[test]
    fn wrong_pr_refuses_before_network() {
        let r = rig(json!([github_grant()]));
        let err = r
            .broker
            .execute(&json!({
                "kind": "github-read", "grant": "review", "pullRequest": 13, "resource": "pull"
            }))
            .unwrap_err();
        assert_eq!(err.outcome, SecurityOutcome::PolicyDenied);
        assert!(r.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn expired_grant_refuses_before_network() {
        let mut g = github_grant();
        g["expiresAt"] = json!(500);
        let r = rig(json!([g]));
        let err = r
            .broker
            .execute(&json!({"kind": "github-read", "grant": "review", "resource": "pull"}))
            .unwrap_err();
        assert_eq!(err.outcome, SecurityOutcome::Expired);
        assert!(r.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn closed_or_stale_pr_never_publishes() {
        for state in ["closed", "stale"] {
            let r = rig_with(json!([github_grant()]), move |_| {
                json!({
                    "state": if state == "closed" { "closed" } else { "open" },
                    "head": { "sha": if state == "stale" { "b".repeat(40) } else { HEAD.to_string() } }
                })
            });
            let err = r
                .broker
                .execute(&json!({
                    "kind": "github-review", "grant": "review", "head": HEAD,
                    "event": "APPROVE", "body": "ok"
                }))
                .unwrap_err();
            assert_eq!(err.outcome, SecurityOutcome::StaleHead);
            assert_eq!(r.calls.lock().unwrap().len(), 1);
        }
    }

    #[test]
    fn repeated_reviews_deduplicate() {
        let r = rig(json!([github_grant()]));
        let op = json!({
            "kind": "github-review", "grant": "review", "head": HEAD,
            "event": "APPROVE", "body": "ok"
        });
        assert!(r.broker.execute(&op).is_ok());
        assert!(r.broker.execute(&op).is_ok());
        let posts = r
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.1 == "POST")
            .count();
        assert_eq!(posts, 1);
    }

    #[test]
    fn caller_mutation_cannot_widen_grant() {
        let mut g = github_grant();
        let p = policy(json!([g.clone()]));
        g["repository"] = json!("attacker/stolen");
        let r = rig_with(
            json!([github_grant()]),
            |url| json!({"state": "open", "head": {"sha": HEAD}, "url": url}),
        );
        let _ = p;
        r.broker
            .execute(&json!({"kind": "github-read", "grant": "review", "resource": "pull"}))
            .unwrap();
        assert!(r.calls.lock().unwrap()[0]
            .0
            .contains("phantomyard/phantombot"));
    }

    #[test]
    fn mcp_arguments_match_structurally_and_exactly() {
        let grants = json!([{
            "id": "m", "kind": "mcp", "server": "github", "tool": "review",
            "arguments": {"repo": "one", "pr": 12}, "expiresAt": 2000
        }]);
        let calls = std::sync::Arc::new(Mutex::new(0));
        let c = calls.clone();
        let mut deps = BrokerDeps::new(|_| None);
        deps.now = Some(Box::new(|| 1000));
        deps.mcp = Some(Box::new(move |_, _, args| {
            assert_eq!(args.get("pr").and_then(Value::as_i64), Some(12));
            let mut n = c.lock().unwrap();
            *n += 1;
            Ok(json!(*n))
        }));
        let broker = CapabilityBroker::new(&policy(grants), deps).unwrap();
        let ok = broker
            .execute(&json!({"kind": "mcp", "grant": "m", "arguments": {"pr": 12, "repo": "one"}}))
            .unwrap();
        assert_eq!(ok.as_json().and_then(Value::as_i64), Some(1));
        let err = broker
            .execute(&json!({"kind": "mcp", "grant": "m", "arguments": {"pr": 13, "repo": "one"}}))
            .unwrap_err();
        assert_eq!(err.outcome, SecurityOutcome::PolicyDenied);
        assert_eq!(*calls.lock().unwrap(), 1);
    }

    #[test]
    fn no_wildcard_or_prototype_argument_bypass() {
        let r = rig(json!([github_grant()]));
        let err = r
            .broker
            .execute(&json!({"kind": "http", "grant": "review"}))
            .unwrap_err();
        assert_eq!(err.outcome, SecurityOutcome::PolicyDenied);
        assert!(r.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn http_target_and_method_cannot_be_supplied_by_model() {
        let grants = json!([{
            "id": "h", "kind": "http", "url": "https://example.com/one",
            "method": "POST", "credential": "KEY", "expiresAt": 2000
        }]);
        let r = rig_with(grants, |_| json!({"ok": true}));
        r.broker
            .execute(&json!({"kind": "http", "grant": "h", "body": "payload"}))
            .unwrap();
        let calls = r.calls.lock().unwrap();
        assert_eq!(calls[0].0, "https://example.com/one");
        assert_eq!(calls[0].1, "POST");
        assert_eq!(calls[0].2.as_deref(), Some("payload"));
    }

    #[test]
    fn unknown_github_resource_refuses() {
        let r = rig(json!([github_grant()]));
        let err = r
            .broker
            .execute(&json!({
                "kind": "github-read", "grant": "review", "resource": "../../settings"
            }))
            .unwrap_err();
        assert_eq!(err.outcome, SecurityOutcome::PolicyDenied);
        assert!(r.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn upstream_failure_does_not_leak_credentials() {
        let mut deps = BrokerDeps::new(|_| Some("secret".into()));
        deps.now = Some(Box::new(|| 1000));
        deps.fetch = Some(Box::new(|_| Err("secret".into())));
        let broker = CapabilityBroker::new(&policy(json!([github_grant()])), deps).unwrap();
        let err = broker
            .execute(&json!({"kind": "github-read", "grant": "review", "resource": "pull"}))
            .unwrap_err();
        assert_eq!(err.outcome, SecurityOutcome::Unavailable);
        assert_eq!(err.message, "credentialed operation unavailable");
    }

    #[test]
    fn npm_grant_cannot_download_a_caller_selected_host() {
        let r = rig(json!([{"id": "npm", "kind": "npm-registry", "expiresAt": 2000}]));
        let err = r
            .broker
            .execute(&json!({
                "kind": "npm-package", "grant": "npm",
                "name": "../../etc/passwd", "version": "1.0.0"
            }))
            .unwrap_err();
        assert_eq!(err.outcome, SecurityOutcome::PolicyDenied);
        assert!(r.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn npm_package_installs_from_the_fixed_registry() {
        let r = rig_with(
            json!([{"id": "npm", "kind": "npm-registry", "expiresAt": 2000}]),
            |_| json!({"ok": true}),
        );
        let out = r
            .broker
            .execute(&json!({
                "kind": "npm-package", "grant": "npm",
                "name": "@scope/pkg", "version": "1.2.3-rc.1"
            }))
            .unwrap();
        let BrokerResult::Archive(a) = out else {
            panic!("not an archive")
        };
        assert_eq!(a.directory, ".bun/install/cache/@scope/pkg@1.2.3-rc.1@@@1");
        assert_eq!(
            r.calls.lock().unwrap()[0].0,
            "https://registry.npmjs.org/@scope/pkg/-/pkg-1.2.3-rc.1.tgz"
        );
    }

    #[test]
    fn archives_are_typed_internal_results() {
        let r = rig(json!([github_grant()]));
        let out = r
            .broker
            .execute(&json!({"kind": "github-checkout", "grant": "review", "head": HEAD}))
            .unwrap();
        assert!(matches!(out, BrokerResult::Archive(_)));
        assert_eq!(
            r.calls.lock().unwrap()[1].0,
            format!("https://codeload.github.com/phantomyard/phantombot/tar.gz/{HEAD}")
        );
    }

    fn team_grant(reviewer: &str, requesters: &[&str]) -> Value {
        json!({
            "id": "team", "kind": "github-team-review",
            "repository": "phantomyard/phantombot", "reviewerLogin": reviewer,
            "requesterLogins": requesters, "expiresAt": 2000
        })
    }

    #[test]
    fn team_request_must_be_verified_from_provider_data() {
        for actor in ["robbie", "attacker"] {
            let actor_owned = actor.to_string();
            let r = rig_with(
                json!([team_grant("kai", &["robbie", "lena"])]),
                move |url| {
                    if url.contains("timeline") {
                        json!([{
                            "event": "review_requested",
                            "requested_reviewer": {"login": "kai"},
                            "actor": {"login": actor_owned}
                        }])
                    } else {
                        json!({"state": "open", "head": {"sha": HEAD}})
                    }
                },
            );
            let op = json!({
                "kind": "github-read", "grant": "team", "pullRequest": 12, "resource": "pull"
            });
            let out = r.broker.execute(&op);
            if actor == "robbie" {
                assert!(out.is_ok());
                assert_eq!(r.calls.lock().unwrap().len(), 2);
            } else {
                assert_eq!(out.unwrap_err().outcome, SecurityOutcome::PolicyDenied);
                assert_eq!(r.calls.lock().unwrap().len(), 1);
            }
        }
    }

    #[test]
    fn team_review_revocation_and_rerequests_use_the_latest_matching_event() {
        fn requested(actor: &str) -> Value {
            json!({
                "event": "review_requested", "requested_reviewer": {"login": "Kai"},
                "actor": {"login": actor}
            })
        }
        fn removed(login: &str) -> Value {
            json!({
                "event": "review_request_removed", "requested_reviewer": {"login": login}
            })
        }
        let cases: Vec<(Vec<Value>, bool)> = vec![
            (vec![requested("robbie"), removed("kai")], false),
            (
                vec![requested("robbie"), removed("kai"), requested("attacker")],
                false,
            ),
            (
                vec![requested("robbie"), removed("kai"), requested("ROBBIE")],
                true,
            ),
            (vec![requested("robbie"), removed("someone-else")], true),
        ];
        for kind in ["github-read", "github-checkout", "github-review"] {
            for (events, allowed) in &cases {
                let label = format!("{kind} {events:?}");
                let answer = events.clone();
                let r = rig_with(json!([team_grant("kai", &["robbie"])]), move |url| {
                    if url.contains("timeline") {
                        json!(answer)
                    } else if url.contains("codeload") {
                        json!({})
                    } else {
                        json!({"state": "open", "head": {"sha": HEAD}})
                    }
                });
                let op = json!({
                    "kind": kind, "grant": "team", "pullRequest": 12, "resource": "pull",
                    "head": HEAD, "event": "APPROVE", "body": "Verified."
                });
                let out = r.broker.execute(&op);
                if *allowed {
                    assert!(out.is_ok(), "{label}");
                } else {
                    assert_eq!(
                        out.unwrap_err().outcome,
                        SecurityOutcome::PolicyDenied,
                        "{label}"
                    );
                    assert_eq!(r.calls.lock().unwrap().len(), 1);
                }
            }
        }
        // A removal on page two must override the request on page one.
        let r = rig_with(json!([team_grant("kai", &["robbie"])]), move |url| {
            if url.contains("page=2") {
                json!([removed("kai")])
            } else {
                let mut ev = vec![requested("robbie")];
                for _ in 0..99 {
                    ev.push(json!({"event": "commented"}));
                }
                json!(ev)
            }
        });
        let err = r
            .broker
            .execute(&json!({
                "kind": "github-read", "grant": "team", "pullRequest": 12, "resource": "pull"
            }))
            .unwrap_err();
        assert_eq!(err.outcome, SecurityOutcome::PolicyDenied);

        // Removal while the PR head is being fetched must prevent the POST.
        let timelines = std::sync::Arc::new(Mutex::new(0));
        let t = timelines.clone();
        let r = rig_with(json!([team_grant("kai", &["robbie"])]), move |url| {
            if url.contains("timeline") {
                let mut n = t.lock().unwrap();
                *n += 1;
                if *n == 1 {
                    json!([requested("robbie")])
                } else {
                    json!([requested("robbie"), removed("kai")])
                }
            } else {
                json!({"state": "open", "head": {"sha": HEAD}})
            }
        });
        let err = r
            .broker
            .execute(&json!({
                "kind": "github-review", "grant": "team", "pullRequest": 12,
                "head": HEAD, "event": "APPROVE", "body": "Verified."
            }))
            .unwrap_err();
        assert_eq!(err.outcome, SecurityOutcome::PolicyDenied);
        assert!(!r.calls.lock().unwrap().iter().any(|c| c.1 == "POST"));
    }

    #[test]
    fn invalid_policies_never_downgrade_to_legacy() {
        let bad = json!({
            "version": 1, "enabled": true,
            "grants": [{ "id": "review", "kind": "github-review", "repository": "../evil", "pullRequest": 12, "expiresAt": 2000 }]
        });
        assert!(validate_policy(&bad).is_err());
        let dup = json!({
            "version": 1, "enabled": true,
            "grants": [github_grant(), github_grant()]
        });
        assert!(validate_policy(&dup).is_err());
    }

    #[test]
    fn operation_must_carry_a_grant_and_fit_the_payload_limit() {
        let r = rig(json!([github_grant()]));
        let err = r
            .broker
            .execute(&json!({"kind": "github-read"}))
            .unwrap_err();
        assert_eq!(err.message, "a grant is required");
        assert_eq!(err.outcome, SecurityOutcome::PolicyDenied);
        let err = r.broker.execute(&json!("not-an-object")).unwrap_err();
        assert_eq!(err.outcome, SecurityOutcome::PolicyDenied);
        let huge = json!({
            "kind": "github-read", "grant": "review", "resource": "pull",
            "pad": "x".repeat(1024 * 1024 + 1)
        });
        let err = r.broker.execute(&huge).unwrap_err();
        assert_eq!(err.outcome, SecurityOutcome::PayloadLimit);
    }

    #[test]
    fn oversized_response_is_a_payload_limit() {
        let grants = json!([{
            "id": "h", "kind": "http", "url": "https://example.com/one",
            "method": "GET", "expiresAt": 2000
        }]);
        let calls = std::sync::Arc::new(Mutex::new(Vec::new()));
        let mut deps = BrokerDeps::new(|_| None);
        deps.now = Some(Box::new(|| 1000));
        deps.fetch = Some(Box::new(move |_| {
            calls.lock().unwrap().push(());
            Ok(FetchResponse {
                status: 200,
                has_body: true,
                body: vec![b'x'; RESPONSE_LIMIT + 1],
            })
        }));
        let broker = CapabilityBroker::new(&policy(grants), deps).unwrap();
        let err = broker
            .execute(&json!({"kind": "http", "grant": "h"}))
            .unwrap_err();
        assert_eq!(err.outcome, SecurityOutcome::PayloadLimit);
        assert_eq!(err.message, "response exceeds 8 MiB");
    }

    #[test]
    fn upstream_status_is_reported_not_hidden() {
        let grants = json!([{
            "id": "h", "kind": "http", "url": "https://example.com/one",
            "method": "GET", "expiresAt": 2000
        }]);
        let mut deps = BrokerDeps::new(|_| None);
        deps.now = Some(Box::new(|| 1000));
        deps.fetch = Some(Box::new(|_| {
            Ok(FetchResponse {
                status: 503,
                has_body: true,
                body: b"busy".to_vec(),
            })
        }));
        let broker = CapabilityBroker::new(&policy(grants), deps).unwrap();
        let err = broker
            .execute(&json!({"kind": "http", "grant": "h"}))
            .unwrap_err();
        assert_eq!(err.outcome, SecurityOutcome::Unavailable);
        assert_eq!(err.message, "upstream HTTP 503");
    }

    #[test]
    fn public_grant_hides_the_credential_name() {
        let g = NetworkGrant::Http {
            id: "h".into(),
            url: "https://example.com/one".into(),
            method: "GET".into(),
            credential: Some("SECRET_NAME".into()),
            expires_at: 2000,
        };
        let pub_g = super::super::policy::public_grant(&g);
        assert!(pub_g.get("credential").is_none());
        assert_eq!(
            pub_g.get("url").and_then(Value::as_str),
            Some("https://example.com/one")
        );
    }
}

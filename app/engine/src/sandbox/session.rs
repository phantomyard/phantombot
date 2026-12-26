//! Bounded security session (src/security/session.ts, R4): the HTTP endpoint
//! a sandboxed `phantombot` calls for sandbox runs, broker operations, its own
//! notify/memory, browser and task-cancel.
//!
//! The token, the workspace and the vault stay in the parent. The sandboxed
//! child only ever holds the URL, the bearer token and the path to its one
//! writable directory — never a credential endpoint, never the policy file.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use super::broker::{
    AuditFn, BrokerDeps, BrokerResult, CapabilityBroker, FetchFn, PolicyError, SandboxArchive,
    SecurityAudit, SecurityOutcome,
};
use super::policy::{public_grant, validate_policy, SecurityPolicy};
use super::runner::{run_sandbox, SandboxOptions, SandboxResult};
use super::{prepare_sandbox_tools, real_path, SandboxContext, SandboxHostPaths, SandboxSecrets};
use crate::turn::harness::AbortSignal;

pub const ENV_SECURITY_SESSION: &str = "PHANTOMBOT_SECURITY_SESSION";

/// The shared audit sink (the session and its broker both report to it).
pub type AuditSink = Arc<dyn Fn(&SecurityAudit) + Send + Sync>;

/// The tags a sandboxed `memory capture` may carry.
pub const MEMORY_TAGS: [&str; 5] = ["decision", "lesson", "person", "commitment", "norm"];

/// Model text never starts an argv word with "-" (no flag injection).
pub fn arg_text(s: &str) -> String {
    if s.starts_with('-') {
        format!(" {s}")
    } else {
        s.to_string()
    }
}

/// `notifySummaryDelivered`: total deliveries reported by a summary line, or
/// `None` when there is no summary (notify died before finishing its fan-out).
pub fn notify_summary_delivered(output: &str) -> Option<u64> {
    for line in output.lines() {
        if !line.starts_with("notify: persona=") {
            continue;
        }
        let rest = match line.split_once(" channels=[") {
            Some((_, r)) => r,
            None => continue,
        };
        let (channel_part, rest) = match rest.split_once("] telegram(text=") {
            Some(x) => x,
            None => continue,
        };
        if channel_part.contains('\n') || channel_part.contains(']') {
            continue;
        }
        let rest = match rest.split_once(" voice=") {
            Some(x) => x,
            None => continue,
        };
        let (tg_text, rest) = match rest.0.parse::<u64>() {
            Ok(n) if rest_canonical(rest.0) => (n, rest.1),
            _ => continue,
        };
        let rest = match rest.split_once(") phantomchat(text=") {
            Some(x) => x,
            None => continue,
        };
        let (tg_voice, rest) = match rest.0.parse::<u64>() {
            Ok(n) if rest_canonical(rest.0) => (n, rest.1),
            _ => continue,
        };
        let Some(pc) = rest.strip_suffix(')') else {
            continue;
        };
        let Ok(pc_text) = pc.parse::<u64>() else {
            continue;
        };
        if !rest_canonical(pc) {
            continue;
        }
        return Some(tg_text + tg_voice + pc_text);
    }
    None
}

fn rest_canonical(digits: &str) -> bool {
    !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
        && (digits.len() == 1 || !digits.starts_with('0'))
}

/// `notifyLanded`: a non-zero exit (including a timeout kill) still counts as
/// delivered when the summary line reports at least one send.
pub fn notify_landed(code: i32, output: &str) -> bool {
    if code == 0 {
        return true;
    }
    notify_summary_delivered(output).unwrap_or(0) > 0
}

/// Only a fresh, empty dir under `<persona>/scratch/untrusted/` is accepted.
pub fn scratch_workspace(persona_dir: &Path, dir: &Path) -> Result<PathBuf, String> {
    let fail = || "sandbox workspace must be untrusted scratch".to_string();
    let root =
        real_path(persona_dir.join("scratch").join("untrusted")).map_err(|e| e.to_string())?;
    let real = real_path(dir).map_err(|e| e.to_string())?;
    let rel = real.strip_prefix(&root).map_err(|_| fail())?;
    if rel.as_os_str().is_empty() {
        return Err(fail());
    }
    if rel.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(fail());
    }
    let mut entries = std::fs::read_dir(&real).map_err(|e| e.to_string())?;
    if entries.next().is_some() {
        return Err("sandbox workspace not empty".to_string());
    }
    Ok(real)
}

/// What the session reaches in the host runtime (the vault, the MCP hub, the
/// browser, the task authority). Never model input.
pub trait SessionHost: Send + Sync {
    /// Run the persona's own `phantombot` on the host (fixed argv, no shell).
    /// The host enforces the 60 s kill and strips the session env var.
    fn run_self(&self, args: &[String]) -> (i32, String);
    fn sandbox_secrets(&self) -> SandboxSecrets {
        BTreeMap::new()
    }
    /// Called once when the session opens: where its browser may write
    /// screenshots, whose tabs it uses, and the signal that ends it.
    fn session_opened(
        &self,
        _workspace: &Path,
        _conversation: Option<&str>,
        _signal: &AbortSignal,
    ) {
    }
    /// `TurnBrowser.execute(request)`: the whole reply body, `{result, image?}`.
    fn browser_execute(&self, _request: &Value) -> Result<Value, String> {
        Err("browser unavailable".to_string())
    }
    fn secret(&self, _name: &str) -> Option<String> {
        None
    }
    fn mcp_call(&self, _server: &str, _tool: &str, _args: &Value) -> Result<Value, String> {
        Err("mcp unavailable".to_string())
    }
    /// TypeScript's session injects no fetch into the broker (`deps.fetch ??
    /// fetch`): the broker's own live HTTPS request runs. Only a test seam
    /// returns one.
    fn fetch_fn(&self) -> Option<FetchFn> {
        None
    }
    /// Called once when the session closes (hub close, vault close, ...).
    fn close(&self) {}
}

/// The task this turn may cancel through the session, if any.
#[derive(Clone)]
pub struct TaskCancellation {
    pub id: i64,
    pub persona: String,
    pub cancel: Arc<dyn Fn() -> Result<Value, String> + Send + Sync>,
}

pub struct SecuritySessionOptions {
    pub persona_dir: PathBuf,
    /// The policy JSON as read from disk (`validatePolicy(options.policy)`).
    pub policy: Value,
    pub signal: Option<AbortSignal>,
    pub audit: Option<AuditSink>,
    /// Persona name for notify/memory; default = the persona dir's name.
    pub persona: Option<String>,
    pub task_cancellation: Option<TaskCancellation>,
    pub conversation: Option<String>,
    pub turn_id: Option<String>,
    /// The turn's untrusted scratch dir: the sandbox's ONLY writable directory.
    pub workspace: Option<PathBuf>,
    pub host_paths: Option<SandboxHostPaths>,
    pub host: Arc<dyn SessionHost>,
}

/// `SessionDescriptor`: what the sandboxed child receives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionDescriptor {
    pub url: String,
    pub token: String,
    pub workspace: PathBuf,
}

impl SessionDescriptor {
    /// `JSON.stringify({ url, token, workspace })`.
    pub fn to_env_json(&self) -> String {
        json!({
            "url": self.url,
            "token": self.token,
            "workspace": self.workspace.to_string_lossy(),
        })
        .to_string()
    }
}

/// The maximum request body Bun accepts on the session server (1 MiB).
pub const MAX_REQUEST_BODY: usize = 1024 * 1024;

struct SessionState {
    workspace: PathBuf,
    persona: String,
    host_paths: SandboxHostPaths,
    conversation: Option<String>,
    turn_id: Option<String>,
    grants_public: Vec<Value>,
    broker: CapabilityBroker,
    host: Arc<dyn SessionHost>,
    task_cancellation: Option<TaskCancellation>,
    audit: Option<AuditSink>,
    internal_abort: AbortSignal,
    external_signal: Option<AbortSignal>,
    closed: AtomicBool,
    session_env: Mutex<Option<String>>,
}

impl SessionState {
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
    /// Fires when the turn is stopped or the session closes.
    fn signal(&self) -> AbortSignal {
        let turn = self.external_signal.clone().unwrap_or_default();
        AbortSignal::any([self.internal_abort.clone(), turn])
    }
    fn is_aborted(&self) -> bool {
        self.signal().is_aborted()
    }
    fn audit_event(&self, operation: &str, outcome: SecurityOutcome, started: Instant) {
        if let Some(audit) = &self.audit {
            let event = SecurityAudit {
                operation: operation.to_string(),
                grant: None,
                outcome,
                duration_ms: (started.elapsed().as_secs_f64() * 1000.0).round() as i64,
            };
            audit(&event);
        }
    }

    /// One `/operation` request body → the JSON response value, or a typed
    /// refusal (answered as 409 `{error, outcome}`).
    fn dispatch(&self, body: &Value) -> Result<Value, PolicyError> {
        let v = match body.as_object() {
            Some(v) => v,
            None => {
                return Err(PolicyError::new(
                    SecurityOutcome::Unavailable,
                    "session operation unavailable",
                ))
            }
        };
        if v.get("kind").and_then(Value::as_str) == Some("manifest") {
            return Ok(json!({
                "workspace": self.workspace.to_string_lossy(),
                "grants": self.grants_public,
            }));
        }
        if v.get("kind").and_then(Value::as_str) == Some("sandbox") {
            let command = v.get("command").and_then(Value::as_str);
            if let Some(command) = command.filter(|c| js_len(c) <= 256 * 1024) {
                let session = self.session_env.lock().ok().and_then(|g| g.clone());
                let opts = SandboxOptions {
                    timeout_ms: None,
                    stdin: None,
                    secrets: Some(self.host.sandbox_secrets()),
                    host_paths: Some(self.host_paths.clone()),
                    context: Some(SandboxContext {
                        persona: Some(self.persona.clone()),
                        conversation: self.conversation.clone(),
                        turn_id: self.turn_id.clone(),
                        session,
                    }),
                    signal: Some(self.signal()),
                    launcher: None,
                };
                let result = run_sandbox(&self.workspace, command, &opts).map_err(|_| {
                    PolicyError::new(
                        SecurityOutcome::Unavailable,
                        "session operation unavailable",
                    )
                })?;
                return Ok(result_json(&result));
            }
        }
        if v.get("kind").and_then(Value::as_str) != Some("broker") {
            return Err(PolicyError::new(
                SecurityOutcome::PolicyDenied,
                "unknown session operation",
            ));
        }
        let op = v.get("operation").and_then(Value::as_object);
        let op_kind = op.and_then(|o| o.get("kind")).and_then(Value::as_str);
        if op_kind == Some("browser") {
            let started = Instant::now();
            let mut outcome = SecurityOutcome::Allowed;
            let out = (|| {
                if self.is_closed() || self.is_aborted() {
                    return Err(PolicyError::new(
                        SecurityOutcome::PolicyDenied,
                        "browser session is closed",
                    ));
                }
                let request = op
                    .and_then(|o| o.get("request"))
                    .cloned()
                    .unwrap_or(Value::Null);
                self.host.browser_execute(&request).map_err(|e| {
                    PolicyError::new(SecurityOutcome::Unavailable, format!("browser: {e}"))
                })
            })();
            if let Err(e) = &out {
                outcome = e.outcome;
            }
            self.audit_event("browser", outcome, started);
            return out;
        }
        if op_kind == Some("task-cancel") {
            let started = Instant::now();
            let mut outcome = SecurityOutcome::Allowed;
            let out = (|| {
                let op = op.expect("op_kind came from op");
                let authority = self.task_cancellation.as_ref();
                let id_ok = op
                    .get("id")
                    .and_then(Value::as_f64)
                    .is_some_and(|n| n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_991.0);
                let id = op.get("id").and_then(Value::as_f64).map(|n| n as i64);
                let op_persona = op.get("persona");
                let denied = self.is_aborted()
                    || authority.is_none()
                    || authority.is_some_and(|a| a.persona != self.persona)
                    || !id_ok
                    || authority.zip(id).is_some_and(|(a, i)| a.id != i)
                    || match op_persona {
                        Some(Value::String(p)) => p != &self.persona,
                        _ => false,
                    };
                if denied {
                    return Err(PolicyError::new(
                        SecurityOutcome::PolicyDenied,
                        "only the originating task may be cancelled",
                    ));
                }
                let authority = authority.expect("checked above");
                match (authority.cancel)() {
                    Ok(result) => Ok(json!({ "result": result })),
                    Err(_) => Err(PolicyError::new(
                        SecurityOutcome::Unavailable,
                        "session operation unavailable",
                    )),
                }
            })();
            if let Err(e) = &out {
                outcome = e.outcome;
            }
            self.audit_event("task-cancel", outcome, started);
            return out;
        }
        // The persona's own notify and memory, on the host.
        if op_kind == Some("notify") {
            let message = op
                .and_then(|o| o.get("message"))
                .and_then(Value::as_str)
                .filter(|m| js_len(m) <= 4096);
            if let Some(message) = message {
                let args = vec![
                    "notify".to_string(),
                    "--persona".to_string(),
                    self.persona.clone(),
                    "--message".to_string(),
                    arg_text(message),
                ];
                let (code, output) = self.host.run_self(&args);
                if !notify_landed(code, &output) {
                    return Err(PolicyError::new(
                        SecurityOutcome::Unavailable,
                        "notify failed",
                    ));
                }
                return Ok(json!({ "result": { "sent": true } }));
            }
        }
        if op_kind == Some("memory-capture") {
            let text = op
                .and_then(|o| o.get("text"))
                .and_then(Value::as_str)
                .filter(|t| js_len(t) <= 8192);
            if let Some(text) = text {
                let tags: Vec<String> = op
                    .and_then(|o| o.get("tags"))
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .filter(|t| MEMORY_TAGS.contains(t))
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                let mut args = vec![
                    "memory".to_string(),
                    "capture".to_string(),
                    arg_text(text),
                    "--persona".to_string(),
                    self.persona.clone(),
                ];
                for t in &tags {
                    args.push("--tag".to_string());
                    args.push(t.clone());
                }
                let (code, _) = self.host.run_self(&args);
                if code != 0 {
                    return Err(PolicyError::new(
                        SecurityOutcome::Unavailable,
                        "memory capture failed",
                    ));
                }
                return Ok(json!({ "result": { "captured": true } }));
            }
        }
        if op_kind == Some("memory-search") {
            let query = op
                .and_then(|o| o.get("query"))
                .and_then(Value::as_str)
                .filter(|q| js_len(q) <= 1024);
            if let Some(query) = query {
                let limit = op
                    .and_then(|o| o.get("limit"))
                    .and_then(Value::as_f64)
                    .filter(|n| (1.0..=20.0).contains(n))
                    .map(|n| n.floor() as i64)
                    .unwrap_or(8);
                let args = vec![
                    "memory".to_string(),
                    "search".to_string(),
                    arg_text(query),
                    "--persona".to_string(),
                    self.persona.clone(),
                    "--limit".to_string(),
                    limit.to_string(),
                ];
                let (code, output) = self.host.run_self(&args);
                if code != 0 {
                    return Err(PolicyError::new(
                        SecurityOutcome::Unavailable,
                        "memory search failed",
                    ));
                }
                return Ok(json!({ "result": output }));
            }
        }
        let operation = op.map(|o| Value::Object(o.clone())).unwrap_or(Value::Null);
        match self.broker.execute(&operation)? {
            BrokerResult::Json(result) => Ok(json!({ "result": result })),
            BrokerResult::Archive(archive) => self.extract_archive(&archive),
        }
    }

    /// A broker-fetched archive: extraction itself is sandboxed too.
    fn extract_archive(&self, archive: &SandboxArchive) -> Result<Value, PolicyError> {
        let directory = archive.directory.as_str();
        let command = if cfg!(windows) {
            format!(
                "if not exist \"{directory}\" mkdir \"{directory}\" & tar -xzf - --strip-components=1 -C \"{directory}\""
            )
        } else {
            let quoted = directory.replace('\'', "'\\''");
            format!("mkdir -p '{quoted}' && tar -xzf - --strip-components=1 -C '{quoted}'")
        };
        let opts = SandboxOptions {
            stdin: Some(archive.bytes.clone()),
            signal: Some(self.signal()),
            ..SandboxOptions::default()
        };
        let extraction = run_sandbox(&self.workspace, &command, &opts).map_err(|_| {
            PolicyError::new(
                SecurityOutcome::Unavailable,
                "session operation unavailable",
            )
        })?;
        let mut out = Map::new();
        out.insert("directory".into(), Value::from(directory));
        if let Value::Object(m) = result_json(&extraction) {
            out.extend(m);
        }
        Ok(Value::Object(out))
    }
}

fn result_json(result: &SandboxResult) -> Value {
    json!({
        "exitCode": result.exit_code,
        "output": result.output,
        "truncated": result.truncated,
    })
}

/// JS `string.length`: UTF-16 code units.
fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// A running bounded security session: the HTTP endpoint + its workspace.
pub struct SecuritySession {
    descriptor: SessionDescriptor,
    state: Arc<SessionState>,
    listener_closed: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl SecuritySession {
    pub fn descriptor(&self) -> &SessionDescriptor {
        &self.descriptor
    }

    /// Close the session: abort, stop the server, clean the workspace.
    pub fn close(mut self) {
        self.close_inner();
    }

    fn close_inner(&mut self) {
        if self.state.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.state.internal_abort.abort();
        self.listener_closed.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        self.state.host.close();
        remove_workspace(&self.descriptor.workspace);
    }
}

impl Drop for SecuritySession {
    fn drop(&mut self) {
        self.close_inner();
    }
}

fn remove_workspace(workspace: &Path) {
    super::windows::delete_windows_profile(&workspace.to_string_lossy());
    let _ = std::fs::remove_dir_all(workspace);
}

/// `createSecuritySession`: validate the policy, prepare the workspace, start
/// the endpoint and return the descriptor + close handle.
pub fn create_security_session(options: SecuritySessionOptions) -> Result<SecuritySession, String> {
    let policy: SecurityPolicy = validate_policy(&options.policy)?;
    if !policy.enabled {
        return Err("bounded security is disabled".to_string());
    }
    let workspace = match options.workspace {
        Some(dir) => scratch_workspace(&options.persona_dir, &dir)?,
        None => {
            let root = options.persona_dir.join("sandbox");
            std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700));
            }
            let dir = root.join(format!("run-{}", random_hex(8)));
            std::fs::create_dir(&dir).map_err(|e| e.to_string())?;
            dir
        }
    };
    prepare_sandbox_tools(&workspace).map_err(|e| e.to_string())?;
    let host_paths = options.host_paths.unwrap_or_else(default_host_paths);
    let persona = options
        .persona
        .unwrap_or_else(|| persona_name(&options.persona_dir));

    let audit_for_broker: Option<AuditFn> = match &options.audit {
        Some(f) => {
            let f = Arc::clone(f);
            Some(Box::new(move |e: &SecurityAudit| f(e)))
        }
        None => None,
    };

    let secret_host = Arc::clone(&options.host);
    let mcp_host = Arc::clone(&options.host);
    let mut deps = BrokerDeps::new(move |name: &str| secret_host.secret(name));
    deps.mcp = Some(Box::new(move |server: &str, tool: &str, args: &Value| {
        mcp_host.mcp_call(server, tool, args)
    }));
    deps.fetch = options.host.fetch_fn();
    deps.audit = audit_for_broker;

    let broker = CapabilityBroker::new(&policy, deps)?;
    let grants_public = policy.grants.iter().map(public_grant).collect();

    let internal_abort = AbortSignal::new();
    options
        .host
        .session_opened(&workspace, options.conversation.as_deref(), &internal_abort);
    let state = Arc::new(SessionState {
        workspace: workspace.clone(),
        persona,
        host_paths,
        conversation: options.conversation,
        turn_id: options.turn_id,
        grants_public,
        broker,
        host: options.host,
        task_cancellation: options.task_cancellation,
        audit: options.audit,
        internal_abort,
        external_signal: options.signal,
        closed: AtomicBool::new(false),
        session_env: Mutex::new(None),
    });

    let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|e| e.to_string())?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let token = random_hex(32);
    let url = format!("http://127.0.0.1:{port}/operation");
    let descriptor = SessionDescriptor {
        url,
        token: token.clone(),
        workspace: workspace.clone(),
    };
    let env = json!({
        "url": format!("http://127.0.0.1:{port}/operation"),
        "token": token,
        "workspace": workspace.to_string_lossy(),
    })
    .to_string();
    if let Ok(mut g) = state.session_env.lock() {
        *g = Some(env);
    }

    let listener_closed = Arc::new(AtomicBool::new(false));
    let thread_state = Arc::clone(&state);
    let thread_closed = Arc::clone(&listener_closed);
    let thread_token = token;
    let thread = thread::Builder::new()
        .name("security-session".to_string())
        .spawn(crate::engine_scope::inherit_scope(move || {
            serve(listener, &thread_state, &thread_token, &thread_closed)
        }))
        .map_err(|e| e.to_string())?;

    Ok(SecuritySession {
        descriptor,
        state,
        listener_closed,
        thread: Some(thread),
    })
}

fn default_host_paths() -> SandboxHostPaths {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    match home {
        Some(h) => super::default_sandbox_host_paths(&h),
        None => SandboxHostPaths::default(),
    }
}

fn persona_name(persona_dir: &Path) -> String {
    persona_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn random_hex(bytes: usize) -> String {
    let mut out = String::with_capacity(bytes * 2);
    for _ in 0..bytes {
        let b: u8 = rand::random();
        out.push_str(&format!("{b:02x}"));
    }
    out
}

// ── HTTP endpoint ────────────────────────────────────────────────────────

/// Concurrent connection cap, as on the task endpoint: past this a new socket
/// is closed at once, so sandboxed code cannot start unbounded threads.
const MAX_CONCURRENT_CONNECTIONS: usize = 64;

/// Accept loop. Connections are served side by side, as `Bun.serve` does: a
/// sandboxed command holds its own request open for as long as it runs, and
/// the `phantombot` inside it asks this same endpoint. Ends once every request
/// has, like TypeScript's `close()`.
fn serve(listener: TcpListener, state: &Arc<SessionState>, token: &str, closed: &Arc<AtomicBool>) {
    let mut open: Vec<JoinHandle<()>> = Vec::new();
    while !closed.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                open.retain(|request| !request.is_finished());
                if open.len() >= MAX_CONCURRENT_CONNECTIONS {
                    continue;
                }
                let (state, token) = (Arc::clone(state), token.to_string());
                let request = thread::Builder::new()
                    .name("security-session-conn".to_string())
                    .spawn(crate::engine_scope::inherit_scope(move || {
                        handle_connection(stream, &state, &token)
                    }));
                if let Ok(request) = request {
                    open.push(request);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => break,
        }
    }
    for request in open {
        let _ = request.join();
    }
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Parse a raw HTTP/1.1 request from `stream` and write the response.
/// How long a client may stay silent, and how long it may leave an answer
/// unread.
const REQUEST_IDLE_LIMIT: Duration = Duration::from_secs(30);
const RESPONSE_WRITE_LIMIT: Duration = Duration::from_secs(5);
/// How often a waiting read looks whether the session closed, so an idle
/// socket does not hold the close.
const REQUEST_POLL: Duration = Duration::from_millis(200);

/// The next bytes of a request; 0 at its end. Fails once the client was silent
/// for too long or the session closed.
fn read_request(
    stream: &mut TcpStream,
    buf: &mut [u8],
    state: &SessionState,
) -> std::io::Result<usize> {
    use std::io::ErrorKind::{Interrupted, TimedOut, WouldBlock};
    let since = Instant::now();
    loop {
        match stream.read(buf) {
            Err(e)
                if matches!(e.kind(), WouldBlock | TimedOut | Interrupted)
                    && !state.is_closed()
                    && since.elapsed() < REQUEST_IDLE_LIMIT => {}
            result => return result,
        }
    }
}

fn handle_connection(mut stream: TcpStream, state: &Arc<SessionState>, token: &str) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(REQUEST_POLL));
    let _ = stream.set_write_timeout(Some(RESPONSE_WRITE_LIMIT));
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end;
    loop {
        match read_request(&mut stream, &mut tmp, state) {
            Ok(0) => return,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
                    header_end = pos + 4;
                    break;
                }
                if buf.len() > 64 * 1024 {
                    let _ = write_response(&mut stream, 413, None, b"");
                    return;
                }
            }
            Err(_) => return,
        }
    }
    let head = String::from_utf8_lossy(&buf[..header_end - 4]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split(' ');
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    let mut content_length: usize = 0;
    let mut authorization = String::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_ascii_lowercase();
            let value = value.trim();
            if name == "content-length" {
                content_length = value.parse().unwrap_or(usize::MAX);
            } else if name == "authorization" {
                authorization = value.to_string();
            }
        }
    }
    if content_length > MAX_REQUEST_BODY {
        let _ = write_response(&mut stream, 413, None, b"");
        return;
    }
    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        match read_request(&mut stream, &mut tmp, state) {
            Ok(0) => break,
            Ok(n) => body.extend_from_slice(&tmp[..n]),
            Err(_) => return,
        }
    }
    body.truncate(content_length);

    let expected = format!("Bearer {token}");
    let authorized = !state.is_closed()
        && ct_eq(authorization.as_bytes(), expected.as_bytes())
        && method == "POST"
        && target == "/operation";
    if !authorized {
        let _ = write_response(&mut stream, 403, None, b"");
        return;
    }
    let parsed: Result<Value, _> = serde_json::from_slice(&body);
    let response = match parsed {
        Ok(value) => match state.dispatch(&value) {
            Ok(v) => (200u16, Some(v)),
            Err(e) => (
                409,
                Some(json!({ "error": e.message, "outcome": e.outcome.as_str() })),
            ),
        },
        Err(_) => (
            409,
            Some(json!({
                "error": "session operation unavailable",
                "outcome": SecurityOutcome::Unavailable.as_str(),
            })),
        ),
    };
    let payload = response
        .1
        .map(|v| v.to_string().into_bytes())
        .unwrap_or_default();
    let _ = write_response(&mut stream, response.0, Some("application/json"), &payload);
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn write_response(
    stream: &mut TcpStream,
    status: u16,
    content_type: Option<&str>,
    body: &[u8],
) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        403 => "Forbidden",
        409 => "Conflict",
        413 => "Payload Too Large",
        _ => "Error",
    };
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if let Some(ct) = content_type {
        head.push_str(&format!("Content-Type: {ct}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct FakeHost {
        calls: Mutex<Vec<Vec<String>>>,
        result: Mutex<(i32, String)>,
        browser: Mutex<Result<Value, String>>,
    }

    impl FakeHost {
        fn new() -> Self {
            FakeHost {
                calls: Mutex::new(Vec::new()),
                result: Mutex::new((0, String::new())),
                browser: Mutex::new(Err("browser unavailable".to_string())),
            }
        }
        fn set_result(&self, code: i32, output: &str) {
            *self.result.lock().unwrap() = (code, output.to_string());
        }
        fn calls(&self) -> Vec<Vec<String>> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl SessionHost for FakeHost {
        fn run_self(&self, args: &[String]) -> (i32, String) {
            self.calls.lock().unwrap().push(args.to_vec());
            self.result.lock().unwrap().clone()
        }
        fn browser_execute(&self, _request: &Value) -> Result<Value, String> {
            self.browser.lock().unwrap().clone()
        }
    }

    fn policy_value() -> Value {
        json!({ "version": 1, "enabled": true, "grants": [] })
    }

    fn open(persona: &Path, host: Arc<FakeHost>) -> SecuritySession {
        create_security_session(SecuritySessionOptions {
            persona_dir: persona.to_path_buf(),
            policy: policy_value(),
            signal: None,
            audit: None,
            persona: None,
            task_cancellation: None,
            conversation: None,
            turn_id: None,
            workspace: None,
            host_paths: Some(SandboxHostPaths::default()),
            host,
        })
        .expect("session opens")
    }

    fn post(session: &SecuritySession, raw: &str) -> (u16, String) {
        let port: u16 = session
            .descriptor()
            .url
            .rsplit(':')
            .next()
            .unwrap()
            .split('/')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.write_all(raw.as_bytes()).unwrap();
        stream.flush().unwrap();
        let mut out = String::new();
        stream.read_to_string(&mut out).unwrap();
        let (head, body) = out.split_once("\r\n\r\n").unwrap();
        let status: u16 = head.split(' ').nth(1).unwrap().parse().unwrap();
        (status, body.to_string())
    }

    fn request(
        session: &SecuritySession,
        token: &str,
        method: &str,
        path: &str,
        body: &str,
    ) -> (u16, String) {
        let raw = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        post(session, &raw)
    }

    #[test]
    fn arg_text_prefixes_a_leading_dash() {
        assert_eq!(arg_text("hello"), "hello");
        assert_eq!(arg_text("--version"), " --version");
    }

    #[test]
    fn notify_summary_parses_and_gates_delivery() {
        let line = "notify: persona=omar channels=[telegram, phantomchat] telegram(text=1 voice=0) phantomchat(text=2)\n";
        assert_eq!(notify_summary_delivered(line), Some(3));
        assert_eq!(notify_summary_delivered("no summary here"), None);
        assert_eq!(
            notify_summary_delivered("notify: persona=omar channels=[telegram] telegram(text=0 voice=0) phantomchat(text=0)"),
            Some(0)
        );
        assert!(notify_landed(0, ""));
        assert!(notify_landed(1, line));
        assert!(!notify_landed(1, "killed"));
    }

    #[test]
    fn scratch_workspace_only_accepts_a_fresh_untrusted_dir() {
        let root = tempfile::tempdir().unwrap();
        let persona = root.path().join("omar");
        let fresh = persona.join("scratch").join("untrusted").join("turn-1");
        std::fs::create_dir_all(&fresh).unwrap();
        assert_eq!(
            scratch_workspace(&persona, &fresh).unwrap(),
            std::fs::canonicalize(&fresh).unwrap()
        );
        // Non-empty is refused.
        std::fs::write(fresh.join("f.txt"), "x").unwrap();
        assert_eq!(
            scratch_workspace(&persona, &fresh).unwrap_err(),
            "sandbox workspace not empty"
        );
        // The root itself is refused.
        assert_eq!(
            scratch_workspace(&persona, &persona.join("scratch").join("untrusted")).unwrap_err(),
            "sandbox workspace must be untrusted scratch"
        );
        // Anything outside untrusted scratch is refused.
        let outside = root.path().join("elsewhere");
        std::fs::create_dir_all(&outside).unwrap();
        assert_eq!(
            scratch_workspace(&persona, &outside).unwrap_err(),
            "sandbox workspace must be untrusted scratch"
        );
    }

    #[test]
    fn manifest_and_auth_over_http() {
        let root = tempfile::tempdir().unwrap();
        let persona = root.path().join("omar");
        std::fs::create_dir_all(&persona).unwrap();
        let host = Arc::new(FakeHost::new());
        let session = open(&persona, Arc::clone(&host));
        let token = session.descriptor().token.clone();
        let workspace = session
            .descriptor()
            .workspace
            .to_string_lossy()
            .into_owned();

        let (status, body) = request(
            &session,
            &token,
            "POST",
            "/operation",
            r#"{"kind":"manifest"}"#,
        );
        assert_eq!(status, 200);
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["workspace"], workspace.as_str());
        assert_eq!(v["grants"], json!([]));

        // Wrong token, wrong method and wrong path are all 403 with no body.
        let (status, body) = request(
            &session,
            "nope",
            "POST",
            "/operation",
            r#"{"kind":"manifest"}"#,
        );
        assert_eq!((status, body.as_str()), (403, ""));
        let (status, _) = request(
            &session,
            &token,
            "GET",
            "/operation",
            r#"{"kind":"manifest"}"#,
        );
        assert_eq!(status, 403);
        let (status, _) = request(&session, &token, "POST", "/other", r#"{"kind":"manifest"}"#);
        assert_eq!(status, 403);

        // Unknown operation kind is a policy refusal.
        let (status, body) = request(
            &session,
            &token,
            "POST",
            "/operation",
            r#"{"kind":"surprise"}"#,
        );
        assert_eq!(status, 409);
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["outcome"], "policy_denied");
        assert_eq!(v["error"], "unknown session operation");

        // Malformed JSON is unavailable, never a crash.
        let (status, body) = request(&session, &token, "POST", "/operation", "{oops");
        assert_eq!(status, 409);
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["outcome"], "unavailable");

        let ws = session.descriptor().workspace.clone();
        session.close();
        assert!(!ws.exists(), "close removes the private workspace");
    }

    #[test]
    fn browser_and_task_cancel_are_gated() {
        let root = tempfile::tempdir().unwrap();
        let persona = root.path().join("omar");
        std::fs::create_dir_all(&persona).unwrap();
        let host = Arc::new(FakeHost::new());
        let session = open(&persona, Arc::clone(&host));
        let token = session.descriptor().token.clone();

        let (status, body) = request(
            &session,
            &token,
            "POST",
            "/operation",
            r#"{"kind":"broker","operation":{"kind":"browser","request":{"action":"list"}}}"#,
        );
        assert_eq!(status, 409);
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["outcome"], "unavailable");
        assert_eq!(v["error"], "browser: browser unavailable");

        // The browser's own body is the reply: the image is not nested.
        let page = json!({ "result": { "path": "/s.png" }, "image": { "data": "AA==", "mimeType": "image/png" } });
        *host.browser.lock().unwrap() = Ok(page.clone());
        let (status, body) = request(
            &session,
            &token,
            "POST",
            "/operation",
            r#"{"kind":"broker","operation":{"kind":"browser","request":{"action":"screenshot"}}}"#,
        );
        assert_eq!(status, 200);
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), page);

        // No task authority: cancel is denied.
        let (status, body) = request(
            &session,
            &token,
            "POST",
            "/operation",
            r#"{"kind":"broker","operation":{"kind":"task-cancel","id":7}}"#,
        );
        assert_eq!(status, 409);
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["outcome"], "policy_denied");
        assert_eq!(v["error"], "only the originating task may be cancelled");
        session.close();
    }

    #[test]
    fn task_cancel_authority_checks_id_and_persona() {
        let root = tempfile::tempdir().unwrap();
        let persona = root.path().join("omar");
        std::fs::create_dir_all(&persona).unwrap();
        let host = Arc::new(FakeHost::new());
        let session = create_security_session(SecuritySessionOptions {
            persona_dir: persona.clone(),
            policy: policy_value(),
            signal: None,
            audit: None,
            persona: Some("omar".to_string()),
            task_cancellation: Some(TaskCancellation {
                id: 42,
                persona: "omar".to_string(),
                cancel: Arc::new(|| Ok(json!({ "cancelled": true }))),
            }),
            conversation: None,
            turn_id: None,
            workspace: None,
            host_paths: Some(SandboxHostPaths::default()),
            host,
        })
        .unwrap();
        let token = session.descriptor().token.clone();

        let (status, body) = request(
            &session,
            &token,
            "POST",
            "/operation",
            r#"{"kind":"broker","operation":{"kind":"task-cancel","id":42,"persona":"omar"}}"#,
        );
        assert_eq!(status, 200);
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["result"]["cancelled"], true);

        // Wrong id or a foreign persona is denied.
        let (status, _) = request(
            &session,
            &token,
            "POST",
            "/operation",
            r#"{"kind":"broker","operation":{"kind":"task-cancel","id":41}}"#,
        );
        assert_eq!(status, 409);
        let (status, _) = request(
            &session,
            &token,
            "POST",
            "/operation",
            r#"{"kind":"broker","operation":{"kind":"task-cancel","id":42,"persona":"robbie"}}"#,
        );
        assert_eq!(status, 409);
        session.close();
    }

    #[test]
    fn notify_and_memory_run_on_the_host_with_fixed_argv() {
        let root = tempfile::tempdir().unwrap();
        let persona = root.path().join("omar");
        std::fs::create_dir_all(&persona).unwrap();
        let host = Arc::new(FakeHost::new());
        let session = open(&persona, Arc::clone(&host));
        let token = session.descriptor().token.clone();

        // notify: leading dash is neutralised, success is {sent:true}.
        let (status, body) = request(
            &session,
            &token,
            "POST",
            "/operation",
            r#"{"kind":"broker","operation":{"kind":"notify","message":"--help"}}"#,
        );
        assert_eq!(status, 200);
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["result"]["sent"],
            true
        );
        assert_eq!(
            host.calls()[0],
            vec!["notify", "--persona", "omar", "--message", " --help"]
        );

        // Failed notify with no summary is unavailable.
        host.set_result(1, "killed");
        let (status, body) = request(
            &session,
            &token,
            "POST",
            "/operation",
            r#"{"kind":"broker","operation":{"kind":"notify","message":"hi"}}"#,
        );
        assert_eq!(status, 409);
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["error"],
            "notify failed"
        );

        // A timed-out notify that still printed a delivery summary landed.
        host.set_result(
            1,
            "notify: persona=omar channels=[telegram] telegram(text=1 voice=0) phantomchat(text=0)\n",
        );
        let (status, _) = request(
            &session,
            &token,
            "POST",
            "/operation",
            r#"{"kind":"broker","operation":{"kind":"notify","message":"hi"}}"#,
        );
        assert_eq!(status, 200);

        // memory-capture keeps only known tags.
        host.set_result(0, "");
        let (status, body) = request(
            &session,
            &token,
            "POST",
            "/operation",
            r#"{"kind":"broker","operation":{"kind":"memory-capture","text":"note","tags":["lesson","bogus","decision"]}}"#,
        );
        assert_eq!(status, 200);
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["result"]["captured"],
            true
        );
        assert_eq!(
            host.calls().last().unwrap(),
            &vec![
                "memory".to_string(),
                "capture".to_string(),
                "note".to_string(),
                "--persona".to_string(),
                "omar".to_string(),
                "--tag".to_string(),
                "lesson".to_string(),
                "--tag".to_string(),
                "decision".to_string()
            ]
        );

        // memory-search clamps an out-of-range limit back to 8.
        host.set_result(0, "[]");
        let (status, body) = request(
            &session,
            &token,
            "POST",
            "/operation",
            r#"{"kind":"broker","operation":{"kind":"memory-search","query":"rust","limit":50}}"#,
        );
        assert_eq!(status, 200);
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["result"],
            "[]"
        );
        assert_eq!(
            host.calls().last().unwrap(),
            &vec![
                "memory".to_string(),
                "search".to_string(),
                "rust".to_string(),
                "--persona".to_string(),
                "omar".to_string(),
                "--limit".to_string(),
                "8".to_string()
            ]
        );
        session.close();
    }

    #[test]
    fn disabled_policy_refuses_to_open_a_session() {
        let root = tempfile::tempdir().unwrap();
        let persona = root.path().join("omar");
        std::fs::create_dir_all(&persona).unwrap();
        let host = Arc::new(FakeHost::new());
        let err = create_security_session(SecuritySessionOptions {
            persona_dir: persona,
            policy: json!({ "version": 1, "enabled": false, "grants": [] }),
            signal: None,
            audit: None,
            persona: None,
            task_cancellation: None,
            conversation: None,
            turn_id: None,
            workspace: None,
            host_paths: Some(SandboxHostPaths::default()),
            host,
        })
        .err()
        .unwrap();
        assert_eq!(err, "bounded security is disabled");
    }

    #[test]
    fn descriptor_env_json_carries_url_token_and_workspace() {
        let d = SessionDescriptor {
            url: "http://127.0.0.1:1234/operation".to_string(),
            token: "abc".to_string(),
            workspace: PathBuf::from("/w"),
        };
        let v: Value = serde_json::from_str(&d.to_env_json()).unwrap();
        assert_eq!(v["url"], "http://127.0.0.1:1234/operation");
        assert_eq!(v["token"], "abc");
        assert_eq!(v["workspace"], "/w");
    }
}

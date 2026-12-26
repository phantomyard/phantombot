//! The live MCP transport host: [`McpTransportHost`] over a real stdio child
//! and real streamable HTTP.
//!
//! `src/mcp/client.ts` delegates every transport frame to
//! `@modelcontextprotocol/sdk`'s `Client` + `StdioClientTransport` +
//! `StreamableHTTPClientTransport`. Rust has no such dependency, so this module
//! is that client: the JSON-RPC 2.0 `initialize` handshake, `tools/list`,
//! `tools/call` and `close` over the two transports the registry knows, wired
//! through [`McpClient`] so [`crate::mcp_client::connect_server`] and the hub do
//! not care which one answered.
//!
//! Deliberate divergences from the SDK, noted for parity review:
//! - OAuth: the SDK runs PKCE / metadata discovery / DCR / refresh inside the
//!   transport. Here an `oauth` server connects with the access token already
//!   stored in the vault (`<tokenRef>` row, written by `mcp login`) as
//!   `Authorization: Bearer …`; without one, or on HTTP 401/403, the connect
//!   fails as unauthorized so [`crate::mcp_client::connect_server`] surfaces
//!   the actionable `mcp login` message. No refresh happens mid-connection.
//! - `tools/list` reads one page (`client.listTools()` sends no cursor either).
//! - An SSE response is read chunk by chunk: reading stops as soon as a
//!   complete event carrying the awaited JSON-RPC response has arrived (the
//!   SDK aborts the stream at the same point), so a server that leaves the
//!   stream open after its response does not stall the request.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::js;
use crate::mcp_client::{
    call_server_tool, client_version, connect_server, list_server_tools, ConnectOptions,
    HttpAuthConfig, McpClient, McpTransportHost, RawListToolsResult, RawTool, StdioConfig,
    TransportError, CLIENT_NAME,
};
use crate::mcp_hub::{McpConnection, McpConnector, McpToolInfo};
use crate::mcp_registry::{McpServerEntry, SecretLookup};

/// The protocol revision the client asks for during `initialize`
/// (`LATEST_PROTOCOL_VERSION` in `@modelcontextprotocol/sdk@1.30.0`).
pub const PROTOCOL_VERSION: &str = "2025-11-25";

/// The revisions the SDK accepts back (`SUPPORTED_PROTOCOL_VERSIONS`).
pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &[
    PROTOCOL_VERSION,
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
    "2024-10-07",
];

/// `Client.connect`'s check of the `initialize` reply's `protocolVersion`.
fn negotiated_protocol(result: &Value) -> Result<String, String> {
    match result.get("protocolVersion").and_then(Value::as_str) {
        Some(v) if SUPPORTED_PROTOCOL_VERSIONS.contains(&v) => Ok(v.to_string()),
        Some(v) => Err(format!("Server's protocol version is not supported: {v}")),
        None => Err("Server sent invalid initialize result: missing protocolVersion".to_string()),
    }
}

/// The SDK's default per-request timeout (`DEFAULT_REQUEST_TIMEOUT_MSEC`).
pub const DEFAULT_REQUEST_TIMEOUT_MS: u64 = 60_000;

/// The hub's own request-timeout wording (`McpTransport`'s JSON-RPC clock).
/// The transport returns it whenever a wait ran out, and `probeMcpServer`
/// reports a deadline overrun in the screen's own `no answer` wording.
pub const REQUEST_TIMED_OUT: &str = "MCP error -32001: Request timed out";

/// The `initialize` params (`Client.connect`).
fn initialize_params() -> Value {
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "capabilities": {},
        "clientInfo": { "name": CLIENT_NAME, "version": client_version() },
    })
}

/// `McpError` message for a JSON-RPC error object (`MCP error <code>: <message>`).
fn jsonrpc_error_message(error: &Value) -> String {
    let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("unknown error");
    format!("MCP error {code}: {message}")
}

/// True for a JSON-RPC response (has `id`, no `method`).
fn is_response(v: &Value) -> bool {
    v.get("id").is_some() && v.get("method").is_none()
}

/// The `result` of a JSON-RPC response message, or its error as a string.
fn response_result(v: &Value) -> Result<Value, String> {
    if let Some(error) = v.get("error") {
        return Err(jsonrpc_error_message(error));
    }
    Ok(v.get("result").cloned().unwrap_or(Value::Null))
}

/// `RawListToolsResult` from a `tools/list` result object.
fn list_tools_result(result: &Value) -> RawListToolsResult {
    let tools = result.get("tools").and_then(Value::as_array).map(|arr| {
        arr.iter()
            .filter_map(|t| {
                let name = t.get("name").and_then(Value::as_str)?;
                Some(RawTool {
                    name: name.to_string(),
                    description: t
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    input_schema: t.get("inputSchema").cloned(),
                })
            })
            .collect()
    });
    RawListToolsResult { tools }
}

/// Split an SSE body into the JSON messages its `data:` frames carry.
fn sse_messages(text: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let mut data: Vec<String> = Vec::new();
    let flush = |data: &mut Vec<String>, out: &mut Vec<Value>| {
        if data.is_empty() {
            return;
        }
        let joined = data.join("\n");
        data.clear();
        if let Ok(v) = serde_json::from_str::<Value>(&joined) {
            out.push(v);
        }
    };
    for line in text.lines() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() {
            flush(&mut data, &mut out);
            continue;
        }
        if let Some(rest) = line.strip_prefix("data:") {
            let value = rest.strip_prefix(' ').unwrap_or(rest);
            data.push(value.to_string());
        }
        // `event:`, `id:`, `retry:` and comment lines carry no payload.
    }
    flush(&mut data, &mut out);
    out
}

// ── stdio ──────────────────────────────────────────────────────────────────

/// A connected stdio child (`StdioClientTransport` + `Client`).
struct StdioMcpClient {
    child: Child,
    stdin: Arc<Mutex<ChildStdin>>,
    rx: Receiver<Value>,
    next_id: i64,
    timeout: Duration,
    /// One absolute deadline for every wait on the connection (the probe's
    /// whole call): each receive gets only the time left, so a server that
    /// keeps chatting cannot stretch the call past it.
    deadline: Option<Instant>,
}

impl StdioMcpClient {
    /// How long the next receive may wait: the remaining deadline when one is
    /// set, else the per-request timeout.
    fn wait_budget(&self) -> Duration {
        match self.deadline {
            Some(deadline) => deadline.saturating_duration_since(Instant::now()),
            None => self.timeout,
        }
    }

    fn write_message(&mut self, message: &Value) -> Result<(), String> {
        let mut line = serde_json::to_string(message).map_err(|e| e.to_string())?;
        line.push('\n');
        let mut stdin = self
            .stdin
            .lock()
            .map_err(|_| "stdio write lock poisoned".to_string())?;
        stdin
            .write_all(line.as_bytes())
            .and_then(|_| stdin.flush())
            .map_err(|e| format!("stdio write failed: {e}"))
    }

    /// Send a request and wait for the response with its id.
    fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.next_id += 1;
        let id = self.next_id;
        let mut message = Map::new();
        message.insert("jsonrpc".into(), json!("2.0"));
        message.insert("id".into(), json!(id));
        message.insert("method".into(), json!(method));
        if !params.is_null() {
            message.insert("params".into(), params);
        }
        self.write_message(&Value::Object(message))?;
        loop {
            let wait = self.wait_budget();
            if self.deadline.is_some() && wait.is_zero() {
                return Err(REQUEST_TIMED_OUT.to_string());
            }
            match self.rx.recv_timeout(wait) {
                Ok(v) => {
                    if v.get("id").and_then(Value::as_i64) != Some(id) {
                        continue;
                    }
                    return response_result(&v);
                }
                Err(RecvTimeoutError::Timeout) => return Err(REQUEST_TIMED_OUT.to_string()),
                Err(RecvTimeoutError::Disconnected) => {
                    return Err("MCP error -32000: Connection closed".to_string())
                }
            }
        }
    }

    fn notify(&mut self, method: &str) -> Result<(), String> {
        let message = json!({ "jsonrpc": "2.0", "method": method });
        self.write_message(&message)
    }
}

impl McpClient for StdioMcpClient {
    fn list_tools(&mut self) -> Result<RawListToolsResult, String> {
        let result = self.request("tools/list", Value::Null)?;
        Ok(list_tools_result(&result))
    }

    fn call_tool(&mut self, tool_name: &str, args: &Map<String, Value>) -> Result<Value, String> {
        self.request(
            "tools/call",
            json!({ "name": tool_name, "arguments": Value::Object(args.clone()) }),
        )
    }

    fn close(&mut self) -> Result<(), String> {
        let _ = self.child.kill();
        let _ = self.child.wait();
        Ok(())
    }
}

impl Drop for StdioMcpClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ── streamable HTTP ────────────────────────────────────────────────────────

/// Read an SSE body chunk by chunk. With an expected response id, stop as soon
/// as a complete event carrying that JSON-RPC response has been parsed (the
/// SDK aborts the stream right after the response it awaited); without one,
/// read to the end.
async fn read_sse_body(mut res: reqwest::Response, want_id: Option<i64>) -> Result<String, String> {
    let mut text = String::new();
    while let Some(chunk) = res
        .chunk()
        .await
        .map_err(|e| format!("HTTP response read failed: {e}"))?
    {
        text.push_str(&String::from_utf8_lossy(&chunk));
        if let Some(id) = want_id {
            if sse_messages(&text)
                .iter()
                .any(|m| is_response(m) && m.get("id").and_then(Value::as_i64) == Some(id))
            {
                break;
            }
        }
    }
    Ok(text)
}

/// A connected streamable HTTP endpoint (`StreamableHTTPClientTransport`).
struct HttpMcpClient {
    url: String,
    /// Extra request headers (static header auth or the OAuth bearer).
    headers: BTreeMap<String, String>,
    session_id: Option<String>,
    protocol_version: Option<String>,
    next_id: i64,
    client: reqwest::Client,
    rt: tokio::runtime::Runtime,
    /// One absolute deadline for every request on the connection (the probe's
    /// whole call): each POST gets only the time left and a timeout is the
    /// hub's own [`REQUEST_TIMED_OUT`] wording, on either phase.
    deadline: Option<Instant>,
}

impl HttpMcpClient {
    fn new(
        url: &str,
        headers: BTreeMap<String, String>,
        timeout_ms: u64,
        deadline: Option<Instant>,
    ) -> Result<Self, TransportError> {
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            #[allow(deprecated)]
            let _ = rustls::crypto::ring::default_provider().install_default();
        }
        let timeout = Duration::from_millis(timeout_ms);
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .user_agent(format!("phantombot/{}", crate::version::VERSION))
            .build()
            .map_err(|e| TransportError::new(e.to_string()))?;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| TransportError::new(e.to_string()))?;
        Ok(HttpMcpClient {
            url: url.to_string(),
            headers,
            session_id: None,
            protocol_version: None,
            next_id: 0,
            client,
            rt,
            deadline,
        })
    }

    /// One POST of `body` with the transport's headers; returns
    /// `(status, content-type, text, session-id)`. With `want_id`, a
    /// `text/event-stream` body is read chunk by chunk and the read stops as
    /// soon as a complete event carries the JSON-RPC response for `want_id`.
    fn post(
        &mut self,
        body: String,
        want_id: Option<i64>,
    ) -> Result<(u16, String, String, Option<String>), TransportError> {
        let client = self.client.clone();
        let url = self.url.clone();
        let headers = self.headers.clone();
        let session = self.session_id.clone();
        let protocol = self.protocol_version.clone();
        let deadline_at = match self.deadline {
            Some(deadline) => {
                if deadline <= Instant::now() {
                    return Err(TransportError::new(REQUEST_TIMED_OUT));
                }
                Some(tokio::time::Instant::from_std(deadline))
            }
            None => None,
        };
        let outcome = self.rt.block_on(async move {
            let fut = async move {
                let mut request = client
                    .post(&url)
                    .header("content-type", "application/json")
                    .header("accept", "application/json, text/event-stream")
                    .body(body);
                for (name, value) in &headers {
                    request = request.header(name.as_str(), value.as_str());
                }
                if let Some(s) = &session {
                    request = request.header("mcp-session-id", s.as_str());
                }
                if let Some(v) = &protocol {
                    request = request.header("mcp-protocol-version", v.as_str());
                }
                let res = request
                    .send()
                    .await
                    .map_err(|e| format!("HTTP request failed: {e}"))?;
                let status = res.status().as_u16();
                let content_type = res
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let session_id = res
                    .headers()
                    .get("mcp-session-id")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                let text = if content_type.contains("text/event-stream") {
                    read_sse_body(res, want_id).await?
                } else {
                    res.text()
                        .await
                        .map_err(|e| format!("HTTP response read failed: {e}"))?
                };
                Ok::<(u16, String, String, Option<String>), String>((
                    status,
                    content_type,
                    text,
                    session_id,
                ))
            };
            match deadline_at {
                Some(at) => match tokio::time::timeout_at(at, fut).await {
                    Ok(outcome) => outcome,
                    Err(_) => Err(REQUEST_TIMED_OUT.to_string()),
                },
                None => fut.await,
            }
        });
        let (status, content_type, text, session_id) = outcome.map_err(TransportError::new)?;
        if let Some(s) = session_id {
            self.session_id = Some(s);
        }
        Ok((status, content_type, text, self.session_id.clone()))
    }

    fn status_error(status: u16, text: &str) -> TransportError {
        let body = js::trim(text);
        let snippet: String = body.chars().take(300).collect();
        if status == 401 || status == 403 {
            return TransportError::unauthorized(if snippet.is_empty() {
                format!("HTTP {status} Unauthorized")
            } else {
                format!("HTTP {status} Unauthorized: {snippet}")
            });
        }
        TransportError::new(if snippet.is_empty() {
            format!("HTTP {status}")
        } else {
            format!("HTTP {status}: {snippet}")
        })
    }

    /// Send a JSON-RPC request and return its `result`.
    fn rpc(&mut self, method: &str, params: Value) -> Result<Value, TransportError> {
        self.next_id += 1;
        let id = self.next_id;
        let mut message = Map::new();
        message.insert("jsonrpc".into(), json!("2.0"));
        message.insert("id".into(), json!(id));
        message.insert("method".into(), json!(method));
        if !params.is_null() {
            message.insert("params".into(), params);
        }
        let body = Value::Object(message).to_string();
        let (status, content_type, text, _) = self.post(body, Some(id))?;
        if !(200..300).contains(&status) {
            return Err(Self::status_error(status, &text));
        }
        let response = if content_type.contains("text/event-stream") {
            sse_messages(&text)
                .into_iter()
                .find(|m| is_response(m) && m.get("id").and_then(Value::as_i64) == Some(id))
                .ok_or_else(|| {
                    TransportError::new(format!(
                        "MCP error: no response to '{method}' in the event stream"
                    ))
                })?
        } else {
            let v: Value = serde_json::from_str(&text)
                .map_err(|e| TransportError::new(format!("non-JSON response ({status}): {e}")))?;
            if !is_response(&v) {
                return Err(TransportError::new(format!(
                    "unexpected JSON-RPC message for '{method}'"
                )));
            }
            v
        };
        response_result(&response).map_err(TransportError::new)
    }

    /// Send a JSON-RPC notification (no id, no response body expected).
    fn notify(&mut self, method: &str) -> Result<(), TransportError> {
        let message = json!({ "jsonrpc": "2.0", "method": method });
        let (status, _content_type, text, _) = self.post(message.to_string(), None)?;
        if !(200..300).contains(&status) {
            return Err(Self::status_error(status, &text));
        }
        Ok(())
    }
}

impl McpClient for HttpMcpClient {
    fn list_tools(&mut self) -> Result<RawListToolsResult, String> {
        let result = self.rpc("tools/list", Value::Null).map_err(|e| e.message)?;
        Ok(list_tools_result(&result))
    }

    fn call_tool(&mut self, tool_name: &str, args: &Map<String, Value>) -> Result<Value, String> {
        self.rpc(
            "tools/call",
            json!({ "name": tool_name, "arguments": Value::Object(args.clone()) }),
        )
        .map_err(|e| e.message)
    }

    fn close(&mut self) -> Result<(), String> {
        let Some(session) = self.session_id.clone() else {
            return Ok(());
        };
        let client = self.client.clone();
        let url = self.url.clone();
        let headers = self.headers.clone();
        let protocol = self.protocol_version.clone();
        let _ = self.rt.block_on(async move {
            let mut request = client
                .delete(&url)
                .header("mcp-session-id", session.as_str());
            for (name, value) in &headers {
                request = request.header(name.as_str(), value.as_str());
            }
            if let Some(v) = &protocol {
                request = request.header("mcp-protocol-version", v.as_str());
            }
            request.send().await
        });
        self.session_id = None;
        Ok(())
    }
}

// ── the host ───────────────────────────────────────────────────────────────

/// Reads the stored OAuth tokens JSON for a `tokenRef` stem (the vault row
/// `<tokenRef>`).
pub type OAuthTokenLookup = Box<dyn Fn(&str) -> Option<String>>;

/// The live [`McpTransportHost`]: a real stdio child and real streamable HTTP.
#[derive(Default)]
pub struct LiveMcpTransportHost {
    /// Per-request timeout; [`DEFAULT_REQUEST_TIMEOUT_MS`] when `None`.
    pub request_timeout_ms: Option<u64>,
    /// One absolute deadline for a whole probe (`LiveMcpProber`): every wait
    /// on the connection gets only the time left.
    pub deadline: Option<Instant>,
    /// Without a lookup an `oauth` server is unauthorized at connect.
    pub oauth_tokens: Option<OAuthTokenLookup>,
}

impl LiveMcpTransportHost {
    pub fn new() -> Self {
        Self::default()
    }

    /// The production host: `oauth` token lookups read the persona vault row
    /// named by `<tokenRef>` (the `OAuthTokens` JSON `mcp login` stores).
    pub fn with_vault(vault: Rc<crate::vault::store::Vault>) -> Self {
        LiveMcpTransportHost {
            request_timeout_ms: None,
            deadline: None,
            oauth_tokens: Some(Box::new(move |token_ref: &str| {
                SecretLookup::get(vault.as_ref(), token_ref)
            })),
        }
    }

    fn timeout_ms(&self) -> u64 {
        self.request_timeout_ms
            .filter(|ms| *ms > 0)
            .unwrap_or(DEFAULT_REQUEST_TIMEOUT_MS)
    }

    /// The `access_token` stored under `<tokenRef>` (the vault OAuth tokens row).
    fn oauth_access_token(&self, token_ref: &str) -> Option<String> {
        let lookup = self.oauth_tokens.as_ref()?;
        let raw = lookup(token_ref)?;
        let v: Value = serde_json::from_str(&raw).ok()?;
        v.get("access_token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }
}

impl McpTransportHost for LiveMcpTransportHost {
    fn connect_stdio(
        &mut self,
        config: &StdioConfig,
    ) -> Result<Box<dyn McpClient>, TransportError> {
        let timeout_ms = self.timeout_ms();
        let mut command = Command::new(&config.command);
        command.args(&config.args);
        command.env_clear();
        for (name, value) in &config.env {
            command.env(name, value);
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if config.stderr_pipe {
                Stdio::piped()
            } else {
                Stdio::null()
            });
        let mut child = command.spawn().map_err(|e| {
            TransportError::new(format!("failed to spawn '{}': {e}", config.command))
        })?;
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            return Err(TransportError::new("stdio child has no stdout"));
        };
        let Some(stdin) = child.stdin.take() else {
            let _ = child.kill();
            return Err(TransportError::new("stdio child has no stdin"));
        };
        // Drain stderr so a chatty server can never block on a full pipe.
        if let Some(stderr) = child.stderr.take() {
            thread::spawn(move || {
                let reader = BufReader::new(stderr);
                for line in reader.lines() {
                    if line.is_err() {
                        break;
                    }
                }
            });
        }
        let (tx, rx) = mpsc::channel::<Value>();
        thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                let Ok(line) = line else { break };
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                    if tx.send(v).is_err() {
                        break;
                    }
                }
            }
        });
        let mut client = StdioMcpClient {
            child,
            stdin: Arc::new(Mutex::new(stdin)),
            rx,
            next_id: 0,
            timeout: Duration::from_millis(timeout_ms),
            deadline: self.deadline,
        };
        let initialized = match client.request("initialize", initialize_params()) {
            Ok(result) => result,
            Err(message) => {
                let _ = client.close();
                return Err(TransportError::new(message));
            }
        };
        if let Err(message) = negotiated_protocol(&initialized) {
            let _ = client.close();
            return Err(TransportError::new(message));
        }
        if let Err(message) = client.notify("notifications/initialized") {
            let _ = client.close();
            return Err(TransportError::new(message));
        }
        Ok(Box::new(client))
    }

    fn connect_http(
        &mut self,
        url: &str,
        auth: &HttpAuthConfig,
    ) -> Result<Box<dyn McpClient>, TransportError> {
        let mut headers: BTreeMap<String, String> = BTreeMap::new();
        match auth {
            HttpAuthConfig::None => {}
            HttpAuthConfig::Header { headers: given } => {
                headers.extend(given.iter().map(|(k, v)| (k.clone(), v.clone())));
            }
            HttpAuthConfig::OAuth(config) => {
                let token = self.oauth_access_token(&config.token_ref).ok_or_else(|| {
                    TransportError::unauthorized(
                        "OAuth access token missing — run: phantombot mcp login".to_string(),
                    )
                })?;
                headers.insert("authorization".to_string(), format!("Bearer {token}"));
            }
        }
        let mut client = HttpMcpClient::new(url, headers, self.timeout_ms(), self.deadline)?;
        let result = client.rpc("initialize", initialize_params())?;
        let negotiated = negotiated_protocol(&result).map_err(TransportError::new)?;
        client.protocol_version = Some(negotiated);
        client.notify("notifications/initialized")?;
        Ok(Box::new(client))
    }
}

// ── the connector the hub drives ────────────────────────────────────────────

impl SecretLookup for crate::vault::store::Vault {
    /// A row that fails to decrypt is not a value (same as an unreadable entry
    /// in `native_key_copy`); a missing row is `None`.
    fn get(&self, name: &str) -> Option<String> {
        crate::vault::store::Vault::get(self, name)
            .ok()
            .flatten()
            .and_then(|r| r.ok())
    }
}

impl SecretLookup for Rc<crate::vault::store::Vault> {
    fn get(&self, name: &str) -> Option<String> {
        SecretLookup::get(self.as_ref(), name)
    }
}

/// One open [`McpClient`] seen as a hub connection.
struct ClientConnection(Box<dyn McpClient>);

impl McpConnection for ClientConnection {
    fn list_tools(&mut self) -> Result<Vec<McpToolInfo>, String> {
        list_server_tools(self.0.as_mut()).map(|tools| {
            tools
                .into_iter()
                .map(|t| McpToolInfo {
                    name: t.name,
                    description: t.description,
                    input_schema: t.input_schema,
                })
                .collect()
        })
    }

    fn call_tool(&mut self, tool_name: &str, args: &Map<String, Value>) -> Result<Value, String> {
        call_server_tool(self.0.as_mut(), tool_name, args)
    }

    fn close(&mut self) -> Result<(), String> {
        self.0.close()
    }
}

/// The production [`McpConnector`]: the persona's vault resolves secrets and
/// [`LiveMcpTransportHost`] opens the transport (`connectServer(serverId,
/// entry, { vault })` in `src/cli/mcp.ts`'s `withHub`).
pub struct LiveMcpConnector<V: SecretLookup> {
    pub host: LiveMcpTransportHost,
    pub vault: V,
}

impl<V: SecretLookup> LiveMcpConnector<V> {
    pub fn new(host: LiveMcpTransportHost, vault: V) -> Self {
        LiveMcpConnector { host, vault }
    }
}

impl<V: SecretLookup> McpConnector for LiveMcpConnector<V> {
    fn connect(
        &mut self,
        server_id: &str,
        entry: &McpServerEntry,
    ) -> Result<Box<dyn McpConnection>, String> {
        let client = connect_server(
            &mut self.host,
            server_id,
            entry,
            &self.vault,
            &ConnectOptions::default(),
        )
        .map_err(|e| e.message())?;
        Ok(Box::new(ClientConnection(client)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp_client::{connect_server, ConnectOptions};
    use crate::mcp_registry::{McpAuth, McpServerEntry, McpTransport, SecretLookup};
    use std::io::Read as _;

    struct MapVault(BTreeMap<String, String>);
    impl SecretLookup for MapVault {
        fn get(&self, name: &str) -> Option<String> {
            self.0.get(name).cloned()
        }
    }

    fn vault(pairs: &[(&str, &str)]) -> MapVault {
        MapVault(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        )
    }

    fn stdio_entry(command: &str, args: &[&str]) -> McpServerEntry {
        McpServerEntry {
            transport: McpTransport::Stdio,
            command: Some(command.to_string()),
            args: Some(args.iter().map(|a| a.to_string()).collect()),
            url: None,
            auth: McpAuth::None,
            note: None,
        }
    }

    fn http_entry(url: &str, auth: McpAuth) -> McpServerEntry {
        McpServerEntry {
            transport: McpTransport::Http,
            command: None,
            args: None,
            url: Some(url.to_string()),
            auth,
            note: None,
        }
    }

    fn opts() -> ConnectOptions {
        ConnectOptions::default()
    }

    // ── stdio ──────────────────────────────────────────────────────────────

    /// A fake stdio MCP server: answers `initialize`, `tools/list` (two tools)
    /// and `tools/call` (echoes the tool name), echoing the request id.
    const FAKE_STDIO_SERVER: &str = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      id=$(printf '%s' "$line" | sed -E 's/.*"id":([0-9]+).*/\1/')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"fake","version":"1"}}}\n' "$id" ;;
    *'"method":"notifications/initialized"'*)
      ;;
    *'"method":"tools/list"'*)
      id=$(printf '%s' "$line" | sed -E 's/.*"id":([0-9]+).*/\1/')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"alpha","description":"first","inputSchema":{"type":"object"}},{"name":"beta"}]}}\n' "$id" ;;
    *'"method":"tools/call"'*)
      id=$(printf '%s' "$line" | sed -E 's/.*"id":([0-9]+).*/\1/')
      case "$line" in
        *'"name":"fail"'*)
          printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32602,"message":"boom"}}\n' "$id" ;;
        *)
          printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"ok"}],"isError":false}}\n' "$id" ;;
      esac ;;
  esac
done
"#;

    #[cfg(unix)]
    #[test]
    fn stdio_host_handshakes_lists_and_calls_tools() {
        let mut host = LiveMcpTransportHost::new();
        let entry = stdio_entry("sh", &["-c", FAKE_STDIO_SERVER]);
        let vault = vault(&[]);
        let mut conn = connect_server(&mut host, "fake", &entry, &vault, &opts()).unwrap();
        let tools = conn.list_tools().unwrap();
        let tools = tools.tools.unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].name, "alpha");
        assert_eq!(tools[0].description.as_deref(), Some("first"));
        assert_eq!(tools[0].input_schema, Some(json!({"type": "object"})));
        assert_eq!(tools[1].name, "beta");
        assert_eq!(tools[1].description, None);

        let mut args = Map::new();
        args.insert("text".to_string(), json!("hi"));
        let result = conn.call_tool("alpha", &args).unwrap();
        assert_eq!(result["content"][0]["text"], "ok");
        conn.close().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn stdio_host_surfaces_a_jsonrpc_error_and_closes_on_drop() {
        let mut host = LiveMcpTransportHost::new();
        let entry = stdio_entry("sh", &["-c", FAKE_STDIO_SERVER]);
        let vault = vault(&[]);
        let mut conn = connect_server(&mut host, "fake", &entry, &vault, &opts()).unwrap();
        let err = conn.call_tool("fail", &Map::new()).unwrap_err();
        assert_eq!(err, "MCP error -32602: boom");
        drop(conn);
    }

    #[test]
    fn stdio_host_missing_secret_never_spawns() {
        let mut host = LiveMcpTransportHost::new();
        let entry = McpServerEntry {
            transport: McpTransport::Stdio,
            command: Some("this-binary-does-not-exist".to_string()),
            args: None,
            url: None,
            auth: McpAuth::Env(
                [("TOKEN".to_string(), "MCP_FAKE_TOKEN".to_string())]
                    .into_iter()
                    .collect(),
            ),
            note: None,
        };
        let vault = vault(&[]);
        let err = connect_server(&mut host, "fake", &entry, &vault, &opts())
            .err()
            .expect("expected an error");
        assert_eq!(
            err.message(),
            "server 'fake' is missing vault secret(s): MCP_FAKE_TOKEN — set them with 'phantombot vault set <KEY> <value>'"
        );
    }

    #[cfg(unix)]
    #[test]
    fn stdio_host_reports_a_spawn_failure() {
        let mut host = LiveMcpTransportHost::new();
        let entry = stdio_entry("/nonexistent/mcp-server-binary", &[]);
        let vault = vault(&[]);
        let err = connect_server(&mut host, "fake", &entry, &vault, &opts())
            .err()
            .expect("expected an error");
        assert!(
            err.message()
                .contains("failed to spawn '/nonexistent/mcp-server-binary'"),
            "{}",
            err.message()
        );
    }

    // ── streamable HTTP ────────────────────────────────────────────────────

    struct FakeHttp {
        url: String,
        #[allow(dead_code)]
        seen: Arc<Mutex<Vec<String>>>,
    }

    /// One-shot HTTP responses: `(status + headers, body)` per request, in order.
    fn fake_http(responses: Vec<(String, String)>) -> FakeHttp {
        use std::io::BufRead as _;
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_thread = seen.clone();
        thread::spawn(move || {
            for (head, body) in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request = String::new();
                let mut content_length = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    if line == "\r\n" || line == "\n" {
                        break;
                    }
                    if line.to_ascii_lowercase().starts_with("content-length:") {
                        content_length = line
                            .split(':')
                            .nth(1)
                            .and_then(|v| v.trim().parse().ok())
                            .unwrap_or(0);
                    }
                    request.push_str(&line);
                }
                if content_length > 0 {
                    let mut buf = vec![0u8; content_length];
                    let _ = reader.read_exact(&mut buf);
                    request.push_str(&String::from_utf8_lossy(&buf));
                }
                seen_thread.lock().unwrap().push(request);
                let response = format!(
                    "{head}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        FakeHttp {
            url: format!("http://{addr}/mcp"),
            seen,
        }
    }

    fn init_head(session: bool) -> String {
        if session {
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nmcp-session-id: sess-1\r\n"
                .to_string()
        } else {
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n".to_string()
        }
    }

    fn init_body(id: i64) -> String {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": "2025-06-18",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "fake", "version": "1" }
            }
        })
        .to_string()
    }

    #[test]
    fn http_host_handshakes_with_a_session_and_sends_the_protocol_header() {
        let sse_body = format!(
            "event: message\ndata: {}\n\n",
            json!({"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"gamma"}]}})
        );
        let server = fake_http(vec![
            (init_head(true), init_body(1)),
            ("HTTP/1.1 202 Accepted\r\nContent-Type: application/json\r\n".to_string(), String::new()),
            ("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n".to_string(), sse_body),
            (
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n".to_string(),
                json!({"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"pong"}]}})
                    .to_string(),
            ),
        ]);
        let auth = McpAuth::Header {
            header: "Authorization".to_string(),
            value_ref: "FAKE_TOKEN".to_string(),
            prefix: None,
        };
        let entry = http_entry(&server.url, auth);
        let vault = vault(&[("FAKE_TOKEN", "Bearer secret-token")]);
        let mut host = LiveMcpTransportHost::new();
        let mut conn = connect_server(&mut host, "fake", &entry, &vault, &opts()).unwrap();
        let tools = conn.list_tools().unwrap().tools.unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "gamma");
        let mut args = Map::new();
        args.insert("q".to_string(), json!("ping"));
        let result = conn.call_tool("echo", &args).unwrap();
        assert_eq!(result["content"][0]["text"], "pong");

        let seen = server.seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 4);
        // initialize: no session/protocol headers yet, but the auth header.
        assert!(seen[0]
            .to_uppercase()
            .contains("AUTHORIZATION: BEARER SECRET-TOKEN"));
        assert!(!seen[0].to_ascii_lowercase().contains("mcp-session-id"));
        // later requests: session id + negotiated protocol version.
        for request in &seen[1..] {
            let lower = request.to_ascii_lowercase();
            assert!(lower.contains("mcp-session-id: sess-1"), "{request}");
            assert!(
                lower.contains("mcp-protocol-version: 2025-06-18"),
                "{request}"
            );
        }
    }

    #[test]
    fn http_host_maps_an_oauth_401_to_the_actionable_login_error() {
        let server = fake_http(vec![(
            "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\n".to_string(),
            "{\"error\":\"unauthorized\"}".to_string(),
        )]);
        let entry = http_entry(
            &server.url,
            McpAuth::OAuth {
                token_ref: "MCP_FAKE_OAUTH".to_string(),
                scopes: None,
            },
        );
        let vault = vault(&[]);
        let mut host = LiveMcpTransportHost::new();
        host.oauth_tokens = Some(Box::new(|_| {
            Some(json!({"access_token": "stale-token", "token_type": "Bearer"}).to_string())
        }));
        let err = connect_server(&mut host, "fake", &entry, &vault, &opts())
            .err()
            .expect("expected an error");
        assert_eq!(err.name(), "McpAuthRequiredError");
        assert_eq!(
            err.message(),
            "server 'fake' needs an OAuth login — run: phantombot mcp login fake"
        );
    }

    #[test]
    fn http_host_header_auth_401_is_a_transport_error_carrying_the_status() {
        let server = fake_http(vec![(
            "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\n".to_string(),
            "{\"error\":\"unauthorized\"}".to_string(),
        )]);
        let entry = http_entry(
            &server.url,
            McpAuth::Header {
                header: "Authorization".to_string(),
                value_ref: "FAKE_TOKEN".to_string(),
                prefix: None,
            },
        );
        let vault = vault(&[("FAKE_TOKEN", "stale")]);
        let mut host = LiveMcpTransportHost::new();
        let err = connect_server(&mut host, "fake", &entry, &vault, &opts())
            .err()
            .expect("expected an error");
        assert_eq!(err.name(), "Error");
        assert!(
            err.message().starts_with("HTTP 401 Unauthorized"),
            "{}",
            err.message()
        );
    }

    #[test]
    fn http_host_oauth_uses_the_stored_access_token() {
        let server = fake_http(vec![
            (init_head(false), init_body(1)),
            (
                "HTTP/1.1 202 Accepted\r\nContent-Type: application/json\r\n".to_string(),
                String::new(),
            ),
        ]);
        let entry = http_entry(
            &server.url,
            McpAuth::OAuth {
                token_ref: "MCP_FAKE_OAUTH".to_string(),
                scopes: None,
            },
        );
        let vault = vault(&[]);
        let tokens = json!({"access_token":"at-123","token_type":"Bearer"}).to_string();
        let mut host = LiveMcpTransportHost::new();
        host.oauth_tokens = Some(Box::new(move |token_ref: &str| {
            (token_ref == "MCP_FAKE_OAUTH").then(|| tokens.clone())
        }));
        let mut conn = connect_server(&mut host, "fake", &entry, &vault, &opts()).unwrap();
        let _ = &mut conn;
        let seen = server.seen.lock().unwrap().clone();
        assert!(seen[0]
            .to_uppercase()
            .contains("AUTHORIZATION: BEARER AT-123"));
    }

    #[test]
    fn http_host_oauth_without_a_token_is_unauthorized_before_any_request() {
        let entry = http_entry(
            "http://127.0.0.1:1/mcp",
            McpAuth::OAuth {
                token_ref: "MCP_FAKE_OAUTH".to_string(),
                scopes: None,
            },
        );
        let vault = vault(&[]);
        let mut host = LiveMcpTransportHost::new();
        let err = connect_server(&mut host, "fake", &entry, &vault, &opts())
            .err()
            .expect("expected an error");
        assert_eq!(err.name(), "McpAuthRequiredError");
    }

    fn open_sse_http(event: String) -> FakeHttp {
        use std::io::BufRead as _;
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_thread = seen.clone();
        thread::spawn(move || {
            let mut first = true;
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request = String::new();
                let mut content_length = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    if line == "\r\n" || line == "\n" {
                        break;
                    }
                    if line.to_ascii_lowercase().starts_with("content-length:") {
                        content_length = line
                            .split(':')
                            .nth(1)
                            .and_then(|v| v.trim().parse().ok())
                            .unwrap_or(0);
                    }
                    request.push_str(&line);
                }
                if content_length > 0 {
                    let mut buf = vec![0u8; content_length];
                    let _ = reader.read_exact(&mut buf);
                    request.push_str(&String::from_utf8_lossy(&buf));
                }
                seen_thread.lock().unwrap().push(request);
                if first {
                    first = false;
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                    );
                    let _ = stream.write_all(event.as_bytes());
                    let _ = stream.flush();
                    // Leave the SSE stream open well past the request timeout.
                    thread::spawn(move || {
                        thread::sleep(Duration::from_secs(20));
                        drop(stream);
                    });
                } else {
                    let _ = stream.write_all(
                        b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                }
            }
        });
        FakeHttp {
            url: format!("http://{addr}/mcp"),
            seen,
        }
    }

    #[test]
    fn http_host_stops_reading_an_open_sse_stream_at_its_response() {
        let event = format!(
            "event: message\ndata: {}\n\n",
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {
                    "protocolVersion": "2025-11-25",
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "fake", "version": "1" }
                }
            })
        );
        let server = open_sse_http(event);
        let entry = http_entry(&server.url, McpAuth::None);
        let vault = vault(&[]);
        let mut host = LiveMcpTransportHost::new();
        host.request_timeout_ms = Some(2_000);
        let started = std::time::Instant::now();
        let connected = connect_server(&mut host, "fake", &entry, &vault, &opts());
        assert!(
            connected.is_ok(),
            "{:?}",
            connected.err().map(|e| e.message())
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "read to EOF instead of stopping at the response"
        );
    }

    #[test]
    fn initialize_asks_for_the_sdk_latest_protocol_and_validates_the_reply() {
        assert_eq!(initialize_params()["protocolVersion"], "2025-11-25");
        assert_eq!(
            negotiated_protocol(&json!({"protocolVersion": "2025-06-18"})).unwrap(),
            "2025-06-18"
        );
        assert_eq!(
            negotiated_protocol(&json!({"protocolVersion": "1999-01-01"})).unwrap_err(),
            "Server's protocol version is not supported: 1999-01-01"
        );
        assert!(negotiated_protocol(&json!({})).is_err());
    }

    #[test]
    fn http_host_rejects_an_unsupported_negotiated_protocol() {
        let server = fake_http(vec![(
            init_head(false),
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {
                    "protocolVersion": "1999-01-01",
                    "capabilities": {},
                    "serverInfo": { "name": "old", "version": "1" }
                }
            })
            .to_string(),
        )]);
        let entry = http_entry(&server.url, McpAuth::None);
        let vault = vault(&[]);
        let mut host = LiveMcpTransportHost::new();
        let err = connect_server(&mut host, "fake", &entry, &vault, &opts())
            .err()
            .expect("expected an error");
        assert_eq!(
            err.message(),
            "Server's protocol version is not supported: 1999-01-01"
        );
    }

    #[test]
    fn production_host_reads_the_vault_oauth_token() {
        let server = fake_http(vec![
            (init_head(false), init_body(1)),
            (
                "HTTP/1.1 202 Accepted\r\nContent-Type: application/json\r\n".to_string(),
                String::new(),
            ),
        ]);
        let entry = http_entry(
            &server.url,
            McpAuth::OAuth {
                token_ref: "MCP_FAKE_OAUTH".to_string(),
                scopes: None,
            },
        );
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(crate::vault::store::vault_path(dir.path()), b"").unwrap();
        let key: [u8; 32] = std::array::from_fn(|i| i as u8 + 1);
        let tokens = json!({"access_token": "at-from-vault", "token_type": "Bearer"}).to_string();
        let vault = {
            let v = crate::vault::store::Vault::open_existing(dir.path(), &key).unwrap();
            v.set("MCP_FAKE_OAUTH", &tokens).unwrap();
            Rc::new(v)
        };
        let host = LiveMcpTransportHost::with_vault(Rc::clone(&vault));
        let mut connector = LiveMcpConnector::new(host, Rc::clone(&vault));
        let _conn = connector.connect("fake", &entry).unwrap();
        let seen = server.seen.lock().unwrap().clone();
        assert!(
            seen[0]
                .to_uppercase()
                .contains("AUTHORIZATION: BEARER AT-FROM-VAULT"),
            "{}",
            seen[0]
        );
    }

    #[test]
    fn sse_frames_split_data_lines_and_ignore_other_fields() {
        let text = ": comment\n\nevent: message\nid: 1\ndata: {\"a\":1}\n\nevent: message\ndata: {\"b\":\n\
data: 2}\n\n";
        let msgs = sse_messages(text);
        assert_eq!(msgs, vec![json!({"a": 1}), json!({"b": 2})]);
    }
}

//! Bounded-turn security tools (src/security/extension.ts and
//! src/security/mcpServer.ts, GHSA-w7w8).
//!
//! The bounded turn gives an external harness exactly two tools — `sandbox`
//! and `broker` — served to it as a stdio MCP server, and registers the same
//! two on the native harness. The harness runs with its built-in tools off,
//! so these are the only tools it has. The server holds no credential: it
//! forwards to the runtime-owned session (`sandbox::session`), which keeps
//! the vault and grant authority outside the model's reach.

use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::sync::Mutex;

use serde_json::{json, Map, Value};

use super::session::{SessionDescriptor, ENV_SECURITY_SESSION};
use crate::turn::harness::AbortSignal;

/// The hidden subcommand the harness spawns to reach this server.
pub const SECURITY_MCP_SUBCOMMAND: &str = "__security_mcp";
/// The MCP server name in the harness's config (`mcpServers.phantombot`).
pub const SECURITY_MCP_SERVER: &str = "phantombot";
/// The protocol version answered when the client names none.
pub const DEFAULT_PROTOCOL_VERSION: &str = "2025-06-18";
/// A broker screenshot whose base64 exceeds this many UTF-16 units stays text.
pub const MAX_INLINE_IMAGE_CHARS: usize = 14 * 1024 * 1024;

pub const SANDBOX_TOOL_DESCRIPTION: &str = "Run shell commands in this turn's scratch workspace (cwd, $PHANTOMBOT_SCRATCH): the ONLY writable place, deleted at turn end. Read-only: ~/.local/bin (on PATH), ~/.ssh/*.pub, ~/.config (tool logins: gh, gog, gcloud, ...), ~/.gitconfig, ~/.git-credentials. Network, the persona's credentials (env) and the turn's PHANTOMBOT_* variables are available: git, gh, curl, APIs, and `phantombot memory search|capture` / `phantombot notify` work as usual. No other host files, persona files or SSH private keys.";
pub const BROKER_TOOL_DESCRIPTION: &str = "Host actions the sandbox cannot do. operation:{kind:'notify',message} tells the owner; {kind:'memory-capture',text,tags?:[decision|lesson|person|commitment|norm]}; {kind:'memory-search',query,limit?}; {kind:'task-cancel',id} cancels only this turn's originating scheduled task. {kind:'browser',request:{action:'open',url,userAgent?}} browses in this turn's isolated Chrome profile; action:'screenshot' returns an image directly. open.userAgent sets this tab's UA, omitted retains it, null restores Chrome; custom UAs suppress client hints. Also read/click/type/press/scroll/resize/close/stop. {manifest:true} lists any owner grants; operation:{kind,grant,...} uses one: npm-package {name,version}, github-checkout/github-read/github-review, http (exact URL/method), mcp (exact arguments).";

/// Parse the runtime-issued session descriptor; anything malformed = none.
///
/// Only the loopback `http://127.0.0.1:<port>/operation` endpoint with a
/// 64-hex token is accepted. The workspace is not validated here, as in
/// TypeScript: the session server, not the child, enforces it.
pub fn session_from_env(env: &BTreeMap<String, String>) -> Option<SessionDescriptor> {
    let raw = env.get(ENV_SECURITY_SESSION)?;
    let parsed: Value = serde_json::from_str(raw).ok()?;
    let url = parsed.get("url")?.as_str()?;
    let token = parsed.get("token")?.as_str()?;
    let u = reqwest::Url::parse(url).ok()?;
    let token_ok = token.len() == 64
        && token
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if u.scheme() == "http"
        && u.host_str() == Some("127.0.0.1")
        && u.path() == "/operation"
        && token_ok
    {
        let workspace = parsed
            .get("workspace")
            .and_then(Value::as_str)
            .unwrap_or("")
            .into();
        return Some(SessionDescriptor {
            url: url.to_string(),
            token: token.to_string(),
            workspace,
        });
    }
    None
}

/// The wire body each of the two session tools sends to the runtime.
///
/// JS `JSON.stringify` drops `undefined` members, so an absent parameter is
/// omitted rather than sent as null; an explicit null is kept.
pub fn session_tool_body(tool: &str, params: &Value) -> Value {
    if tool == "sandbox" {
        let mut body = Map::new();
        body.insert("kind".into(), json!("sandbox"));
        if let Some(command) = params.get("command") {
            body.insert("command".into(), command.clone());
        }
        return Value::Object(body);
    }
    if params.get("manifest") == Some(&Value::Bool(true)) {
        return json!({ "kind": "manifest" });
    }
    let mut body = Map::new();
    body.insert("kind".into(), json!("broker"));
    if let Some(operation) = params.get("operation") {
        body.insert("operation".into(), operation.clone());
    }
    Value::Object(body)
}

/// One session reply: the raw body text and whether the HTTP status was 2xx.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInvokeResponse {
    pub text: String,
    pub ok: bool,
}

/// Preserve broker screenshots as model-visible images, never giant base64 text.
pub fn session_tool_result(response: &SessionInvokeResponse) -> Value {
    let mut content: Vec<Value> = Vec::new();
    let mut text = response.text.clone();
    if response.ok {
        if let Ok(body) = serde_json::from_str::<Value>(&response.text) {
            let image = body.get("image");
            let mime = image
                .and_then(|i| i.get("mimeType"))
                .and_then(Value::as_str);
            let data = image.and_then(|i| i.get("data")).and_then(Value::as_str);
            if mime == Some("image/png")
                && data.is_some_and(|d| d.encode_utf16().count() <= MAX_INLINE_IMAGE_CHARS)
            {
                let mut result = Map::new();
                if let Some(value) = body.get("result") {
                    result.insert("result".into(), value.clone());
                }
                text = Value::Object(result).to_string();
                content.push(json!({ "type": "image", "data": data.unwrap_or_default(), "mimeType": "image/png" }));
            }
        }
    }
    content.insert(0, json!({ "type": "text", "text": text }));
    let mut out = Map::new();
    out.insert("content".into(), Value::Array(content));
    if !response.ok {
        out.insert("isError".into(), Value::Bool(true));
    }
    Value::Object(out)
}

/// POST one wire body to the runtime-owned session.
///
/// No redirects are followed: a redirect would carry the bearer token to a
/// host the descriptor never named.
pub fn invoke_session(
    session: &SessionDescriptor,
    body: &Value,
    signal: Option<&AbortSignal>,
) -> Result<SessionInvokeResponse, String> {
    if signal.is_some_and(AbortSignal::is_aborted) {
        return Err("aborted".into());
    }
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
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .map_err(|e| format!("client: {e}"))?;
        let res = client
            .post(&session.url)
            .header("Authorization", format!("Bearer {}", session.token))
            .header("Content-Type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_err(|e| bun_fetch_error(&e))?;
        let ok = res.status().is_success();
        let text = res.text().await.map_err(|e| format!("read: {e}"))?;
        if signal.is_some_and(AbortSignal::is_aborted) {
            return Err("aborted".into());
        }
        Ok(SessionInvokeResponse { text, ok })
    })
}

/// Bun's `fetch` rejection text, which is what the JS reference's
/// `invokeSession` surfaces (the forwarder's stderr prints the message).
fn bun_fetch_error(e: &reqwest::Error) -> String {
    let mut source: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(e);
    while let Some(s) = source {
        if let Some(io) = s.downcast_ref::<std::io::Error>() {
            if io.kind() == std::io::ErrorKind::ConnectionRefused {
                return "ECONNREFUSED: Unable to connect. Is the computer able to access the url?"
                    .to_string();
            }
        }
        source = s.source();
    }
    if e.is_connect() {
        return "Unable to connect. Is the computer able to access the url?".to_string();
    }
    format!("send: {e}")
}

/// `SECURITY_MCP_TOOLS`: the two tools and their JSON schemas.
pub fn security_mcp_tools() -> Value {
    json!([
        {
            "name": "sandbox",
            "description": SANDBOX_TOOL_DESCRIPTION,
            "inputSchema": {
                "type": "object",
                "properties": { "command": { "type": "string" } },
                "required": ["command"]
            }
        },
        {
            "name": "broker",
            "description": BROKER_TOOL_DESCRIPTION,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "manifest": { "type": "boolean" },
                    "operation": { "type": "object" }
                }
            }
        }
    ])
}

/// The injected session call, so tests and the native extension share one
/// code path with the stdio server.
pub type SessionInvokeFn<'a> =
    dyn Fn(&SessionDescriptor, &Value) -> Result<SessionInvokeResponse, String> + 'a;

/// One JSON-RPC message in, at most one out (notifications get none).
pub fn handle_security_mcp(
    message: &Value,
    session: Option<&SessionDescriptor>,
    invoke: &SessionInvokeFn<'_>,
) -> Option<Value> {
    let id = message.get("id")?;
    if id.is_null() {
        return None;
    }
    let reply = |result: Value| json!({ "jsonrpc": "2.0", "id": id, "result": result });
    let params = message.get("params");
    match message.get("method").and_then(Value::as_str) {
        Some("initialize") => {
            let protocol_version = params
                .and_then(|p| p.get("protocolVersion"))
                .and_then(Value::as_str)
                .unwrap_or(DEFAULT_PROTOCOL_VERSION);
            Some(reply(json!({
                "protocolVersion": protocol_version,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": SECURITY_MCP_SERVER, "version": "1" }
            })))
        }
        Some("ping") => Some(reply(json!({}))),
        Some("tools/list") => Some(reply(json!({
            "tools": match session {
                Some(_) => security_mcp_tools(),
                None => json!([]),
            }
        }))),
        Some("tools/call") => {
            let name = params.and_then(|p| p.get("name")).and_then(Value::as_str);
            let args = params
                .and_then(|p| p.get("arguments"))
                .filter(|a| !a.is_null())
                .cloned()
                .unwrap_or_else(|| json!({}));
            let Some(tool) = name.filter(|n| matches!(*n, "sandbox" | "broker")) else {
                return Some(outside_sandbox_reply(id));
            };
            let Some(session) = session else {
                return Some(outside_sandbox_reply(id));
            };
            match invoke(session, &session_tool_body(tool, &args)) {
                Ok(r) => Some(reply(session_tool_result(&r))),
                Err(_) => Some(reply(json!({
                    "content": [{ "type": "text", "text": "session unavailable" }],
                    "isError": true
                }))),
            }
        }
        _ => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": "method not found" }
        })),
    }
}

fn outside_sandbox_reply(id: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "content": [{ "type": "text", "text": "This tool is outside the sandbox and grants." }],
            "isError": true
        }
    })
}

/// Newline-delimited stdio loop; ends when the harness closes stdin.
///
/// A line that is not JSON answers `-32700 parse error`; blank lines are
/// ignored; an unterminated tail at EOF is dropped, as the stream reader does.
/// Requests are answered concurrently, as the Bun stream loop does.
pub fn run_security_mcp_server<R, W>(
    mut reader: R,
    writer: &Mutex<W>,
    env: &BTreeMap<String, String>,
    invoke: &(dyn Fn(&SessionDescriptor, &Value) -> Result<SessionInvokeResponse, String> + Sync),
) -> std::io::Result<()>
where
    R: BufRead,
    W: Write + Send,
{
    let session = session_from_env(env);
    let write = |v: &Value| {
        if let Ok(mut w) = writer.lock() {
            let _ = writeln!(w, "{}", v);
            let _ = w.flush();
        }
    };
    std::thread::scope(|scope| {
        let mut buf: Vec<u8> = Vec::new();
        loop {
            buf.clear();
            let n = reader.read_until(b'\n', &mut buf)?;
            if n == 0 || !buf.ends_with(b"\n") {
                break;
            }
            let line = String::from_utf8_lossy(&buf);
            let line = crate::js::trim(&line);
            if line.is_empty() {
                continue;
            }
            match serde_json::from_str::<Value>(line) {
                Err(_) => write(&json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": "parse error" }
                })),
                Ok(msg) => {
                    let s = session.clone();
                    scope.spawn(move || {
                        if let Some(out) = handle_security_mcp(&msg, s.as_ref(), invoke) {
                            write(&out);
                        }
                    });
                }
            }
        }
        Ok(())
    })
}

/// `phantombot __security_mcp`: the server on this process's stdio.
pub fn security_mcp_main() -> i32 {
    let env: BTreeMap<String, String> = std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect();
    let served = run_security_mcp_server(
        std::io::stdin().lock(),
        &Mutex::new(std::io::stdout()),
        &env,
        &|session, body| invoke_session(session, body, None),
    );
    i32::from(served.is_err())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::path::PathBuf;

    fn session() -> SessionDescriptor {
        SessionDescriptor {
            url: "http://127.0.0.1:1/operation".into(),
            token: "a".repeat(64),
            workspace: PathBuf::from("/w"),
        }
    }

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn no_invoke(_s: &SessionDescriptor, _b: &Value) -> Result<SessionInvokeResponse, String> {
        panic!("invoke must not be called")
    }

    fn call(name: &str, arguments: Value) -> Value {
        json!({ "id": 1, "method": "tools/call", "params": { "name": name, "arguments": arguments } })
    }

    #[test]
    fn session_from_env_accepts_only_the_loopback_session() {
        let good = json!({
            "url": "http://127.0.0.1:1234/operation",
            "token": "a".repeat(64),
            "workspace": "/work",
        })
        .to_string();
        let parsed = session_from_env(&env(&[(ENV_SECURITY_SESSION, &good)])).unwrap();
        assert_eq!(parsed.url, "http://127.0.0.1:1234/operation");
        assert_eq!(parsed.token, "a".repeat(64));
        assert_eq!(parsed.workspace, PathBuf::from("/work"));

        // No variable at all, or unparseable JSON: no session.
        assert!(session_from_env(&env(&[])).is_none());
        assert!(session_from_env(&env(&[(ENV_SECURITY_SESSION, "bad")])).is_none());

        // Workspace is not validated, as in TypeScript: the server enforces it.
        let no_workspace =
            json!({ "url": "http://127.0.0.1:1/operation", "token": "a".repeat(64) }).to_string();
        assert_eq!(
            session_from_env(&env(&[(ENV_SECURITY_SESSION, &no_workspace)]))
                .unwrap()
                .workspace,
            PathBuf::from("")
        );

        let bad: Vec<String> = vec![
            json!({ "url": "https://127.0.0.1:1/operation", "token": "a".repeat(64) }).to_string(),
            json!({ "url": "http://example.com:1/operation", "token": "a".repeat(64) }).to_string(),
            json!({ "url": "http://127.0.0.1:1/other", "token": "a".repeat(64) }).to_string(),
            json!({ "url": "http://127.0.0.1:1/operation", "token": "a".repeat(63) }).to_string(),
            json!({ "url": "http://127.0.0.1:1/operation", "token": "A".repeat(64) }).to_string(),
            json!({ "url": "http://127.0.0.1:1/operation", "token": "g".repeat(64) }).to_string(),
            json!({ "url": "http://127.0.0.1:1/operation" }).to_string(),
            json!({ "token": "a".repeat(64) }).to_string(),
            json!({ "url": 42, "token": "a".repeat(64) }).to_string(),
            json!([1, 2, 3]).to_string(),
        ];
        for raw in bad {
            assert!(
                session_from_env(&env(&[(ENV_SECURITY_SESSION, &raw)])).is_none(),
                "must reject {raw}"
            );
        }
    }

    #[test]
    fn session_tool_body_matches_the_native_extension() {
        assert_eq!(
            session_tool_body("sandbox", &json!({ "command": "ls" })),
            json!({ "kind": "sandbox", "command": "ls" })
        );
        // Absent parameters are omitted; explicit null is kept (JSON.stringify).
        assert_eq!(
            session_tool_body("sandbox", &json!({})),
            json!({ "kind": "sandbox" })
        );
        assert_eq!(
            session_tool_body("sandbox", &json!({ "command": null })),
            json!({ "kind": "sandbox", "command": null })
        );
        assert_eq!(
            session_tool_body("broker", &json!({ "manifest": true })),
            json!({ "kind": "manifest" })
        );
        // manifest must be exactly true: 1, "true" and false are broker calls.
        for manifest in [json!(1), json!("true"), json!(false), json!(null)] {
            assert_eq!(
                session_tool_body(
                    "broker",
                    &json!({ "manifest": manifest, "operation": { "kind": "notify" } })
                ),
                json!({ "kind": "broker", "operation": { "kind": "notify" } })
            );
        }
        assert_eq!(
            session_tool_body("broker", &json!({})),
            json!({ "kind": "broker" })
        );
    }

    #[test]
    fn png_broker_reply_is_split_into_text_and_image() {
        let data = "Zml4dHVyZS1pbWFnZQ==";
        let text = json!({ "result": { "path": "/scratch/shot.png" }, "image": { "data": data, "mimeType": "image/png" } }).to_string();
        let out = session_tool_result(&SessionInvokeResponse {
            text: text.clone(),
            ok: true,
        });
        assert_eq!(
            out,
            json!({
                "content": [
                    { "type": "text", "text": json!({ "result": { "path": "/scratch/shot.png" } }).to_string() },
                    { "type": "image", "data": data, "mimeType": "image/png" }
                ]
            })
        );
    }

    #[test]
    fn only_ok_png_images_are_inlined() {
        let png = json!({ "result": 1, "image": { "data": "AAAA", "mimeType": "image/png" } })
            .to_string();
        // A failed reply never inlines the image and carries isError.
        let failed = session_tool_result(&SessionInvokeResponse {
            text: png.clone(),
            ok: false,
        });
        assert_eq!(
            failed,
            json!({ "content": [{ "type": "text", "text": png }], "isError": true })
        );
        // Other mime types stay ordinary text.
        let jpeg = json!({ "result": 1, "image": { "data": "AAAA", "mimeType": "image/jpeg" } })
            .to_string();
        let out = session_tool_result(&SessionInvokeResponse {
            text: jpeg.clone(),
            ok: true,
        });
        assert_eq!(
            out,
            json!({ "content": [{ "type": "text", "text": jpeg }] })
        );
        // Missing/non-string data stays text.
        for bad in [
            json!({ "result": 1, "image": { "data": 7, "mimeType": "image/png" } }),
            json!({ "result": 1, "image": { "mimeType": "image/png" } }),
            json!({ "result": 1, "image": "image/png" }),
            json!({ "result": 1 }),
            json!("not an object"),
            json!(null),
        ] {
            let text = bad.to_string();
            assert_eq!(
                session_tool_result(&SessionInvokeResponse {
                    text: text.clone(),
                    ok: true
                }),
                json!({ "content": [{ "type": "text", "text": text }] }),
                "must keep {text} as text"
            );
        }
        // Non-JSON text passes through untouched.
        let raw = "plain body";
        assert_eq!(
            session_tool_result(&SessionInvokeResponse {
                text: raw.into(),
                ok: true
            }),
            json!({ "content": [{ "type": "text", "text": raw }] })
        );
    }

    #[test]
    fn screenshot_text_keeps_result_and_omits_missing_or_null_shapes() {
        // JSON.stringify({result: undefined}) === "{}"; null stays null.
        let missing = json!({ "image": { "data": "AAAA", "mimeType": "image/png" } }).to_string();
        let out = session_tool_result(&SessionInvokeResponse {
            text: missing,
            ok: true,
        });
        assert_eq!(out["content"][0]["text"], "{}");
        let null_result =
            json!({ "result": null, "image": { "data": "AAAA", "mimeType": "image/png" } })
                .to_string();
        let out = session_tool_result(&SessionInvokeResponse {
            text: null_result,
            ok: true,
        });
        assert_eq!(out["content"][0]["text"], "{\"result\":null}");
    }

    #[test]
    fn oversized_screenshot_data_stays_text() {
        let data = "A".repeat(MAX_INLINE_IMAGE_CHARS + 1);
        let text =
            json!({ "result": 1, "image": { "data": data, "mimeType": "image/png" } }).to_string();
        let out = session_tool_result(&SessionInvokeResponse {
            text: text.clone(),
            ok: true,
        });
        assert_eq!(
            out,
            json!({ "content": [{ "type": "text", "text": text }] })
        );
        // Exactly at the cap is still inlined.
        let data = "A".repeat(MAX_INLINE_IMAGE_CHARS);
        let text =
            json!({ "result": 1, "image": { "data": data, "mimeType": "image/png" } }).to_string();
        let out = session_tool_result(&SessionInvokeResponse { text, ok: true });
        assert_eq!(out["content"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn no_session_lists_no_tools_and_refuses_calls() {
        let list = handle_security_mcp(
            &json!({ "id": 1, "method": "tools/list" }),
            None,
            &no_invoke,
        )
        .unwrap();
        assert_eq!(list["result"]["tools"], json!([]));
        let call = handle_security_mcp(
            &call("sandbox", json!({ "command": "id" })),
            None,
            &no_invoke,
        )
        .unwrap();
        assert_eq!(call["result"]["isError"], json!(true));
        assert_eq!(
            call["result"]["content"][0]["text"],
            "This tool is outside the sandbox and grants."
        );
    }

    #[test]
    fn only_sandbox_and_broker_forward_and_bodies_match_the_native_extension() {
        let s = session();
        let sent: std::sync::Mutex<Vec<Value>> = std::sync::Mutex::new(Vec::new());
        let invoke = |_s: &SessionDescriptor, body: &Value| {
            sent.lock().unwrap().push(body.clone());
            Ok(SessionInvokeResponse {
                text: "ok".into(),
                ok: true,
            })
        };
        handle_security_mcp(
            &call("sandbox", json!({ "command": "ls" })),
            Some(&s),
            &invoke,
        )
        .unwrap();
        handle_security_mcp(
            &call("broker", json!({ "manifest": true })),
            Some(&s),
            &invoke,
        )
        .unwrap();
        let other = handle_security_mcp(&call("Bash", json!({})), Some(&s), &invoke).unwrap();
        assert_eq!(
            *sent.lock().unwrap(),
            vec![
                json!({ "kind": "sandbox", "command": "ls" }),
                json!({ "kind": "manifest" })
            ]
        );
        assert_eq!(other["result"]["isError"], json!(true));
        // A tools/list with a session lists exactly the two tools.
        let list = handle_security_mcp(
            &json!({ "id": 1, "method": "tools/list" }),
            Some(&s),
            &invoke,
        )
        .unwrap();
        let tools = list["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0]["name"], "sandbox");
        assert_eq!(tools[1]["name"], "broker");
        assert_eq!(tools[0]["inputSchema"]["required"], json!(["command"]));
        assert_eq!(
            tools[1]["inputSchema"]["properties"]["manifest"]["type"],
            "boolean"
        );
    }

    #[test]
    fn notifications_get_no_reply_and_unknown_methods_get_method_not_found() {
        let s = session();
        assert!(handle_security_mcp(
            &json!({ "method": "notifications/initialized" }),
            Some(&s),
            &no_invoke
        )
        .is_none());
        // A null id is a notification too.
        assert!(handle_security_mcp(
            &json!({ "id": null, "method": "ping" }),
            Some(&s),
            &no_invoke
        )
        .is_none());
        let unknown = handle_security_mcp(
            &json!({ "id": 9, "method": "resources/list" }),
            Some(&s),
            &no_invoke,
        )
        .unwrap();
        assert_eq!(unknown["error"]["code"], json!(-32601));
        assert_eq!(unknown["error"]["message"], "method not found");
        // A message without a method hits the same default arm.
        let no_method = handle_security_mcp(&json!({ "id": "x" }), Some(&s), &no_invoke).unwrap();
        assert_eq!(no_method["error"]["code"], json!(-32601));
        assert_eq!(no_method["id"], "x");
    }

    #[test]
    fn initialize_and_ping_answer_with_the_server_identity() {
        let s = session();
        let init = handle_security_mcp(
            &json!({ "id": 1, "method": "initialize", "params": { "protocolVersion": "2024-11-05" } }),
            Some(&s),
            &no_invoke,
        )
        .unwrap();
        assert_eq!(init["jsonrpc"], "2.0");
        assert_eq!(init["id"], 1);
        assert_eq!(init["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(init["result"]["capabilities"], json!({ "tools": {} }));
        assert_eq!(
            init["result"]["serverInfo"],
            json!({ "name": "phantombot", "version": "1" })
        );
        // No protocolVersion (or a non-string one) gets the default.
        for params in [json!(null), json!({}), json!({ "protocolVersion": 7 })] {
            let init = handle_security_mcp(
                &json!({ "id": 2, "method": "initialize", "params": params }),
                Some(&s),
                &no_invoke,
            )
            .unwrap();
            assert_eq!(init["result"]["protocolVersion"], DEFAULT_PROTOCOL_VERSION);
        }
        let ping = handle_security_mcp(&json!({ "id": 3, "method": "ping" }), Some(&s), &no_invoke)
            .unwrap();
        assert_eq!(ping, json!({ "jsonrpc": "2.0", "id": 3, "result": {} }));
    }

    #[test]
    fn a_failed_session_call_answers_session_unavailable() {
        let s = session();
        let failing = |_s: &SessionDescriptor, _b: &Value| Err("connection refused".to_string());
        let out = handle_security_mcp(
            &call("sandbox", json!({ "command": "ls" })),
            Some(&s),
            &failing,
        )
        .unwrap();
        assert_eq!(
            out["result"],
            json!({ "content": [{ "type": "text", "text": "session unavailable" }], "isError": true })
        );
    }

    #[test]
    fn mcp_broker_screenshot_matches_the_native_result() {
        let data = "Zml4dHVyZS1pbWFnZQ==";
        let response = SessionInvokeResponse {
            ok: true,
            text: json!({ "result": { "path": "/scratch/shot.png" }, "image": { "data": data, "mimeType": "image/png" } }).to_string(),
        };
        let native = session_tool_result(&response);
        let s = SessionDescriptor {
            url: "http://127.0.0.1:1/operation".into(),
            token: "a".repeat(64),
            workspace: PathBuf::from("/scratch"),
        };
        let invoke = |_s: &SessionDescriptor, _b: &Value| Ok(response.clone());
        let mcp = handle_security_mcp(
            &call("broker", json!({ "operation": { "kind": "browser", "request": { "action": "screenshot" } } })),
            Some(&s),
            &invoke,
        )
        .unwrap();
        assert_eq!(mcp["result"]["content"], native["content"]);
        assert_eq!(
            native["content"][0]["text"],
            json!({ "result": { "path": "/scratch/shot.png" } }).to_string()
        );
        assert_eq!(native["content"][1]["data"], data);
    }

    #[test]
    fn stdio_loop_answers_lines_reports_parse_errors_and_drops_the_unterminated_tail() {
        let input = concat!(
            "{\"id\":1,\"method\":\"ping\"}\n",
            "\n",
            "not json\n",
            "{\"method\":\"notifications/initialized\"}\n",
            "{\"id\":2,\"method\":\"tools/list\"}\n",
            "\u{FEFF}{\"id\":4,\"method\":\"ping\"}\n", // BOM trimmed like JS
            "\u{85}{\"id\":5,\"method\":\"ping\"}\n",   // NEL kept like JS -> parse error
            "{\"id\":3,\"method\":\"ping\"}"            // no trailing newline: dropped
        );
        let writer = Mutex::new(Vec::new());
        run_security_mcp_server(
            Cursor::new(input.as_bytes().to_vec()),
            &writer,
            &BTreeMap::new(),
            &|_s: &SessionDescriptor, _b: &Value| panic!("no session"),
        )
        .unwrap();
        let out = String::from_utf8(writer.into_inner().unwrap()).unwrap();
        let lines: Vec<Value> = out
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 5, "{out}");
        let parse_errors: Vec<&Value> = lines
            .iter()
            .filter(|l| l["error"]["code"] == -32700)
            .collect();
        assert_eq!(parse_errors.len(), 2, "{out}");
        for parse_error in parse_errors {
            assert_eq!(parse_error["id"], Value::Null);
            assert_eq!(parse_error["error"]["message"], "parse error");
        }
        assert!(
            lines
                .iter()
                .any(|l| l["id"] == 4 && l["result"] == json!({})),
            "BOM-prefixed line must be answered: {out}"
        );
        assert!(
            !lines.iter().any(|l| l["id"] == 5),
            "NEL-prefixed line must not be trimmed: {out}"
        );
        assert!(lines
            .iter()
            .any(|l| l["id"] == 1 && l["result"] == json!({})));
        assert!(lines
            .iter()
            .any(|l| l["id"] == 2 && l["result"]["tools"] == json!([])));
        assert!(
            !lines.iter().any(|l| l["id"] == 3),
            "unterminated tail must be dropped"
        );
    }

    #[test]
    fn stdio_loop_forwards_tools_with_the_env_session() {
        let good = json!({ "url": "http://127.0.0.1:1/operation", "token": "a".repeat(64), "workspace": "/w" }).to_string();
        let env = env(&[(ENV_SECURITY_SESSION, &good)]);
        let input = "{\"id\":7,\"method\":\"tools/call\",\"params\":{\"name\":\"sandbox\",\"arguments\":{\"command\":\"ls\"}}}\n";
        let writer = Mutex::new(Vec::new());
        let invoke = |_s: &SessionDescriptor, body: &Value| {
            assert_eq!(*body, json!({ "kind": "sandbox", "command": "ls" }));
            Ok(SessionInvokeResponse {
                text: "ok".into(),
                ok: true,
            })
        };
        run_security_mcp_server(
            Cursor::new(input.as_bytes().to_vec()),
            &writer,
            &env,
            &invoke,
        )
        .unwrap();
        let out = String::from_utf8(writer.into_inner().unwrap()).unwrap();
        let reply: Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(reply["id"], 7);
        assert_eq!(
            reply["result"],
            json!({ "content": [{ "type": "text", "text": "ok" }] })
        );
    }

    #[test]
    fn invoke_session_posts_the_bearer_token_and_json_body() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut raw: Vec<u8> = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut expected: Option<usize> = None;
            loop {
                let n = stream.read(&mut chunk).unwrap();
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&chunk[..n]);
                if expected.is_none() {
                    if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&raw[..end]).to_ascii_lowercase();
                        let len = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        expected = Some(end + 4 + len);
                    }
                }
                if expected.is_some_and(|e| raw.len() >= e) {
                    break;
                }
            }
            let body = "{\"result\":\"done\"}";
            let _ = stream.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .as_bytes(),
            );
            raw
        });

        let s = SessionDescriptor {
            url: format!("http://127.0.0.1:{port}/operation"),
            token: "b".repeat(64),
            workspace: PathBuf::from("/w"),
        };
        let body = json!({ "kind": "sandbox", "command": "ls" });
        let response = invoke_session(&s, &body, None).unwrap();
        assert!(response.ok);
        assert_eq!(response.text, "{\"result\":\"done\"}");

        let raw = String::from_utf8_lossy(&server.join().unwrap()).to_string();
        let head_end = raw.find("\r\n\r\n").unwrap();
        let head = raw[..head_end].to_ascii_lowercase();
        assert!(head.starts_with("post /operation "), "{head}");
        assert!(
            head.contains(&format!("authorization: bearer {}", "b".repeat(64))),
            "{head}"
        );
        assert!(head.contains("content-type: application/json"), "{head}");
        assert_eq!(&raw[head_end + 4..], body.to_string());
    }

    #[test]
    fn invoke_session_returns_not_ok_for_an_error_status() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut chunk = [0u8; 4096];
            let _ = stream.read(&mut chunk);
            let body = "denied";
            let _ = stream.write_all(
                format!(
                    "HTTP/1.1 403 Forbidden\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .as_bytes(),
            );
        });
        let s = SessionDescriptor {
            url: format!("http://127.0.0.1:{port}/operation"),
            token: "b".repeat(64),
            workspace: PathBuf::from("/w"),
        };
        let response = invoke_session(&s, &json!({ "kind": "manifest" }), None).unwrap();
        assert!(!response.ok);
        assert_eq!(response.text, "denied");
        server.join().unwrap();
    }

    #[test]
    fn invoke_session_honours_an_aborted_signal_before_sending() {
        let signal = AbortSignal::new();
        signal.abort();
        let s = session();
        assert_eq!(
            invoke_session(&s, &json!({}), Some(&signal)),
            Err("aborted".into())
        );
    }
}

//! The live MCP stdio host for `phantombot mcp proxy` — the server side of
//! `src/mcp/proxy.ts`'s `runProxyStdio`.
//!
//! `src/mcp/proxy.ts` speaks MCP over stdio through `@modelcontextprotocol/sdk`
//! (`Server`, `StdioServerTransport`, `server.connect`): a harness spawns
//! `phantombot mcp proxy` as a child and talks newline-delimited JSON-RPC to
//! it. [`crate::mcp_proxy`] already owns the request-handler logic behind the
//! [`ProxyHost`] seam; this module is that host — the JSON-RPC 2.0 framing over
//! a reader/writer plus the adapters that back [`ProxyCatalog`] with the ported
//! tool catalog ([`ToolCatalog`]) and its upstream hub ([`McpHub`]).
//!
//! Methods served, as the SDK Server routes them for the proxy:
//! - `initialize` — negotiates the protocol revision (echo the requested one
//!   when it is in [`SUPPORTED_PROTOCOL_VERSIONS`], else LATEST, as the SDK's
//!   `Server` does) and announces `serverInfo` + `capabilities`
//!   (`tools.listChanged`).
//! - `notifications/initialized`, `notifications/cancelled` — notifications
//!   have no reply; the server ignores them (no `tools/list_changed` before
//!   the handshake completes).
//! - `ping` — `{}` (`Server`'s built-in ping handler).
//! - `tools/list` — `ProxyHandlers::list_tools` (no pagination cursor: the
//!   handler returns the whole live list).
//! - `tools/call` — `ProxyHandlers::call_tool`; when the call loaded a lazy
//!   tool, `notifications/tools/list_changed` is written **before** the
//!   response (`sendToolListChanged`'s write completes synchronously in the
//!   handler, before the SDK sends the result).
//! - anything else with an id — JSON-RPC `-32601 Method not found`.
//!
//! Deliberate divergences from the SDK, noted for parity review:
//! - JSON-RPC batches (a top-level array) are rejected with `-32600 Invalid
//!   Request`: MCP removed batching in 2025-06-18 and this server asks for
//!   2025-11-25.
//! - Malformed `tools/call` params (missing/non-string `name`, or
//!   `arguments` not an object — `null` included) are rejected before the
//!   handler like the SDK's `CallToolRequestSchema` parse, and answered with
//!   `-32603 Internal error` (the SDK's ZodError has no numeric code so
//!   Protocol's error branch maps it to `-32603`). The message is our own
//!   wording, not Zod's JSON issue list.
//! - A line that fails to parse is answered `-32700 Parse error`; the SDK
//!   transport drops it silently (calls `onerror`, no reply).
//! - `initialize` without a string `protocolVersion` (or without
//!   `capabilities` / `clientInfo`) is still answered — the requested
//!   revision falls back to LATEST — where the SDK's `InitializeRequestSchema`
//!   rejects it before the handler.
//! - `id: null` (or any id that is not a string/integer) fails both
//!   `JSONRPCRequestSchema` and `JSONRPCNotificationSchema` and is dropped,
//!   like the SDK transport's unknown-message path.
//! - The read buffer is unbounded; the SDK's `ReadBuffer` caps a buffered
//!   message at 10 MB and closes the transport past it.
//! - A message that is neither a request nor a notification (no `method`) is
//!   ignored — the server sends no requests, so no response is expected.

use std::io::{BufRead, Write};

use serde_json::{json, Map, Value};

use crate::mcp_catalog::{
    CatalogContent, CatalogHub, CatalogResult, CatalogToolSchema, HubSearchResult, HubToolHit,
    HubToolInfo, ToolCatalog,
};
use crate::mcp_hub::McpHub;
use crate::mcp_proxy::{
    proxy_capabilities, proxy_server_info, CallToolOutcome, ProxyCatalog, ProxyHost, SharedHandlers,
};
use crate::mcp_transport::{PROTOCOL_VERSION, SUPPORTED_PROTOCOL_VERSIONS};

/// The method the SDK answers with `{ protocolVersion, capabilities,
/// serverInfo }`.
pub const METHOD_INITIALIZE: &str = "initialize";
/// The server's built-in ping method.
pub const METHOD_PING: &str = "ping";
/// `tools/list`.
pub const METHOD_TOOLS_LIST: &str = "tools/list";
/// `tools/call`.
pub const METHOD_TOOLS_CALL: &str = "tools/call";
/// The list-changed announcement (`sendToolListChanged`).
pub const NOTIFICATION_TOOLS_LIST_CHANGED: &str = "notifications/tools/list_changed";

/// `initialize`'s negotiated revision: the requested one when the SDK accepts
/// it, else LATEST (`Server` in `@modelcontextprotocol/sdk`).
pub fn negotiate_protocol(requested: Option<&str>) -> &'static str {
    match requested {
        Some(v) => SUPPORTED_PROTOCOL_VERSIONS
            .iter()
            .find(|s| **s == v)
            .copied()
            .unwrap_or(PROTOCOL_VERSION),
        None => PROTOCOL_VERSION,
    }
}

/// The `initialize` result for a request's params (`Server.getCapabilities` +
/// the negotiated protocol version).
pub fn initialize_result(params: &Value) -> Value {
    let requested = params.get("protocolVersion").and_then(Value::as_str);
    json!({
        "protocolVersion": negotiate_protocol(requested),
        "capabilities": proxy_capabilities(),
        "serverInfo": proxy_server_info(),
    })
}

fn ok_response(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn notification(method: &str) -> Value {
    json!({ "jsonrpc": "2.0", "method": method })
}

/// `CallToolRequestParamsSchema`: `name` is a required string and
/// `arguments`, when present, a record (a JSON object) — `arguments: null`
/// is rejected by the SDK's Zod schema, not treated as absent.
fn validate_call_tool_params(params: &Value) -> Result<(), String> {
    let Some(obj) = params.as_object() else {
        return Err(format!(
            "Invalid input: expected object, received {}",
            json_type_name(params)
        ));
    };
    match obj.get("name") {
        Some(Value::String(_)) => {}
        Some(other) => {
            return Err(format!(
                "Invalid input: expected string, received {}",
                json_type_name(other)
            ))
        }
        None => return Err("Invalid input: expected string, received undefined".to_string()),
    }
    if let Some(arguments) = obj.get("arguments") {
        if !arguments.is_object() {
            return Err(format!(
                "Invalid input: expected record, received {}",
                json_type_name(arguments)
            ));
        }
    }
    Ok(())
}

/// The JSON type name Zod would print for a received value.
fn json_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// The responses one incoming message produces, in the order they go out.
///
/// `params` is the request's params object (or `{}` when absent), matching
/// what the SDK hands a request handler.
fn handle_request(handlers: &SharedHandlers, msg: &Value) -> Vec<Value> {
    let method = match msg.get("method").and_then(Value::as_str) {
        Some(m) => m,
        // Not a request or notification: the server sent no request, so this
        // is a response we never asked for — ignore it.
        None => return Vec::new(),
    };
    let id_value = msg.get("id");
    let is_notification = id_value.is_none();
    let id = match id_value {
        None => Value::Null,
        Some(v) if v.is_string() || v.is_i64() || v.is_u64() => v.clone(),
        // `RequestIdSchema` is `string | integer`: a message with `id: null`
        // (or a float/object id) fits neither the request nor the
        // notification schema and is dropped, as the SDK transport does.
        Some(_) => return Vec::new(),
    };
    let params = match msg.get("params") {
        None | Some(Value::Null) => Value::Object(Map::new()),
        Some(v) => v.clone(),
    };

    match method {
        METHOD_INITIALIZE => {
            if is_notification {
                return Vec::new();
            }
            vec![ok_response(id, initialize_result(&params))]
        }
        METHOD_PING => {
            if is_notification {
                return Vec::new();
            }
            vec![ok_response(id, json!({}))]
        }
        METHOD_TOOLS_LIST => {
            if is_notification {
                return Vec::new();
            }
            let result = handlers.borrow_mut().list_tools();
            vec![ok_response(id, result)]
        }
        METHOD_TOOLS_CALL => {
            if is_notification {
                return Vec::new();
            }
            // `parseWithCompat(CallToolRequestSchema, request)` runs before
            // the handler; a schema failure is a ZodError (no numeric code) →
            // Protocol answers `-32603 Internal error` with its message.
            if let Err(message) = validate_call_tool_params(&params) {
                return vec![error_response(id, -32603, &message)];
            }
            match handlers.borrow_mut().call_tool(&params) {
                Ok(CallToolOutcome {
                    result,
                    list_changed,
                }) => {
                    // `sendToolListChanged()` writes synchronously inside the
                    // handler, before Protocol sends the tools/call result.
                    let mut out = Vec::new();
                    if list_changed {
                        out.push(notification(NOTIFICATION_TOOLS_LIST_CHANGED));
                    }
                    out.push(ok_response(id, result));
                    out
                }
                Err(message) => vec![error_response(id, -32603, &message)],
            }
        }
        // Notifications (initialized, cancelled, progress, ...) never get a
        // reply; an unknown notification is simply dropped, as the SDK does.
        _ if is_notification => Vec::new(),
        _ => vec![error_response(id, -32601, "Method not found")],
    }
}

/// `StdioServerTransport` on a reader/writer pair: newline-delimited JSON-RPC
/// on the proxy's stdin/stdout.
///
/// `connect` stores the handlers; `wait_closed` drives the message loop and
/// returns when the reader hits EOF — the harness disconnected, which is what
/// the SDK's `transport.onclose` resolves on.
pub struct StdioProxyHost<R: BufRead, W: Write> {
    reader: R,
    writer: W,
    handlers: Option<SharedHandlers>,
}

impl<R: BufRead, W: Write> StdioProxyHost<R, W> {
    pub fn new(reader: R, writer: W) -> Self {
        Self {
            reader,
            writer,
            handlers: None,
        }
    }

    /// `StdioServerTransport` frames one JSON message per line; blank lines
    /// carry nothing and are skipped.
    fn serve_line(&mut self, handlers: &SharedHandlers, line: &str) -> Result<(), String> {
        let text = line.trim();
        if text.is_empty() {
            return Ok(());
        }
        let msg: Value = match serde_json::from_str(text) {
            Ok(v) => v,
            Err(_) => {
                return self.write_message(&error_response(Value::Null, -32700, "Parse error"));
            }
        };
        if msg.is_array() {
            return self.write_message(&error_response(Value::Null, -32600, "Invalid Request"));
        }
        for reply in handle_request(handlers, &msg) {
            self.write_message(&reply)?;
        }
        Ok(())
    }

    fn write_message(&mut self, msg: &Value) -> Result<(), String> {
        let mut line = serde_json::to_string(msg).map_err(|e| e.to_string())?;
        line.push('\n');
        self.writer
            .write_all(line.as_bytes())
            .and_then(|_| self.writer.flush())
            .map_err(|e| format!("stdio write failed: {e}"))
    }
}

impl<R: BufRead, W: Write> ProxyHost for StdioProxyHost<R, W> {
    /// `server.connect(new StdioServerTransport())`: the handlers are wired
    /// before the first message is read.
    fn connect(&mut self, handlers: SharedHandlers) -> Result<(), String> {
        self.handlers = Some(handlers);
        Ok(())
    }

    /// `transport.onclose`: read until the harness closes the pipe.
    fn wait_closed(&mut self) -> Result<(), String> {
        let Some(handlers) = self.handlers.clone() else {
            return Err("stdio host not connected".to_string());
        };
        let mut line = String::new();
        loop {
            line.clear();
            let n = self
                .reader
                .read_line(&mut line)
                .map_err(|e| format!("stdio read failed: {e}"))?;
            if n == 0 {
                return Ok(());
            }
            self.serve_line(&handlers, &line)?;
        }
    }
}

// ── catalog adapters ──────────────────────────────────────────────────────

/// `CatalogToolSchema` → the `tools/list` entry the SDK serialises.
pub fn schema_json(schema: &CatalogToolSchema) -> Value {
    json!({
        "name": schema.name,
        "description": schema.description,
        "inputSchema": Value::Object(schema.input_schema.clone()),
    })
}

/// `CatalogResult` → the `tools/call` result (`{ ...result, content: result.
/// content.map(c => ({ ...c })) }`).
pub fn result_json(result: &CatalogResult) -> Value {
    let content: Vec<Value> = result
        .content
        .iter()
        .map(|c| match c {
            CatalogContent::Text { text } => json!({ "type": "text", "text": text }),
            CatalogContent::Image { data, mime_type } => {
                json!({ "type": "image", "data": data, "mimeType": mime_type })
            }
        })
        .collect();
    let mut out = Map::new();
    out.insert("content".into(), Value::Array(content));
    if result.is_error == Some(true) {
        out.insert("isError".into(), Value::Bool(true));
    }
    if let Some(structured) = &result.structured_content {
        out.insert(
            "structuredContent".into(),
            Value::Object(structured.clone()),
        );
    }
    Value::Object(out)
}

/// The shared [`ToolCatalog`] (`src/pbot/catalog.ts`) behind the proxy's
/// [`ProxyCatalog`] seam: the live schema list and the catalog's own `call`.
pub struct CatalogProxy<C> {
    catalog: ToolCatalog<C>,
}

impl<C> CatalogProxy<C> {
    pub fn new(catalog: ToolCatalog<C>) -> Self {
        Self { catalog }
    }

    pub fn catalog(&self) -> &ToolCatalog<C> {
        &self.catalog
    }

    pub fn catalog_mut(&mut self) -> &mut ToolCatalog<C> {
        &mut self.catalog
    }
}

impl<C> ProxyCatalog for CatalogProxy<C> {
    fn active_tools(&self) -> Vec<Value> {
        self.catalog
            .active_tools()
            .iter()
            .map(schema_json)
            .collect()
    }

    fn call(&mut self, name: &str, args: &Map<String, Value>) -> Value {
        let value = Value::Object(args.clone());
        result_json(&self.catalog.call(name, &value))
    }

    fn close(&mut self) -> Result<(), String> {
        self.catalog.close();
        Ok(())
    }
}

/// The upstream hub [`ToolCatalog`] wants (`CatalogHub`), over the real
/// [`McpHub`] (`src/mcp/hub.ts`).
pub struct HubCatalog {
    hub: McpHub,
}

impl HubCatalog {
    pub fn new(hub: McpHub) -> Self {
        Self { hub }
    }

    pub fn hub(&self) -> &McpHub {
        &self.hub
    }

    pub fn hub_mut(&mut self) -> &mut McpHub {
        &mut self.hub
    }
}

impl CatalogHub for HubCatalog {
    fn search(&mut self, query: &str) -> HubSearchResult {
        let (hits, errors) = self.hub.search(query);
        HubSearchResult {
            hits: hits
                .into_iter()
                .map(|h| HubToolHit {
                    qualified_name: h.qualified_name,
                    // TS: `h.tool.description ?? ""`.
                    description: Some(h.tool.description.unwrap_or_default()),
                })
                .collect(),
            errors,
        }
    }

    fn tools(&mut self, server: &str) -> Result<Vec<HubToolInfo>, String> {
        Ok(self
            .hub
            .tools(server)?
            .into_iter()
            .map(|t| HubToolInfo {
                name: t.name,
                description: t.description,
                input_schema: t.input_schema,
            })
            .collect())
    }

    fn call(&mut self, server: &str, tool: &str, args: &Value) -> Result<Value, String> {
        let map = match args {
            Value::Object(m) => m.clone(),
            _ => Map::new(),
        };
        self.hub.call(server, tool, &map)
    }

    fn close(&mut self) {
        self.hub.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::io::Cursor;
    use std::rc::Rc;

    use crate::mcp_proxy::ProxyServer;

    /// A catalog that starts with one tool, loads a second on `describe`, and
    /// records what it was asked.
    struct GrowingCatalog {
        loaded: Vec<Value>,
        closed: Rc<RefCell<usize>>,
    }

    impl GrowingCatalog {
        fn new() -> Self {
            Self {
                loaded: Vec::new(),
                closed: Rc::new(RefCell::new(0)),
            }
        }
    }

    impl ProxyCatalog for GrowingCatalog {
        fn active_tools(&self) -> Vec<Value> {
            let mut tools = vec![json!({
                "name": "pbot_tools",
                "description": "discovery",
                "inputSchema": { "type": "object", "properties": {} },
            })];
            tools.extend(self.loaded.iter().cloned());
            tools
        }

        fn call(&mut self, name: &str, args: &Map<String, Value>) -> Value {
            if name == "pbot_tools" {
                if args.get("action").and_then(Value::as_str) == Some("describe") {
                    self.loaded.push(json!({
                        "name": "pbot_task",
                        "description": "scheduling",
                        "inputSchema": { "type": "object", "properties": {} },
                    }));
                    return json!({ "content": [{ "type": "text", "text": "loaded" }] });
                }
                return json!({ "content": [{ "type": "text", "text": "ok" }] });
            }
            json!({ "content": [{ "type": "text", "text": format!("called {name}") }], "isError": true })
        }

        fn close(&mut self) -> Result<(), String> {
            *self.closed.borrow_mut() += 1;
            Ok(())
        }
    }

    fn run(lines: &str) -> (Vec<Value>, Rc<RefCell<usize>>) {
        let catalog = GrowingCatalog::new();
        let closed = Rc::clone(&catalog.closed);
        let handlers = Rc::new(RefCell::new(
            Box::new(ProxyServer::new(catalog)) as Box<dyn crate::mcp_proxy::ProxyHandlers>
        ));
        let mut host = StdioProxyHost::new(Cursor::new(lines.as_bytes().to_vec()), Vec::new());
        ProxyHost::connect(&mut host, Rc::clone(&handlers)).unwrap();
        ProxyHost::wait_closed(&mut host).unwrap();
        handlers.borrow_mut().close().unwrap();
        let out = String::from_utf8(host.writer.clone()).unwrap();
        let messages = out
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .collect();
        (messages, closed)
    }

    #[test]
    fn initialize_negotiates_the_protocol_version_like_the_sdk() {
        assert_eq!(negotiate_protocol(Some(PROTOCOL_VERSION)), PROTOCOL_VERSION);
        assert_eq!(negotiate_protocol(Some("2024-11-05")), "2024-11-05");
        // A revision the SDK does not know falls back to LATEST.
        assert_eq!(negotiate_protocol(Some("1999-01-01")), PROTOCOL_VERSION);
        assert_eq!(negotiate_protocol(None), PROTOCOL_VERSION);

        let (msgs, _) = run(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"claude","version":"1"}}}
"#,
        );
        assert_eq!(msgs.len(), 1);
        let result = &msgs[0]["result"];
        assert_eq!(result["protocolVersion"], "2024-11-05");
        assert_eq!(result["serverInfo"]["name"], "phantombot-mcp-proxy");
        assert_eq!(result["capabilities"]["tools"]["listChanged"], true);
    }

    #[test]
    fn notifications_get_no_reply_and_the_handshake_is_served_in_order() {
        let (msgs, _) = run(concat!(
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":"p1","method":"ping"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
            "\n",
        ));
        assert_eq!(msgs.len(), 2);
        assert_eq!(
            msgs[0],
            json!({ "jsonrpc": "2.0", "id": "p1", "result": {} })
        );
        assert_eq!(msgs[1]["id"], 2);
        assert_eq!(msgs[1]["result"]["tools"][0]["name"], "pbot_tools");
    }

    #[test]
    fn tools_call_announces_list_changed_when_a_lazy_tool_loads() {
        let (msgs, _) = run(concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"pbot_tools","arguments":{"action":"describe","name":"pbot_task"}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"pbot_task","arguments":{}}}"#,
            "\n",
        ));
        assert_eq!(msgs.len(), 3);
        // The announcement is written before the tools/call response, as the
        // SDK handler's synchronous sendToolListChanged lands first.
        assert_eq!(msgs[0]["method"], NOTIFICATION_TOOLS_LIST_CHANGED);
        assert!(msgs[0].get("id").is_none());
        assert_eq!(msgs[1]["id"], 1);
        assert_eq!(msgs[1]["result"]["content"][0]["text"], "loaded");
        assert_eq!(msgs[2]["id"], 2);
        assert_eq!(msgs[2]["result"]["isError"], true);
    }

    #[test]
    fn a_call_that_does_not_load_a_tool_sends_no_announcement() {
        let (msgs, _) = run(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"pbot_tools","arguments":{"action":"search"}}}
"#,
        );
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["result"]["content"][0]["text"], "ok");
    }

    #[test]
    fn malformed_tools_call_params_are_internal_errors_and_unknown_methods_are_not_found() {
        let (msgs, _) = run(concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":7}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"pbot_tools","arguments":null}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"pbot_tools","arguments":[1]}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":5,"method":"resources/list"}"#,
            "\n",
        ));
        assert_eq!(msgs.len(), 5);
        // CallToolRequestSchema failures: -32603 (the SDK's ZodError has no
        // numeric code), and `arguments: null` is rejected, not treated as `{}`.
        for (i, msg) in msgs.iter().enumerate().take(4) {
            assert_eq!(msg["error"]["code"], -32603, "case {}", i + 1);
            assert!(msg.get("result").is_none());
        }
        assert!(msgs[2]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("null"));
        assert_eq!(msgs[4]["error"]["code"], -32601);
        assert_eq!(msgs[4]["error"]["message"], "Method not found");
    }

    #[test]
    fn a_null_request_id_is_dropped_like_the_sdk_transport() {
        let (msgs, _) = run(concat!(
            r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":1.5,"method":"ping"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
            "\n",
        ));
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["id"], 2);
    }

    #[test]
    fn a_parse_error_and_a_batch_are_rejected_without_stopping_the_loop() {
        let (msgs, _) = run(concat!(
            "{not json",
            "\n",
            r#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":9,"method":"ping"}"#,
            "\n",
        ));
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0]["error"]["code"], -32700);
        assert_eq!(msgs[0]["id"], Value::Null);
        assert_eq!(msgs[1]["error"]["code"], -32600);
        assert_eq!(msgs[2]["result"], json!({}));
    }

    #[test]
    fn blank_lines_are_ignored_and_eof_closes_the_catalog() {
        let (msgs, closed) = run("\n\n   \n");
        assert!(msgs.is_empty());
        assert_eq!(*closed.borrow(), 1);
    }

    #[test]
    fn wait_closed_without_connect_is_an_error() {
        let mut host = StdioProxyHost::new(Cursor::new(Vec::new()), Vec::new());
        assert!(ProxyHost::wait_closed(&mut host).is_err());
    }

    #[test]
    fn result_json_and_schema_json_match_the_sdk_shapes() {
        let schema = CatalogToolSchema {
            name: "pbot_memory".into(),
            description: "memory".into(),
            input_schema: Map::new(),
        };
        assert_eq!(
            schema_json(&schema),
            json!({ "name": "pbot_memory", "description": "memory", "inputSchema": {} })
        );

        let mut structured = Map::new();
        structured.insert("n".into(), json!(3));
        let result = CatalogResult {
            content: vec![
                CatalogContent::Text { text: "hi".into() },
                CatalogContent::Image {
                    data: "AA==".into(),
                    mime_type: "image/png".into(),
                },
            ],
            is_error: Some(true),
            structured_content: Some(structured.clone()),
        };
        assert_eq!(
            result_json(&result),
            json!({
                "content": [
                    { "type": "text", "text": "hi" },
                    { "type": "image", "data": "AA==", "mimeType": "image/png" },
                ],
                "isError": true,
                "structuredContent": { "n": 3 },
            })
        );
        let ok = CatalogResult {
            content: vec![CatalogContent::Text { text: "x".into() }],
            is_error: None,
            structured_content: None,
        };
        assert_eq!(
            result_json(&ok),
            json!({ "content": [{ "type": "text", "text": "x" }] })
        );
    }

    #[test]
    fn catalog_proxy_serves_the_tool_catalog_and_closes_its_hub() {
        use crate::mcp_catalog::PbotToolOutput;

        struct Echo;
        impl crate::mcp_catalog::PbotTool<()> for Echo {
            fn name(&self) -> &str {
                "pbot_task"
            }
            fn description(&self) -> &str {
                "memory"
            }
            fn input_schema(&self) -> Map<String, Value> {
                Map::new()
            }
            fn run(&self, args: &Value, _ctx: &()) -> PbotToolOutput {
                PbotToolOutput {
                    text: format!(
                        "echo:{}",
                        args.get("q").and_then(Value::as_str).unwrap_or("")
                    ),
                    is_error: None,
                }
            }
        }

        struct Closed(Rc<RefCell<usize>>);
        impl CatalogHub for Closed {
            fn search(&mut self, _q: &str) -> HubSearchResult {
                HubSearchResult::default()
            }
            fn tools(&mut self, _s: &str) -> Result<Vec<HubToolInfo>, String> {
                Ok(Vec::new())
            }
            fn call(&mut self, _s: &str, _t: &str, _a: &Value) -> Result<Value, String> {
                Err("no call".into())
            }
            fn close(&mut self) {
                *self.0.borrow_mut() += 1;
            }
        }

        let closed = Rc::new(RefCell::new(0));
        let closer = Rc::clone(&closed);
        let catalog = ToolCatalog::<()>::new(
            (),
            vec![Box::new(Echo) as Box<dyn crate::mcp_catalog::PbotTool<()>>],
            Some(Box::new(move || {
                Some(Box::new(Closed(closer)) as Box<dyn CatalogHub>)
            })),
        );
        let mut proxy = CatalogProxy::new(catalog);

        // The eager core + discovery tool on the first list.
        let names: Vec<String> = proxy
            .active_tools()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(names, vec!["pbot_tools"]);

        // A pbot tool call round-trips through the catalog.
        let mut args = Map::new();
        args.insert("q".into(), json!("hi"));
        let called = proxy.call("pbot_task", &args);
        assert_eq!(called["content"][0]["text"], "echo:hi");
        assert!(called.get("isError").is_none());

        // A discovery search opens the hub lazily; close() then reaches it.
        let mut search = Map::new();
        search.insert("action".into(), json!("search"));
        search.insert("query".into(), json!("x"));
        let _ = proxy.call("pbot_tools", &search);
        proxy.close().unwrap();
        assert_eq!(*closed.borrow(), 1);

        // A discovery describe loads a lazy tool for the live list: the
        // catalog held only `pbot_tools` before, so this proves the load.
        let mut describe = Map::new();
        describe.insert("action".into(), json!("describe"));
        describe.insert("name".into(), json!("pbot_task"));
        let _ = proxy.call("pbot_tools", &describe);
        let names: Vec<String> = proxy
            .active_tools()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(names, vec!["pbot_tools", "pbot_task"]);

        // Unknown action is an isError result, never a panic.
        let mut bad = Map::new();
        bad.insert("action".into(), json!("nope"));
        let out = proxy.call("pbot_tools", &bad);
        assert_eq!(out["isError"], true);
    }
}

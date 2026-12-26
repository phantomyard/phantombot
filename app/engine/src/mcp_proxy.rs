//! Loopback MCP proxy (`src/mcp/proxy.ts`), R6.
//!
//! The single aggregated MCP server phantombot re-exposes to MCP-native
//! harnesses (Claude via `--mcp-config`, Codex via `mcp_servers`). It speaks
//! MCP over stdio (a harness spawns it as `phantombot mcp proxy`) and serves
//! the shared tool catalog (`src/pbot/catalog.ts`): the eager core
//! `pbot_memory`, `pbot_vault` and the discovery tool `pbot_tools` from the
//! first `tools/list`, and every lazy tool (other `pbot_*`, every
//! `<server>__<tool>`) once `pbot_tools describe` loads it — announced with
//! `tools/list_changed` so the harness re-lists.
//!
//! TypeScript delegates the protocol framing to `@modelcontextprotocol/sdk`
//! (`Server`, `StdioServerTransport`). That SDK is not ported yet, so the live
//! server + stdio transport sit behind the [`ProxyHost`] seam and the code here
//! owns what TS owns: the request-handler logic (`tools/list`, `tools/call`),
//! the copy of the catalog result, and the `tools/list_changed` decision.
//!
//! Divergences from TypeScript, noted for parity review:
//! - The SDK validates `req.params` before the handler runs. The native
//!   [`ProxyServer::call_tool`] repeats that validation (`name` a string,
//!   `arguments` an object when present — `null` is rejected as the SDK's
//!   `CallToolRequestParamsSchema` does) and reports an error instead of a
//!   panic. The stdio host maps a schema failure to `-32603` like the SDK.
//! - `{ ...result, content: result.content.map(c => ({ ...c })) }` is a deep
//!   clone over `serde_json::Value`. A result without a `content` array is
//!   passed through as-is rather than throwing (`result.content.map` would
//!   TypeError in TS); the catalog always returns `content`.

use std::cell::RefCell;
use std::rc::Rc;

use serde_json::{json, Map, Value};

/// The SDK Server name the proxy announces (`new Server({ name })`).
pub const PROXY_SERVER_NAME: &str = "phantombot-mcp-proxy";

/// The SDK Server version (`VERSION`).
pub fn proxy_server_version() -> &'static str {
    crate::version::VERSION
}

/// `{ name, version }` handed to the SDK Server constructor.
pub fn proxy_server_info() -> Value {
    json!({ "name": PROXY_SERVER_NAME, "version": proxy_server_version() })
}

/// Server capabilities: `tools.listChanged = true` — a lazy tool loaded by
/// `pbot_tools describe` changes the list mid-session.
pub fn proxy_capabilities() -> Value {
    json!({ "tools": { "listChanged": true } })
}

/// The shared tool catalog the proxy serves (`ToolCatalog` in
/// `src/pbot/catalog.ts`).
pub trait ProxyCatalog {
    /// `catalog.activeTools()`: the live list (eager core + everything
    /// described so far), each entry a `CatalogToolSchema` JSON object.
    fn active_tools(&self) -> Vec<Value>;

    /// `catalog.call(name, args)`: run any catalog tool by name. Catalog
    /// failures are `isError` results, never a transport error.
    fn call(&mut self, name: &str, args: &Map<String, Value>) -> Value;

    /// `catalog.close()`: close upstream MCP connections (the hub).
    fn close(&mut self) -> Result<(), String>;
}

/// Outcome of one `tools/call`: the result to hand the harness and whether it
/// must be told to re-list (`tools/list_changed`).
#[derive(Debug, Clone, PartialEq)]
pub struct CallToolOutcome {
    pub result: Value,
    pub list_changed: bool,
}

/// The proxy's request handlers, backed by the shared catalog.
pub struct ProxyServer<C: ProxyCatalog> {
    catalog: C,
}

impl<C: ProxyCatalog> ProxyServer<C> {
    pub fn new(catalog: C) -> Self {
        ProxyServer { catalog }
    }

    pub fn catalog(&self) -> &C {
        &self.catalog
    }

    pub fn catalog_mut(&mut self) -> &mut C {
        &mut self.catalog
    }

    /// `ListToolsRequestSchema` handler: `{ tools: activeTools() }`.
    pub fn list_tools(&self) -> Value {
        json!({ "tools": self.catalog.active_tools() })
    }

    /// `CallToolRequestSchema` handler (`req.params` = `{ name, arguments }`).
    ///
    /// Runs the catalog call, then compares the active tool count before/after:
    /// a `pbot_tools describe` that loaded a lazy tool flips `list_changed` so
    /// the host emits `tools/list_changed` (best effort — a harness that
    /// ignores it still has `pbot_tools call`).
    pub fn call_tool(&mut self, params: &Value) -> Result<CallToolOutcome, String> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| "invalid params: 'name' must be a string".to_string())?;
        // `CallToolRequestParamsSchema`: `arguments` is
        // `z.record(z.string(), z.unknown()).optional()` — `null` is rejected
        // by the schema, only an absent `arguments` is empty.
        let args = match params.get("arguments") {
            None => Map::new(),
            Some(Value::Object(map)) => map.clone(),
            Some(_) => return Err("invalid params: 'arguments' must be an object".to_string()),
        };
        let before = self.catalog.active_tools().len();
        let result = self.catalog.call(name, &args);
        let list_changed = self.catalog.active_tools().len() != before;
        Ok(CallToolOutcome {
            result: copy_result(&result),
            list_changed,
        })
    }

    /// `catalog.close()` — close the hub's upstream connections.
    pub fn close(&mut self) -> Result<(), String> {
        self.catalog.close()
    }
}

/// `{ ...result, content: result.content.map((c) => ({ ...c })) }`: a fresh
/// copy of the catalog result (the SDK's result object is its own value).
fn copy_result(result: &Value) -> Value {
    match result {
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, value) in map {
                let copied = if key == "content" {
                    match value {
                        Value::Array(blocks) => Value::Array(
                            blocks
                                .iter()
                                .map(|block| match block {
                                    Value::Object(_) => block.clone(),
                                    other => other.clone(),
                                })
                                .collect(),
                        ),
                        other => other.clone(),
                    }
                } else {
                    value.clone()
                };
                out.insert(key.clone(), copied);
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// What the live SDK server calls on each request.
pub trait ProxyHandlers {
    /// `tools/list`.
    fn list_tools(&mut self) -> Value;

    /// `tools/call` — `params` is the request's params object.
    fn call_tool(&mut self, params: &Value) -> Result<CallToolOutcome, String>;

    /// Close the catalog after the transport closes.
    fn close(&mut self) -> Result<(), String>;
}

impl<C: ProxyCatalog> ProxyHandlers for ProxyServer<C> {
    fn list_tools(&mut self) -> Value {
        ProxyServer::list_tools(self)
    }

    fn call_tool(&mut self, params: &Value) -> Result<CallToolOutcome, String> {
        ProxyServer::call_tool(self, params)
    }

    fn close(&mut self) -> Result<(), String> {
        ProxyServer::close(self)
    }
}

/// Handlers shared between the proxy and the live SDK server, which invokes
/// them asynchronously when a request arrives.
pub type SharedHandlers = Rc<RefCell<Box<dyn ProxyHandlers>>>;

/// The live MCP SDK server + stdio transport (`Server`,
/// `StdioServerTransport`, `server.connect`). Not ported yet: the host routes
/// `tools/list` to [`ProxyHandlers::list_tools`], `tools/call` to
/// [`ProxyHandlers::call_tool`] (emitting `sendToolListChanged` when
/// `list_changed`), and resolves [`ProxyHost::wait_closed`] when the harness
/// disconnects.
pub trait ProxyHost {
    /// `new Server({ name: PROXY_SERVER_NAME, version: VERSION },
    /// { capabilities: { tools: { listChanged: true } } })`, wire the handlers,
    /// and `await server.connect(new StdioServerTransport())`.
    fn connect(&mut self, handlers: SharedHandlers) -> Result<(), String>;

    /// Resolve when the transport closes (`transport.onclose`).
    fn wait_closed(&mut self) -> Result<(), String>;
}

/// `runProxyStdio(catalog)`: serve the proxy on stdio until the transport
/// closes, then close the catalog (and its MCP hub).
pub fn run_proxy_stdio<C: ProxyCatalog + 'static, H: ProxyHost>(
    catalog: C,
    host: &mut H,
) -> Result<(), String> {
    let handlers: SharedHandlers = Rc::new(RefCell::new(Box::new(ProxyServer::new(catalog))));
    host.connect(Rc::clone(&handlers))?;
    let served = host.wait_closed();
    // `transport.onclose` still fires when the stream errors (EPIPE on a
    // closed stdout, ...): close the handlers before propagating the error.
    let closed = handlers.borrow_mut().close();
    served?;
    closed
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    const EAGER: [&str; 3] = ["pbot_memory", "pbot_vault", "pbot_tools"];

    fn schema(name: &str) -> Value {
        json!({
            "name": name,
            "description": format!("{name} description"),
            "inputSchema": { "type": "object", "properties": {} },
        })
    }

    /// Emulates the shared catalog: the eager core on the first list, a lazy
    /// tool loaded by `pbot_tools describe`, and recorded calls.
    struct FakeCatalog {
        loaded: Vec<Value>,
        calls: Vec<(String, Map<String, Value>)>,
        closed: Rc<RefCell<usize>>,
    }

    impl FakeCatalog {
        fn new() -> Self {
            FakeCatalog {
                loaded: Vec::new(),
                calls: Vec::new(),
                closed: Rc::new(RefCell::new(0)),
            }
        }
    }

    impl ProxyCatalog for FakeCatalog {
        fn active_tools(&self) -> Vec<Value> {
            let mut tools: Vec<Value> = EAGER.iter().map(|n| schema(n)).collect();
            tools.extend(self.loaded.iter().cloned());
            tools
        }

        fn call(&mut self, name: &str, args: &Map<String, Value>) -> Value {
            self.calls.push((name.to_string(), args.clone()));
            if name == "pbot_tools" {
                if let Some(Value::String(action)) = args.get("action") {
                    if action == "describe" {
                        if let Some(Value::String(target)) = args.get("name") {
                            if !EAGER.contains(&target.as_str()) {
                                self.loaded.push(schema(target));
                            }
                        }
                        return json!({
                            "content": [{ "type": "text", "text": "described" }],
                        });
                    }
                }
            }
            if name == "echo__mixed" {
                return json!({
                    "content": [{ "type": "text", "text": "summary" }],
                    "structuredContent": { "answer": 42 },
                });
            }
            if name.starts_with("nope") {
                return json!({
                    "content": [{ "type": "text", "text": format!("unknown tool '{name}'") }],
                    "isError": true,
                });
            }
            json!({
                "content": [{ "type": "text", "text": format!("called {name}") }],
            })
        }

        fn close(&mut self) -> Result<(), String> {
            *self.closed.borrow_mut() += 1;
            Ok(())
        }
    }

    fn tool_names(list: &Value) -> Vec<String> {
        list["tools"]
            .as_array()
            .expect("tools array")
            .iter()
            .map(|t| t["name"].as_str().expect("tool name").to_string())
            .collect()
    }

    #[test]
    fn server_identity_and_capabilities_match_the_ts_constructor() {
        assert_eq!(PROXY_SERVER_NAME, "phantombot-mcp-proxy");
        assert_eq!(proxy_server_version(), crate::version::VERSION);
        assert_eq!(
            proxy_server_info(),
            json!({ "name": "phantombot-mcp-proxy", "version": crate::version::VERSION })
        );
        assert_eq!(
            proxy_capabilities(),
            json!({ "tools": { "listChanged": true } })
        );
    }

    #[test]
    fn first_tools_list_is_only_the_eager_core() {
        let server = ProxyServer::new(FakeCatalog::new());
        let list = server.list_tools();
        assert_eq!(
            tool_names(&list),
            vec!["pbot_memory", "pbot_vault", "pbot_tools"]
        );
        // The schema objects are carried through untouched (name/description/
        // inputSchema), so the harness sees the catalog's own shape.
        assert_eq!(list["tools"][0], schema("pbot_memory"));
    }

    #[test]
    fn describe_loads_a_lazy_tool_and_flags_list_changed() {
        let mut server = ProxyServer::new(FakeCatalog::new());
        let params = json!({
            "name": "pbot_tools",
            "arguments": { "action": "describe", "name": "echo__echo" },
        });
        let outcome = server.call_tool(&params).expect("call succeeds");
        assert!(outcome.list_changed);
        assert_eq!(outcome.result["content"][0]["text"], "described");
        assert!(tool_names(&server.list_tools()).contains(&"echo__echo".to_string()));
    }

    #[test]
    fn a_call_that_does_not_grow_the_list_does_not_flag_list_changed() {
        let mut server = ProxyServer::new(FakeCatalog::new());
        // Describing an eager tool loads nothing.
        let eager = json!({
            "name": "pbot_tools",
            "arguments": { "action": "describe", "name": "pbot_memory" },
        });
        assert!(!server.call_tool(&eager).expect("call").list_changed);
        // An ordinary tool call never changes the list.
        let call = json!({ "name": "echo__echo", "arguments": { "message": "hi" } });
        let outcome = server.call_tool(&call).expect("call");
        assert!(!outcome.list_changed);
        assert_eq!(outcome.result["content"][0]["text"], "called echo__echo");
    }

    #[test]
    fn an_error_result_is_returned_not_a_transport_failure() {
        let mut server = ProxyServer::new(FakeCatalog::new());
        let outcome = server
            .call_tool(&json!({ "name": "nope__nothing", "arguments": {} }))
            .expect("protocol call succeeds");
        assert_eq!(outcome.result["isError"], true);
        assert_eq!(
            outcome.result["content"][0]["text"],
            "unknown tool 'nope__nothing'"
        );
        assert!(!outcome.list_changed);
    }

    #[test]
    fn structured_content_and_content_blocks_survive_the_proxy_copy() {
        let mut server = ProxyServer::new(FakeCatalog::new());
        let outcome = server
            .call_tool(&json!({ "name": "echo__mixed", "arguments": {} }))
            .expect("call");
        assert_eq!(outcome.result["structuredContent"], json!({ "answer": 42 }));
        assert_eq!(
            outcome.result["content"],
            json!([{ "type": "text", "text": "summary" }])
        );
    }

    #[test]
    fn missing_arguments_default_to_an_empty_object_and_null_is_rejected() {
        let mut server = ProxyServer::new(FakeCatalog::new());
        let outcome = server
            .call_tool(&json!({ "name": "echo__echo" }))
            .expect("call");
        assert_eq!(outcome.result["content"][0]["text"], "called echo__echo");
        assert!(server.catalog().calls[0].1.is_empty());

        // `arguments` is `z.record(z.string(), z.unknown()).optional()`:
        // `null` fails the schema rather than meaning absent.
        assert!(server
            .call_tool(&json!({ "name": "echo__echo", "arguments": null }))
            .is_err());
        assert_eq!(server.catalog().calls.len(), 1);
    }

    #[test]
    fn arguments_are_forwarded_unchanged() {
        let mut server = ProxyServer::new(FakeCatalog::new());
        let params = json!({
            "name": "echo__echo",
            "arguments": { "message": "through proxy", "n": 3, "nested": { "ok": true } },
        });
        server.call_tool(&params).expect("call");
        let (name, args) = &server.catalog().calls[0];
        assert_eq!(name, "echo__echo");
        assert_eq!(args["message"], "through proxy");
        assert_eq!(args["n"], 3);
        assert_eq!(args["nested"]["ok"], true);
    }

    #[test]
    fn malformed_params_are_a_protocol_error_not_a_panic() {
        let mut server = ProxyServer::new(FakeCatalog::new());
        assert!(server.call_tool(&json!({})).is_err());
        assert!(server.call_tool(&json!({ "name": 7 })).is_err());
        assert!(server
            .call_tool(&json!({ "name": "echo__echo", "arguments": ["x"] }))
            .is_err());
        assert!(server.catalog().calls.is_empty());
    }

    #[test]
    fn handlers_trait_delegates_to_the_server() {
        let mut handlers: Box<dyn ProxyHandlers> = Box::new(ProxyServer::new(FakeCatalog::new()));
        let list = handlers.list_tools();
        assert_eq!(tool_names(&list).len(), 3);
        let outcome = handlers
            .call_tool(&json!({ "name": "echo__echo", "arguments": {} }))
            .expect("call");
        assert_eq!(outcome.result["content"][0]["text"], "called echo__echo");
        handlers.close().expect("close");
    }

    /// Scripted stdio host: records connect/wait_closed and drives one
    /// tools/list + tools/call between them.
    struct FakeHost {
        served: Rc<RefCell<Vec<String>>>,
        connect_error: Option<String>,
        wait_error: Option<String>,
        closed_handlers_at_disconnect: Rc<RefCell<bool>>,
    }

    impl ProxyHost for FakeHost {
        fn connect(&mut self, handlers: SharedHandlers) -> Result<(), String> {
            if let Some(err) = &self.connect_error {
                return Err(err.clone());
            }
            let list = handlers.borrow_mut().list_tools();
            self.served
                .borrow_mut()
                .push(format!("list:{}", tool_names(&list).join(",")));
            let params = json!({
                "name": "pbot_tools",
                "arguments": { "action": "describe", "name": "echo__echo" },
            });
            let outcome = handlers.borrow_mut().call_tool(&params)?;
            self.served
                .borrow_mut()
                .push(format!("changed:{}", outcome.list_changed));
            Ok(())
        }

        fn wait_closed(&mut self) -> Result<(), String> {
            *self.closed_handlers_at_disconnect.borrow_mut() = true;
            match &self.wait_error {
                Some(err) => Err(err.clone()),
                None => Ok(()),
            }
        }
    }

    #[test]
    fn run_proxy_stdio_connects_serves_then_closes_the_catalog() {
        let catalog = FakeCatalog::new();
        let closed = Rc::clone(&catalog.closed);
        let served = Rc::new(RefCell::new(Vec::new()));
        let at_disconnect = Rc::new(RefCell::new(false));
        let mut host = FakeHost {
            served: Rc::clone(&served),
            connect_error: None,
            wait_error: None,
            closed_handlers_at_disconnect: Rc::clone(&at_disconnect),
        };
        run_proxy_stdio(catalog, &mut host).expect("serves");
        assert_eq!(
            *served.borrow(),
            vec![
                "list:pbot_memory,pbot_vault,pbot_tools".to_string(),
                "changed:true".to_string()
            ]
        );
        assert!(*at_disconnect.borrow());
        assert_eq!(*closed.borrow(), 1, "catalog closed once after disconnect");
    }

    #[test]
    fn connect_failure_propagates_without_closing_the_catalog() {
        let catalog = FakeCatalog::new();
        let closed = Rc::clone(&catalog.closed);
        let mut host = FakeHost {
            served: Rc::new(RefCell::new(Vec::new())),
            connect_error: Some("transport connect failed".to_string()),
            wait_error: None,
            closed_handlers_at_disconnect: Rc::new(RefCell::new(false)),
        };
        let err = run_proxy_stdio(catalog, &mut host).unwrap_err();
        assert_eq!(err, "transport connect failed");
        assert_eq!(*closed.borrow(), 0, "no close when connect fails");
    }

    #[test]
    fn a_wait_closed_error_still_closes_the_catalog() {
        // EPIPE on a closed stdout: `transport.onclose` still fires in the
        // SDK, so the hub/catalog is closed before the error propagates.
        let catalog = FakeCatalog::new();
        let closed = Rc::clone(&catalog.closed);
        let mut host = FakeHost {
            served: Rc::new(RefCell::new(Vec::new())),
            connect_error: None,
            wait_error: Some("stdio write failed: broken pipe".to_string()),
            closed_handlers_at_disconnect: Rc::new(RefCell::new(false)),
        };
        let err = run_proxy_stdio(catalog, &mut host).unwrap_err();
        assert_eq!(err, "stdio write failed: broken pipe");
        assert_eq!(*closed.borrow(), 1, "catalog closed on the error path");
    }
}

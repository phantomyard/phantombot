//! MCP connection hub (`src/mcp/hub.ts`).
//!
//! One shared set of upstream MCP connections + one tool cache behind BOTH
//! faces of the MCP surface (the `phantombot mcp` CLI and the loopback proxy).
//! Connections are opened lazily (first time a server is searched/described/
//! called) and cached for the hub's lifetime. `search` and `describe` power
//! the lazy-discovery model: nothing is loaded until a task reaches for it.
//!
//! The live SDK client (stdio/HTTP transports, auth wiring, `src/mcp/client.ts`)
//! is the [`McpConnector`] seam; the hub owns the pure caching, namespacing and
//! search/error-capture logic.
//!
//! Divergences from TypeScript, noted for parity review:
//! - `McpRegistry.mcp_servers` is a `BTreeMap`, so `server_ids()` and the
//!   per-server `search()` order are key-sorted rather than insertion-ordered.
//! - The TS hub caches in-flight connection PROMISES (so two concurrent calls
//!   share one connect); the Rust hub is synchronous, so a failed connect is
//!   not cached and the next call retries.

use std::collections::{BTreeMap, HashMap};

use serde_json::{Map, Value};

use crate::mcp_registry::{McpRegistry, McpServerEntry};

/// A tool as advertised by a server, trimmed to what the CLI/proxy surface
/// needs (`McpToolInfo`).
#[derive(Debug, Clone, PartialEq)]
pub struct McpToolInfo {
    pub name: String,
    pub description: Option<String>,
    pub input_schema: Option<Value>,
}

/// A tool hit, namespaced by server so provenance and collisions are obvious.
#[derive(Debug, Clone, PartialEq)]
pub struct McpToolHit {
    pub server: String,
    /// Namespaced id, `<server>__<tool>` — how Claude/Codex will see it.
    pub qualified_name: String,
    pub tool: McpToolInfo,
}

/// Split a namespaced `<server>__<tool>` id, or return `None` if unqualified.
pub fn split_qualified(qualified: &str) -> Option<(String, String)> {
    let idx = qualified.find("__")?;
    if idx == 0 {
        return None;
    }
    Some((
        qualified[..idx].to_string(),
        qualified[idx + 2..].to_string(),
    ))
}

/// Join a server id + tool name into the namespaced form.
pub fn qualify(server: &str, tool: &str) -> String {
    format!("{server}__{tool}")
}

/// An open connection to one upstream server (`McpConnection`).
pub trait McpConnection {
    /// `client.listTools()` trimmed to [`McpToolInfo`].
    fn list_tools(&mut self) -> Result<Vec<McpToolInfo>, String>;
    /// `client.callTool({ name, arguments })`; returns the raw result.
    fn call_tool(&mut self, tool_name: &str, args: &Map<String, Value>) -> Result<Value, String>;
    /// Close the transport (best effort).
    fn close(&mut self) -> Result<(), String>;
}

/// The connection seam: opens a connection to a registered server
/// (`connectServer` in `src/mcp/client.ts`, which owns the SDK transport and
/// the vault secret/OAuth wiring).
pub trait McpConnector {
    fn connect(
        &mut self,
        server_id: &str,
        entry: &McpServerEntry,
    ) -> Result<Box<dyn McpConnection>, String>;
}

/// `McpHub`.
pub struct McpHub {
    registry: McpRegistry,
    connector: Box<dyn McpConnector>,
    conns: HashMap<String, Box<dyn McpConnection>>,
    tool_cache: HashMap<String, Vec<McpToolInfo>>,
}

impl McpHub {
    pub fn new(registry: McpRegistry, connector: Box<dyn McpConnector>) -> Self {
        McpHub {
            registry,
            connector,
            conns: HashMap::new(),
            tool_cache: HashMap::new(),
        }
    }

    /// Registered server ids.
    pub fn server_ids(&self) -> Vec<String> {
        self.registry.mcp_servers.keys().cloned().collect()
    }

    pub fn entry(&self, server_id: &str) -> Option<&McpServerEntry> {
        self.registry.mcp_servers.get(server_id)
    }

    /// Open (or reuse) a connection to a server. Throws the actionable client
    /// errors (`no such MCP server: '<id>'`, or whatever the connector says).
    pub fn connection(&mut self, server_id: &str) -> Result<&mut Box<dyn McpConnection>, String> {
        if !self.conns.contains_key(server_id) {
            let entry = self
                .registry
                .mcp_servers
                .get(server_id)
                .cloned()
                .ok_or_else(|| format!("no such MCP server: '{server_id}'"))?;
            let conn = self.connector.connect(server_id, &entry)?;
            self.conns.insert(server_id.to_string(), conn);
        }
        Ok(self.conns.get_mut(server_id).expect("just inserted"))
    }

    /// List one server's tools (cached per hub lifetime).
    pub fn tools(&mut self, server_id: &str) -> Result<Vec<McpToolInfo>, String> {
        if let Some(cached) = self.tool_cache.get(server_id) {
            return Ok(cached.clone());
        }
        let tools = self.connection(server_id)?.list_tools()?;
        self.tool_cache.insert(server_id.to_string(), tools.clone());
        Ok(tools)
    }

    /// Lazy tool discovery across every registered server: substring match on
    /// tool name + description. Servers that fail to connect are reported in
    /// `errors` rather than aborting the whole search — one broken server must
    /// not blind the agent to the others.
    pub fn search(&mut self, query: &str) -> (Vec<McpToolHit>, BTreeMap<String, String>) {
        let q = crate::js::trim(query).to_lowercase();
        let mut hits = Vec::new();
        let mut errors = BTreeMap::new();
        for server_id in self.server_ids() {
            let tools = match self.tools(&server_id) {
                Ok(tools) => tools,
                Err(err) => {
                    errors.insert(server_id, err);
                    continue;
                }
            };
            for tool in tools {
                let hay = format!(
                    "{} {}",
                    tool.name,
                    tool.description.clone().unwrap_or_default()
                )
                .to_lowercase();
                if q.is_empty() || hay.contains(&q) {
                    let qualified_name = qualify(&server_id, &tool.name);
                    hits.push(McpToolHit {
                        server: server_id.clone(),
                        qualified_name,
                        tool,
                    });
                }
            }
        }
        (hits, errors)
    }

    /// Call a tool by server + (unqualified) tool name.
    pub fn call(
        &mut self,
        server_id: &str,
        tool_name: &str,
        args: &Map<String, Value>,
    ) -> Result<Value, String> {
        self.connection(server_id)?.call_tool(tool_name, args)
    }

    /// Close every open connection.
    pub fn close(&mut self) {
        for conn in self.conns.values_mut() {
            let _ = conn.close();
        }
        self.conns.clear();
        self.tool_cache.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    use crate::mcp_registry::{McpAuth, McpTransport};

    fn entry() -> McpServerEntry {
        McpServerEntry {
            transport: McpTransport::Http,
            command: None,
            args: None,
            url: Some("https://example.test/mcp".into()),
            auth: McpAuth::None,
            note: None,
        }
    }

    fn registry(ids: &[&str]) -> McpRegistry {
        McpRegistry {
            mcp_servers: ids.iter().map(|id| ((*id).to_string(), entry())).collect(),
        }
    }

    fn tool(name: &str, description: Option<&str>) -> McpToolInfo {
        McpToolInfo {
            name: name.to_string(),
            description: description.map(str::to_string),
            input_schema: None,
        }
    }

    #[derive(Default)]
    struct State {
        connects: Vec<String>,
        closed: Vec<String>,
        calls: Vec<(String, String)>,
    }

    struct FakeConn {
        server_id: String,
        tools: Vec<McpToolInfo>,
        state: Rc<RefCell<State>>,
    }

    impl McpConnection for FakeConn {
        fn list_tools(&mut self) -> Result<Vec<McpToolInfo>, String> {
            Ok(self.tools.clone())
        }

        fn call_tool(
            &mut self,
            tool_name: &str,
            args: &Map<String, Value>,
        ) -> Result<Value, String> {
            self.state
                .borrow_mut()
                .calls
                .push((self.server_id.clone(), tool_name.to_string()));
            Ok(Value::Object(args.clone()))
        }

        fn close(&mut self) -> Result<(), String> {
            self.state.borrow_mut().closed.push(self.server_id.clone());
            Ok(())
        }
    }

    struct FakeConnector {
        state: Rc<RefCell<State>>,
        tools: BTreeMap<String, Vec<McpToolInfo>>,
        fail: Vec<String>,
    }

    impl McpConnector for FakeConnector {
        fn connect(
            &mut self,
            server_id: &str,
            _entry: &McpServerEntry,
        ) -> Result<Box<dyn McpConnection>, String> {
            self.state.borrow_mut().connects.push(server_id.to_string());
            if self.fail.iter().any(|s| s == server_id) {
                return Err(format!("connect failed for '{server_id}'"));
            }
            Ok(Box::new(FakeConn {
                server_id: server_id.to_string(),
                tools: self.tools.get(server_id).cloned().unwrap_or_default(),
                state: Rc::clone(&self.state),
            }))
        }
    }

    fn hub(
        ids: &[&str],
        tools: &[(&str, Vec<McpToolInfo>)],
        fail: &[&str],
    ) -> (McpHub, Rc<RefCell<State>>) {
        let state = Rc::new(RefCell::new(State::default()));
        let connector = FakeConnector {
            state: Rc::clone(&state),
            tools: tools
                .iter()
                .map(|(id, t)| ((*id).to_string(), t.clone()))
                .collect(),
            fail: fail.iter().map(|s| (*s).to_string()).collect(),
        };
        (McpHub::new(registry(ids), Box::new(connector)), state)
    }

    #[test]
    fn split_qualified_takes_the_first_double_underscore() {
        assert_eq!(
            split_qualified("odoo__search_read"),
            Some(("odoo".to_string(), "search_read".to_string()))
        );
        assert_eq!(
            split_qualified("a__b__c"),
            Some(("a".to_string(), "b__c".to_string()))
        );
        // An empty tool name still qualifies (idx > 0).
        assert_eq!(
            split_qualified("a__"),
            Some(("a".to_string(), String::new()))
        );
    }

    #[test]
    fn split_qualified_rejects_unqualified_ids() {
        assert_eq!(split_qualified(""), None);
        assert_eq!(split_qualified("pbot_memory"), None);
        assert_eq!(split_qualified("__leading"), None);
        assert_eq!(split_qualified("a_b"), None);
    }

    #[test]
    fn qualify_joins_with_a_double_underscore() {
        assert_eq!(qualify("odoo", "search_read"), "odoo__search_read");
        assert_eq!(qualify("s", ""), "s__");
    }

    #[test]
    fn server_ids_and_entry_follow_the_registry() {
        let (hub, _state) = hub(&["beta", "alpha"], &[], &[]);
        assert_eq!(
            hub.server_ids(),
            vec!["alpha".to_string(), "beta".to_string()]
        );
        assert!(hub.entry("alpha").is_some());
        assert!(hub.entry("missing").is_none());
    }

    #[test]
    fn connection_is_opened_once_and_cached() {
        let (mut hub, state) = hub(&["odoo"], &[("odoo", vec![])], &[]);
        hub.connection("odoo").unwrap();
        hub.connection("odoo").unwrap();
        assert_eq!(state.borrow().connects, vec!["odoo".to_string()]);
    }

    #[test]
    fn connection_to_an_unregistered_server_errors() {
        let (mut hub, state) = hub(&[], &[], &[]);
        let err = hub.connection("nope").err().unwrap();
        assert_eq!(err, "no such MCP server: 'nope'");
        assert!(state.borrow().connects.is_empty());
    }

    #[test]
    fn a_failed_connect_is_not_cached() {
        let (mut hub, state) = hub(&["odoo"], &[], &["odoo"]);
        assert_eq!(
            hub.connection("odoo").err().unwrap(),
            "connect failed for 'odoo'"
        );
        assert!(hub.connection("odoo").is_err());
        assert_eq!(state.borrow().connects.len(), 2);
    }

    #[test]
    fn tools_are_listed_once_and_cached() {
        let (mut hub, state) = hub(
            &["odoo"],
            &[("odoo", vec![tool("search_read", Some("Search records"))])],
            &[],
        );
        let first = hub.tools("odoo").unwrap();
        let second = hub.tools("odoo").unwrap();
        assert_eq!(first, second);
        assert_eq!(first[0].name, "search_read");
        assert_eq!(state.borrow().connects, vec!["odoo".to_string()]);
    }

    #[test]
    fn tools_propagates_a_connect_error() {
        let (mut hub, _state) = hub(&["odoo"], &[], &["odoo"]);
        assert_eq!(
            hub.tools("odoo").err().unwrap(),
            "connect failed for 'odoo'"
        );
    }

    #[test]
    fn search_matches_name_or_description_case_insensitively() {
        let (mut hub, _state) = hub(
            &["odoo"],
            &[(
                "odoo",
                vec![
                    tool("search_read", Some("Search and read records")),
                    tool("create", Some("Create one record")),
                ],
            )],
            &[],
        );
        let (hits, errors) = hub.search("INVOICE");
        assert!(hits.is_empty());
        assert!(errors.is_empty());
        let (hits, _) = hub.search("RECORD");
        assert_eq!(
            hits.iter()
                .map(|h| h.qualified_name.as_str())
                .collect::<Vec<_>>(),
            vec!["odoo__search_read", "odoo__create"]
        );
        assert_eq!(hits[0].server, "odoo");
        assert_eq!(hits[0].tool.name, "search_read");
    }

    #[test]
    fn search_uses_js_trim_for_the_query() {
        let (mut hub, _state) = hub(
            &["odoo"],
            &[("odoo", vec![tool("odoo_tool", Some("Record search"))])],
            &[],
        );
        let (hits, _) = hub.search("\u{FEFF}record");
        assert_eq!(hits.len(), 1);
        let (hits, _) = hub.search("\u{85}record");
        assert!(hits.is_empty());
    }

    #[test]
    fn search_with_an_empty_query_returns_every_tool() {
        let (mut hub, _state) = hub(
            &["a", "b"],
            &[
                ("a", vec![tool("one", None)]),
                ("b", vec![tool("two", Some("desc"))]),
            ],
            &[],
        );
        let (hits, errors) = hub.search("   ");
        assert!(errors.is_empty());
        assert_eq!(
            hits.iter()
                .map(|h| h.qualified_name.as_str())
                .collect::<Vec<_>>(),
            vec!["a__one", "b__two"]
        );
    }

    #[test]
    fn search_reports_a_broken_server_without_aborting_the_rest() {
        let (mut hub, _state) = hub(
            &["broken", "odoo"],
            &[("odoo", vec![tool("search_read", Some("Search records"))])],
            &["broken"],
        );
        let (hits, errors) = hub.search("search");
        assert_eq!(
            hits.iter()
                .map(|h| h.qualified_name.as_str())
                .collect::<Vec<_>>(),
            vec!["odoo__search_read"]
        );
        assert_eq!(
            errors.get("broken").map(String::as_str),
            Some("connect failed for 'broken'")
        );
        assert_eq!(errors.len(), 1);
    }

    #[test]
    fn a_missing_description_matches_only_on_the_name() {
        let (mut hub, _state) = hub(&["a"], &[("a", vec![tool("alpha", None)])], &[]);
        assert_eq!(hub.search("alpha").0.len(), 1);
        assert!(hub.search("undefined").0.is_empty());
    }

    #[test]
    fn call_reuses_the_connection_and_forwards_arguments() {
        let (mut hub, state) = hub(&["odoo"], &[("odoo", vec![])], &[]);
        let mut args = Map::new();
        args.insert("q".into(), Value::String("invoice".into()));
        let result = hub.call("odoo", "search_read", &args).unwrap();
        assert_eq!(result["q"], Value::String("invoice".into()));
        hub.call("odoo", "create", &Map::new()).unwrap();
        assert_eq!(state.borrow().connects, vec!["odoo".to_string()]);
        assert_eq!(
            state.borrow().calls,
            vec![
                ("odoo".to_string(), "search_read".to_string()),
                ("odoo".to_string(), "create".to_string()),
            ]
        );
    }

    #[test]
    fn call_to_an_unknown_server_errors() {
        let (mut hub, _state) = hub(&[], &[], &[]);
        let err = hub.call("nope", "x", &Map::new()).err().unwrap();
        assert_eq!(err, "no such MCP server: 'nope'");
    }

    #[test]
    fn close_closes_every_connection_and_clears_caches() {
        let (mut hub, state) = hub(
            &["a", "b"],
            &[
                ("a", vec![tool("one", None)]),
                ("b", vec![tool("two", None)]),
            ],
            &[],
        );
        hub.tools("a").unwrap();
        hub.tools("b").unwrap();
        hub.close();
        let mut closed = state.borrow().closed.clone();
        closed.sort();
        assert_eq!(closed, vec!["a".to_string(), "b".to_string()]);
        // Caches are empty: the next call reconnects and re-lists.
        hub.tools("a").unwrap();
        assert_eq!(state.borrow().connects.len(), 3);
    }
}

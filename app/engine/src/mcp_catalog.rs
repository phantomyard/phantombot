//! One tool catalog behind every harness (`src/pbot/catalog.ts`, #820): the
//! `pbot_*` tools plus every tool on the persona's registered MCP servers,
//! with ONE loading rule.
//!
//! - EAGER (in the initial tool list on every harness): `pbot_memory`,
//!   `pbot_vault`, and the discovery tool `pbot_tools`.
//! - LAZY: every other `pbot_*` tool and every upstream server tool. The agent
//!   finds it with `pbot_tools {action:"search"}`, loads its schema with
//!   `{action:"describe"}`, and from then on it is a typed tool on that
//!   harness. `{action:"call"}` runs any catalog tool by name.
//!
//! Upstream tools are namespaced `<server>__<tool>`, the same ids the proxy
//! and `phantombot mcp search` have always used.
//!
//! Divergences from the TypeScript original: the upstream hub and the tool
//! implementations are seams (`CatalogHub`, `PbotTool`) so the catalog carries
//! no transport or SDK code; the hub resolves synchronously and a failed
//! resolve is cached as "no hub" for the session; `pbot_tools` JSON output is
//! serde_json's (sorted object keys) rather than insertion order.

use std::collections::{BTreeMap, HashSet};

use serde_json::{Map, Value};

use crate::js;

/// The discovery tool every harness starts with (`src/pbot/env.ts`).
pub const PBOT_TOOLS_NAME: &str = "pbot_tools";

/// The eager core. `pbot_memory` must stay here: the memory reflex depends on it.
pub const EAGER_PBOT_TOOLS: &[&str] = &["pbot_memory", "pbot_vault"];

/// A tool as a harness sees it: name, description, JSON schema.
#[derive(Clone, Debug, PartialEq)]
pub struct CatalogToolSchema {
    pub name: String,
    pub description: String,
    pub input_schema: Map<String, Value>,
}

impl CatalogToolSchema {
    fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("name".into(), Value::String(self.name.clone()));
        m.insert(
            "description".into(),
            Value::String(self.description.clone()),
        );
        m.insert(
            "inputSchema".into(),
            Value::Object(self.input_schema.clone()),
        );
        Value::Object(m)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum CatalogContent {
    Text { text: String },
    Image { data: String, mime_type: String },
}

#[derive(Clone, Debug, PartialEq)]
pub struct CatalogResult {
    pub content: Vec<CatalogContent>,
    /// Present only when the upstream result had `isError === true`.
    pub is_error: Option<bool>,
    /// An upstream MCP tool's `structuredContent`, carried through untouched.
    pub structured_content: Option<Map<String, Value>>,
}

/// The `pbot_tools` discovery schema (exact TS description and input schema).
pub fn pbot_tools_schema() -> CatalogToolSchema {
    let mut props = Map::new();
    let mut action = Map::new();
    action.insert("type".into(), Value::String("string".into()));
    action.insert(
        "enum".into(),
        Value::Array(vec![
            Value::String("search".into()),
            Value::String("describe".into()),
            Value::String("call".into()),
        ]),
    );
    props.insert("action".into(), Value::Object(action));
    let mut query = Map::new();
    query.insert("type".into(), Value::String("string".into()));
    query.insert(
        "description".into(),
        Value::String("search: keywords (empty lists everything).".into()),
    );
    props.insert("query".into(), Value::Object(query));
    let mut name = Map::new();
    name.insert("type".into(), Value::String("string".into()));
    name.insert(
        "description".into(),
        Value::String("describe/call: tool name, e.g. pbot_task or odoo__search_read.".into()),
    );
    props.insert("name".into(), Value::Object(name));
    let mut args = Map::new();
    args.insert("type".into(), Value::String("object".into()));
    args.insert(
        "description".into(),
        Value::String("call: the tool's arguments.".into()),
    );
    props.insert("args".into(), Value::Object(args));

    let mut input_schema = Map::new();
    input_schema.insert("type".into(), Value::String("object".into()));
    input_schema.insert("properties".into(), Value::Object(props));
    input_schema.insert(
        "required".into(),
        Value::Array(vec![Value::String("action".into())]),
    );

    CatalogToolSchema {
        name: PBOT_TOOLS_NAME.to_string(),
        description: "Discover and load the rest of your tools. Loaded from the start: pbot_memory, pbot_vault and this tool. \
Everything else — pbot_task (scheduling), pbot_job (long work in a session), pbot_notify, pbot_browser, pbot_device (principal's PC), pbot_group (PhantomChat group/session changes), pbot_mcp (manage servers) \
and every tool on a registered MCP server (named <server>__<tool>) — is found here. \
search {query}: names + one-line summaries. describe {name}: full schema; the tool is then callable directly. \
call {name, args}: run any tool by name (same validation)."
            .to_string(),
        input_schema,
    }
}

fn text(t: impl Into<String>, is_error: bool) -> CatalogResult {
    let content = vec![CatalogContent::Text { text: t.into() }];
    CatalogResult {
        content,
        is_error: is_error.then_some(true),
        structured_content: None,
    }
}

/// `splitQualified` from `mcp/hub.ts`: split at the FIRST `__`; an id at
/// offset 0 (`__x`) is unqualified, an empty tool after `__` is allowed.
pub fn split_qualified(name: &str) -> Option<(String, String)> {
    let idx = name.find("__")?;
    if idx == 0 {
        return None;
    }
    Some((name[..idx].to_string(), name[idx + 2..].to_string()))
}

/// `qualify` from `mcp/hub.ts`.
pub fn qualify(server: &str, tool: &str) -> String {
    format!("{server}__{tool}")
}

fn compact_json(v: &Value) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "null".to_string())
}

/// Normalise an upstream MCP CallToolResult into catalog content.
pub fn from_mcp_result(raw: &Value) -> CatalogResult {
    let empty = Map::new();
    let r = raw.as_object().unwrap_or(&empty);
    let mut content: Vec<CatalogContent> = Vec::new();
    if let Some(Value::Array(items)) = r.get("content") {
        for c in items {
            let obj = c.as_object();
            let ctype = obj.and_then(|o| o.get("type")).and_then(Value::as_str);
            if ctype == Some("text") {
                if let Some(t) = obj.and_then(|o| o.get("text")).and_then(Value::as_str) {
                    content.push(CatalogContent::Text {
                        text: t.to_string(),
                    });
                    continue;
                }
            }
            if ctype == Some("image") {
                let data = obj.and_then(|o| o.get("data")).and_then(Value::as_str);
                let mime = obj.and_then(|o| o.get("mimeType")).and_then(Value::as_str);
                if let (Some(data), Some(mime)) = (data, mime) {
                    content.push(CatalogContent::Image {
                        data: data.to_string(),
                        mime_type: mime.to_string(),
                    });
                    continue;
                }
            }
            content.push(CatalogContent::Text {
                text: compact_json(c),
            });
        }
    }
    let structured = match r.get("structuredContent") {
        Some(Value::Object(m)) => Some(m.clone()),
        _ => None,
    };
    if let Some(ref map) = structured {
        // A harness that reads only `content` (pi, and MCP clients that ignore
        // structuredContent) must still see the data: append its JSON unless a
        // text block already carries exactly that serialisation.
        let json = compact_json(&Value::Object(map.clone()));
        let already = content
            .iter()
            .any(|c| matches!(c, CatalogContent::Text { text } if *text == json));
        if !already {
            content.push(CatalogContent::Text { text: json });
        }
    } else if content.is_empty() {
        let fallback = match r.get("structuredContent") {
            Some(Value::Null) | None => raw.clone(),
            Some(other) => other.clone(),
        };
        let fallback = if fallback.is_null() {
            Value::Null
        } else {
            fallback
        };
        content.push(CatalogContent::Text {
            text: compact_json(&fallback),
        });
    }
    let mut out = CatalogResult {
        content,
        is_error: None,
        structured_content: structured.clone(),
    };
    if r.get("isError") == Some(&Value::Bool(true)) {
        out.is_error = Some(true);
    }
    if let Some(m) = structured {
        out.structured_content = Some(m);
    }
    out
}

/// The result of one `pbot_*` tool invocation.
#[derive(Clone, Debug, PartialEq)]
pub struct PbotToolOutput {
    pub text: String,
    pub is_error: Option<bool>,
}

/// One `pbot_*` tool offered through the catalog.
pub trait PbotTool<C> {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn input_schema(&self) -> Map<String, Value>;
    fn run(&self, args: &Value, ctx: &C) -> PbotToolOutput;
}

impl<C> PbotTool<C> for Box<dyn PbotTool<C>> {
    fn name(&self) -> &str {
        (**self).name()
    }
    fn description(&self) -> &str {
        (**self).description()
    }
    fn input_schema(&self) -> Map<String, Value> {
        (**self).input_schema()
    }
    fn run(&self, args: &Value, ctx: &C) -> PbotToolOutput {
        (**self).run(args, ctx)
    }
}

/// The upstream tool surface the catalog needs (`McpHub` in TS). Kept as a
/// seam so the catalog carries no connection code.
pub trait CatalogHub {
    /// `McpHub.search(query)`: substring matches + per-server connect errors.
    fn search(&mut self, query: &str) -> HubSearchResult;
    /// `McpHub.tools(server)`: the server's advertised tools.
    fn tools(&mut self, server: &str) -> Result<Vec<HubToolInfo>, String>;
    /// `McpHub.call(server, tool, args)`: the raw CallToolResult.
    fn call(&mut self, server: &str, tool: &str, args: &Value) -> Result<Value, String>;
    fn close(&mut self);
}

#[derive(Clone, Debug, Default)]
pub struct HubSearchResult {
    pub hits: Vec<HubToolHit>,
    pub errors: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HubToolHit {
    pub qualified_name: String,
    pub description: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HubToolInfo {
    pub name: String,
    pub description: Option<String>,
    pub input_schema: Option<Value>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CatalogSearchHit {
    pub name: String,
    pub description: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CatalogSearch {
    pub tools: Vec<CatalogSearchHit>,
    pub unreachable: Option<BTreeMap<String, String>>,
}

impl CatalogSearch {
    fn to_json(&self) -> Value {
        let mut m = Map::new();
        let tools = self
            .tools
            .iter()
            .map(|h| {
                let mut t = Map::new();
                t.insert("name".into(), Value::String(h.name.clone()));
                t.insert("description".into(), Value::String(h.description.clone()));
                Value::Object(t)
            })
            .collect();
        m.insert("tools".into(), Value::Array(tools));
        if let Some(unreachable) = &self.unreachable {
            let mut u = Map::new();
            for (k, v) in unreachable {
                u.insert(k.clone(), Value::String(v.clone()));
            }
            m.insert("unreachable".into(), Value::Object(u));
        }
        Value::Object(m)
    }
}

type HubFactory = Box<dyn FnOnce() -> Option<Box<dyn CatalogHub>>>;

/// One catalog instance for the process hosting the `pbot_*` tools.
pub struct ToolCatalog<C> {
    ctx: C,
    tools: Vec<Box<dyn PbotTool<C>>>,
    hub_factory: Option<HubFactory>,
    /// `None` = not resolved yet; `Some(None)` = resolved to no hub.
    hub_state: Option<Option<Box<dyn CatalogHub>>>,
    /// Lazy tools loaded this session via describe (pbot and upstream).
    loaded: BTreeMap<String, CatalogToolSchema>,
}

impl<C> ToolCatalog<C> {
    pub fn new(ctx: C, tools: Vec<Box<dyn PbotTool<C>>>, hub_factory: Option<HubFactory>) -> Self {
        Self {
            ctx,
            tools,
            hub_factory,
            hub_state: None,
            loaded: BTreeMap::new(),
        }
    }

    fn hub(&mut self) -> Option<&mut (dyn CatalogHub + '_)> {
        if self.hub_state.is_none() {
            let resolved = match self.hub_factory.take() {
                Some(f) => f(),
                None => None,
            };
            self.hub_state = Some(resolved);
        }
        match self.hub_state.as_mut() {
            Some(Some(h)) => Some(&mut **h),
            _ => None,
        }
    }

    fn pbot(&self, name: &str) -> Option<&dyn PbotTool<C>> {
        self.tools
            .iter()
            .find(|t| t.name() == name)
            .map(|t| t.as_ref())
    }

    fn schema_of(tool: &dyn PbotTool<C>) -> CatalogToolSchema {
        CatalogToolSchema {
            name: tool.name().to_string(),
            description: tool.description().to_string(),
            input_schema: tool.input_schema(),
        }
    }

    /// The initial tool list every harness starts with.
    pub fn initial_tools(&self) -> Vec<CatalogToolSchema> {
        let mut out: Vec<CatalogToolSchema> = self
            .tools
            .iter()
            .filter(|t| EAGER_PBOT_TOOLS.contains(&t.name()))
            .map(|t| Self::schema_of(t.as_ref()))
            .collect();
        out.push(pbot_tools_schema());
        out
    }

    /// Initial tools plus everything described so far (the proxy's live list).
    pub fn active_tools(&self) -> Vec<CatalogToolSchema> {
        let mut out = self.initial_tools();
        out.extend(self.loaded.values().cloned());
        out
    }

    pub fn is_loaded(&self, name: &str) -> bool {
        EAGER_PBOT_TOOLS.contains(&name)
            || name == PBOT_TOOLS_NAME
            || self.loaded.contains_key(name)
    }

    /// Search lazy pbot tools and upstream MCP tools.
    pub fn search(&mut self, query: &str) -> CatalogSearch {
        let q = js::trim(query).to_lowercase();
        // JS `q.split(/\s+/).filter(Boolean)`: split on runs of ECMAScript
        // white space (not Rust's `split_whitespace`, which splits U+0085 and
        // keeps U+FEFF attached).
        let terms: Vec<String> = q
            .split(js::is_space)
            .filter(|t| !t.is_empty())
            .map(str::to_string)
            .collect();
        let matches =
            |hay: &str| terms.is_empty() || terms.iter().any(|t| hay.to_lowercase().contains(t));
        let mut out: Vec<CatalogSearchHit> = Vec::new();
        for t in &self.tools {
            let hay = format!(
                "{} {} {}",
                t.name(),
                t.name().replace('_', " "),
                t.description()
            );
            if matches(&hay) {
                out.push(CatalogSearchHit {
                    name: t.name().to_string(),
                    description: t.description().to_string(),
                });
            }
        }
        let mut unreachable: Option<BTreeMap<String, String>> = None;
        if let Some(hub) = self.hub() {
            // The hub's own search is a substring match on the WHOLE query; run
            // it per term so "odoo invoice" finds either word.
            let mut seen: HashSet<String> = HashSet::new();
            let hub_terms: Vec<String> = if terms.is_empty() {
                vec![String::new()]
            } else {
                terms.clone()
            };
            for term in &hub_terms {
                let res = hub.search(term);
                for h in res.hits {
                    if !seen.insert(h.qualified_name.clone()) {
                        continue;
                    }
                    out.push(CatalogSearchHit {
                        name: h.qualified_name,
                        description: h.description.unwrap_or_default(),
                    });
                }
                if !res.errors.is_empty() {
                    let slot = unreachable.get_or_insert_with(BTreeMap::new);
                    for (k, v) in res.errors {
                        slot.insert(k, v);
                    }
                }
            }
        }
        CatalogSearch {
            tools: out,
            unreachable,
        }
    }

    /// Full schema of one tool by name; marks it loaded for this session.
    pub fn describe(&mut self, name: &str) -> Result<CatalogToolSchema, String> {
        if let Some(own) = self.pbot(name) {
            let s = Self::schema_of(own);
            if !self.is_loaded(name) {
                self.loaded.insert(name.to_string(), s.clone());
            }
            return Ok(s);
        }
        if name == PBOT_TOOLS_NAME {
            return Ok(pbot_tools_schema());
        }
        let split = split_qualified(name);
        let Some((server, tool_name)) = split else {
            return Err(format!(
                "unknown tool '{name}' — use pbot_tools search first"
            ));
        };
        let Some(hub) = self.hub() else {
            return Err(format!(
                "unknown tool '{name}' — use pbot_tools search first"
            ));
        };
        let tools = hub.tools(&server)?;
        let Some(tool) = tools.into_iter().find(|t| t.name == tool_name) else {
            return Err(format!("server '{server}' has no tool '{tool_name}'"));
        };
        let description = js::trim(&format!(
            "[{server} MCP server] {}",
            tool.description.unwrap_or_default()
        ))
        .to_string();
        let input_schema = match tool.input_schema {
            Some(Value::Object(m)) => m,
            _ => {
                let mut m = Map::new();
                m.insert("type".into(), Value::String("object".into()));
                m.insert("properties".into(), Value::Object(Map::new()));
                m
            }
        };
        let s = CatalogToolSchema {
            name: qualify(&server, &tool.name),
            description,
            input_schema,
        };
        self.loaded.insert(s.name.clone(), s.clone());
        Ok(s)
    }

    /// Run any catalog tool by name (pbot_* or `<server>__<tool>`).
    pub fn call(&mut self, name: &str, args: &Value) -> CatalogResult {
        if name == PBOT_TOOLS_NAME {
            return self.call_discovery(args);
        }
        let own_run = self.tools.iter().find(|t| t.name() == name).map(|t| {
            let out = t.run(args, &self.ctx);
            text(out.text, out.is_error == Some(true))
        });
        if let Some(result) = own_run {
            return result;
        }
        let split = split_qualified(name);
        let Some((server, tool_name)) = split else {
            return text(
                format!("unknown tool '{name}' — use pbot_tools search first"),
                true,
            );
        };
        let Some(hub) = self.hub() else {
            return text(
                format!("unknown tool '{name}' — use pbot_tools search first"),
                true,
            );
        };
        match hub.call(&server, &tool_name, args) {
            Ok(raw) => from_mcp_result(&raw),
            Err(e) => text(e, true),
        }
    }

    fn call_discovery(&mut self, args: &Value) -> CatalogResult {
        let a = string_arg(args, "action");
        match a.as_str() {
            "search" => {
                let query = string_arg(args, "query");
                let res = self.search(&query);
                text(pretty_json(&res.to_json()), false)
            }
            "describe" => {
                let name = string_arg(args, "name");
                if name.is_empty() {
                    return text("describe needs 'name'", true);
                }
                match self.describe(&name) {
                    Ok(schema) => text(pretty_json(&schema.to_json()), false),
                    Err(e) => text(e, true),
                }
            }
            "call" => {
                let name = string_arg(args, "name");
                if name.is_empty() || name == PBOT_TOOLS_NAME {
                    return text("call needs the 'name' of another tool", true);
                }
                let inner = match args.get("args") {
                    None | Some(Value::Null) => Value::Object(Map::new()),
                    Some(v) => v.clone(),
                };
                if !inner.is_object() {
                    return text("'args' must be an object", true);
                }
                self.call(&name, &inner)
            }
            _ => text("'action' must be one of: search, describe, call", true),
        }
    }

    pub fn close(&mut self) {
        if let Some(Some(hub)) = self.hub_state.as_mut() {
            hub.close();
        }
    }
}

fn string_arg(args: &Value, key: &str) -> String {
    match args.get(key) {
        None | Some(Value::Null) => String::new(),
        Some(v) => js::to_string(Some(v)),
    }
}

fn pretty_json(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_else(|_| "null".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::RefCell;
    use std::rc::Rc;

    struct FakeTool {
        name: String,
        description: String,
    }

    impl PbotTool<()> for FakeTool {
        fn name(&self) -> &str {
            &self.name
        }
        fn description(&self) -> &str {
            &self.description
        }
        fn input_schema(&self) -> Map<String, Value> {
            let mut props = Map::new();
            let mut action = Map::new();
            action.insert("type".into(), Value::String("string".into()));
            props.insert("action".into(), Value::Object(action));
            let mut m = Map::new();
            m.insert("type".into(), Value::String("object".into()));
            m.insert("properties".into(), Value::Object(props));
            m.insert(
                "required".into(),
                Value::Array(vec![Value::String("action".into())]),
            );
            m
        }
        fn run(&self, args: &Value, _ctx: &()) -> PbotToolOutput {
            PbotToolOutput {
                text: format!("{}:ok:{}", self.name, serde_json::to_string(args).unwrap()),
                is_error: None,
            }
        }
    }

    fn tool(name: &str) -> Box<dyn PbotTool<()>> {
        Box::new(FakeTool {
            name: name.to_string(),
            description: format!("{name} tool"),
        })
    }

    #[derive(Clone, Default)]
    struct FakeHub {
        calls: Rc<RefCell<Vec<(String, String, Value)>>>,
        searches: Rc<RefCell<Vec<String>>>,
        closed: Rc<RefCell<bool>>,
        fail_tools: Option<String>,
        tools_list: Vec<HubToolInfo>,
        search_hits: Vec<HubToolHit>,
        search_errors: BTreeMap<String, String>,
        call_result: Value,
    }

    impl CatalogHub for FakeHub {
        fn search(&mut self, query: &str) -> HubSearchResult {
            self.searches.borrow_mut().push(query.to_string());
            HubSearchResult {
                hits: self.search_hits.clone(),
                errors: self.search_errors.clone(),
            }
        }
        fn tools(&mut self, _server: &str) -> Result<Vec<HubToolInfo>, String> {
            match &self.fail_tools {
                Some(e) => Err(e.clone()),
                None => Ok(self.tools_list.clone()),
            }
        }
        fn call(&mut self, server: &str, tool: &str, args: &Value) -> Result<Value, String> {
            self.calls
                .borrow_mut()
                .push((server.to_string(), tool.to_string(), args.clone()));
            Ok(self.call_result.clone())
        }
        fn close(&mut self) {
            *self.closed.borrow_mut() = true;
        }
    }

    fn catalog_with(tools: Vec<Box<dyn PbotTool<()>>>, hub: Option<FakeHub>) -> ToolCatalog<()> {
        let factory: Option<HubFactory> = hub.map(|h| {
            let boxed: HubFactory = Box::new(move || Some(Box::new(h) as Box<dyn CatalogHub>));
            boxed
        });
        ToolCatalog::new((), tools, factory)
    }

    #[test]
    fn eager_list_contains_memory_and_vault_and_initial_tools_are_eager_plus_discovery() {
        assert!(EAGER_PBOT_TOOLS.contains(&"pbot_memory"));
        assert!(EAGER_PBOT_TOOLS.contains(&"pbot_vault"));
        let catalog = catalog_with(
            vec![
                tool("pbot_memory"),
                tool("pbot_vault"),
                tool("pbot_task"),
                tool("pbot_notify"),
            ],
            None,
        );
        let names: Vec<String> = catalog
            .initial_tools()
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(names, vec!["pbot_memory", "pbot_vault", "pbot_tools"]);
    }

    #[test]
    fn pbot_tools_schema_matches_the_ts_contract() {
        let s = pbot_tools_schema();
        assert_eq!(s.name, "pbot_tools");
        assert!(s
            .description
            .starts_with("Discover and load the rest of your tools."));
        assert!(s.description.contains("pbot_device (principal's PC)"));
        assert_eq!(s.input_schema["type"], json!("object"));
        assert_eq!(s.input_schema["required"], json!(["action"]));
        assert_eq!(
            s.input_schema["properties"]["action"]["enum"],
            json!(["search", "describe", "call"])
        );
    }

    #[test]
    fn from_mcp_result_keeps_text_and_structured_content() {
        let mixed = json!({
            "content": [{"type": "text", "text": "summary"}],
            "structuredContent": {"answer": 42}
        });
        let r = from_mcp_result(&mixed);
        assert_eq!(r.structured_content.unwrap()["answer"], json!(42));
        assert_eq!(
            r.content,
            vec![
                CatalogContent::Text {
                    text: "summary".into()
                },
                CatalogContent::Text {
                    text: "{\"answer\":42}".into()
                }
            ]
        );
    }

    #[test]
    fn a_text_block_that_is_already_the_json_is_not_duplicated() {
        let r = from_mcp_result(&json!({
            "content": [{"type": "text", "text": "{\"answer\":42}"}],
            "structuredContent": {"answer": 42}
        }));
        assert_eq!(
            r.content,
            vec![CatalogContent::Text {
                text: "{\"answer\":42}".into()
            }]
        );
    }

    #[test]
    fn structured_only_results_still_render_and_keep_the_error_flag() {
        let r = from_mcp_result(&json!({"structuredContent": {"a": 1}, "isError": true}));
        assert_eq!(
            r.content,
            vec![CatalogContent::Text {
                text: "{\"a\":1}".into()
            }]
        );
        assert_eq!(r.structured_content.unwrap()["a"], json!(1));
        assert_eq!(r.is_error, Some(true));
    }

    #[test]
    fn image_blocks_and_unknown_blocks_are_kept() {
        let r = from_mcp_result(&json!({"content": [
            {"type": "image", "data": "aGk=", "mimeType": "image/png"},
            {"type": "audio", "data": "x"}
        ]}));
        assert_eq!(
            r.content,
            vec![
                CatalogContent::Image {
                    data: "aGk=".into(),
                    mime_type: "image/png".into()
                },
                CatalogContent::Text {
                    text: "{\"data\":\"x\",\"type\":\"audio\"}".into()
                }
            ]
        );
        let empty = from_mcp_result(&json!({}));
        assert_eq!(
            empty.content,
            vec![CatalogContent::Text { text: "{}".into() }]
        );
        let null_raw = from_mcp_result(&Value::Null);
        assert_eq!(
            null_raw.content,
            vec![CatalogContent::Text {
                text: "null".into()
            }]
        );
    }

    #[test]
    fn search_matches_pbot_tools_on_name_underscores_and_description() {
        let mut catalog = catalog_with(vec![tool("pbot_memory"), tool("pbot_task")], None);
        let res = catalog.search("task");
        let names: Vec<String> = res.tools.iter().map(|h| h.name.clone()).collect();
        assert_eq!(names, vec!["pbot_task"]);
        let res = catalog.search("notify");
        assert!(res.tools.is_empty());
        // `_` becomes a space in the haystack, and any one term matches.
        let res = catalog.search("pbot task");
        let names: Vec<String> = res.tools.iter().map(|h| h.name.clone()).collect();
        assert_eq!(names, vec!["pbot_memory", "pbot_task"]);
        let res = catalog.search("task");
        assert_eq!(res.tools.len(), 1);
        let res = catalog.search("memory tool");
        assert_eq!(res.tools[0].name, "pbot_memory");
    }

    #[test]
    fn search_terms_split_on_ecmascript_whitespace_only() {
        // U+FEFF is JS `\s` (splits terms), U+0085 is not (stays one term).
        let hub = FakeHub::default();
        let searches = hub.searches.clone();
        let mut catalog = catalog_with(vec![tool("pbot_invoice"), tool("pbot_task")], Some(hub));
        let res = catalog.search("odoo\u{FEFF}invoice");
        assert_eq!(
            *searches.borrow(),
            vec!["odoo".to_string(), "invoice".to_string()]
        );
        assert_eq!(res.tools.len(), 1);
        assert_eq!(res.tools[0].name, "pbot_invoice");
        searches.borrow_mut().clear();
        let res = catalog.search("pbot\u{85}task");
        assert_eq!(*searches.borrow(), vec!["pbot\u{85}task".to_string()]);
        assert!(res.tools.is_empty());
    }

    #[test]
    fn empty_query_returns_all_pbot_tools_and_hub_tools_once() {
        let hub = FakeHub {
            search_hits: vec![
                HubToolHit {
                    qualified_name: "echo__echo".into(),
                    description: Some("Echo".into()),
                },
                HubToolHit {
                    qualified_name: "echo__echo".into(),
                    description: Some("Echo".into()),
                },
            ],
            ..Default::default()
        };
        let mut catalog = catalog_with(vec![tool("pbot_memory")], Some(hub));
        let res = catalog.search("");
        let names: Vec<String> = res.tools.iter().map(|h| h.name.clone()).collect();
        assert_eq!(names, vec!["pbot_memory", "echo__echo"]);
        assert_eq!(res.tools[1].description, "Echo");
    }

    #[test]
    fn hub_search_runs_per_term_and_merges_unreachable_errors() {
        let mut errors = BTreeMap::new();
        errors.insert("broken".to_string(), "connect failed".to_string());
        let hub = FakeHub {
            search_hits: vec![HubToolHit {
                qualified_name: "odoo__search_read".into(),
                description: None,
            }],
            search_errors: errors,
            ..Default::default()
        };
        let searches = hub.searches.clone();
        let mut catalog = catalog_with(vec![], Some(hub));
        let res = catalog.search("odoo  invoice");
        assert_eq!(
            *searches.borrow(),
            vec!["odoo".to_string(), "invoice".to_string()]
        );
        assert_eq!(res.tools.len(), 1);
        assert_eq!(res.tools[0].description, "");
        assert_eq!(
            res.unreachable.unwrap().get("broken").map(String::as_str),
            Some("connect failed")
        );
    }

    #[test]
    fn describe_caches_lazy_pbot_tools_and_returns_existing_eager_schemas() {
        let mut catalog = catalog_with(vec![tool("pbot_memory"), tool("pbot_task")], None);
        assert!(!catalog.is_loaded("pbot_task"));
        let s = catalog.describe("pbot_task").unwrap();
        assert_eq!(s.name, "pbot_task");
        assert_eq!(s.description, "pbot_task tool");
        assert!(catalog.is_loaded("pbot_task"));
        assert!(catalog.is_loaded("pbot_memory"));
        assert!(catalog.is_loaded("pbot_tools"));
        let active: Vec<String> = catalog.active_tools().into_iter().map(|t| t.name).collect();
        assert_eq!(active, vec!["pbot_memory", "pbot_tools", "pbot_task"]);
        assert_eq!(catalog.describe("pbot_tools").unwrap().name, "pbot_tools");
    }

    #[test]
    fn describe_upstream_qualifies_name_and_prefixes_description() {
        let hub = FakeHub {
            tools_list: vec![HubToolInfo {
                name: "search_read".into(),
                description: Some("Search records".into()),
                input_schema: Some(
                    json!({"type": "object", "properties": {"q": {"type": "string"}}}),
                ),
            }],
            ..Default::default()
        };
        let mut catalog = catalog_with(vec![], Some(hub));
        let s = catalog.describe("odoo__search_read").unwrap();
        assert_eq!(s.name, "odoo__search_read");
        assert_eq!(s.description, "[odoo MCP server] Search records");
        assert_eq!(s.input_schema["properties"]["q"]["type"], json!("string"));
        assert!(catalog.is_loaded("odoo__search_read"));
        let active = catalog.active_tools();
        assert!(active.iter().any(|t| t.name == "odoo__search_read"));
    }

    #[test]
    fn describe_unknown_or_missing_upstream_tool_is_an_error() {
        let mut catalog = catalog_with(vec![], None);
        assert_eq!(
            catalog.describe("nope").unwrap_err(),
            "unknown tool 'nope' — use pbot_tools search first"
        );
        assert_eq!(
            catalog.describe("odoo__x").unwrap_err(),
            "unknown tool 'odoo__x' — use pbot_tools search first"
        );
        let hub = FakeHub {
            tools_list: vec![HubToolInfo {
                name: "other".into(),
                description: None,
                input_schema: None,
            }],
            ..Default::default()
        };
        let mut catalog = catalog_with(vec![], Some(hub));
        assert_eq!(
            catalog.describe("odoo__x").unwrap_err(),
            "server 'odoo' has no tool 'x'"
        );
    }

    #[test]
    fn describe_without_input_schema_defaults_to_empty_object_schema() {
        let hub = FakeHub {
            tools_list: vec![HubToolInfo {
                name: "t".into(),
                description: None,
                input_schema: None,
            }],
            ..Default::default()
        };
        let mut catalog = catalog_with(vec![], Some(hub));
        let s = catalog.describe("srv__t").unwrap();
        assert_eq!(s.description, "[srv MCP server]");
        assert_eq!(
            Value::Object(s.input_schema),
            json!({"type": "object", "properties": {}})
        );
    }

    #[test]
    fn call_runs_pbot_tools_and_upstream_tools() {
        let hub = FakeHub {
            call_result: json!({"content": [{"type": "text", "text": "echoed"}]}),
            ..Default::default()
        };
        let calls = hub.calls.clone();
        let mut catalog = catalog_with(vec![tool("pbot_task")], Some(hub));
        let r = catalog.call("pbot_task", &json!({"action": "list"}));
        assert_eq!(
            r.content,
            vec![CatalogContent::Text {
                text: "pbot_task:ok:{\"action\":\"list\"}".into()
            }]
        );
        assert_eq!(r.is_error, None);

        let r = catalog.call("echo__echo", &json!({"message": "hi"}));
        assert_eq!(
            r.content,
            vec![CatalogContent::Text {
                text: "echoed".into()
            }]
        );
        assert_eq!(
            *calls.borrow(),
            vec![(
                "echo".to_string(),
                "echo".to_string(),
                json!({"message": "hi"})
            )]
        );

        let mut hubless = catalog_with(vec![], None);
        let r = hubless.call("nope__nothing", &json!({}));
        assert_eq!(r.is_error, Some(true));
        let r = hubless.call("nope", &json!({}));
        assert_eq!(
            r.content,
            vec![CatalogContent::Text {
                text: "unknown tool 'nope' — use pbot_tools search first".into()
            }]
        );
        assert_eq!(r.is_error, Some(true));
    }

    #[test]
    fn upstream_call_errors_become_error_results() {
        struct ErrHub;
        impl CatalogHub for ErrHub {
            fn search(&mut self, _query: &str) -> HubSearchResult {
                HubSearchResult::default()
            }
            fn tools(&mut self, _server: &str) -> Result<Vec<HubToolInfo>, String> {
                Ok(vec![])
            }
            fn call(&mut self, _s: &str, _t: &str, _a: &Value) -> Result<Value, String> {
                Err("boom".into())
            }
            fn close(&mut self) {}
        }
        let mut catalog = ToolCatalog::<()>::new(
            (),
            vec![],
            Some(Box::new(|| Some(Box::new(ErrHub) as Box<dyn CatalogHub>))),
        );
        let r = catalog.call("srv__tool", &json!({}));
        assert_eq!(
            r.content,
            vec![CatalogContent::Text {
                text: "boom".into()
            }]
        );
        assert_eq!(r.is_error, Some(true));
    }

    #[test]
    fn pbot_tools_discovery_search_describe_and_call() {
        let hub = FakeHub {
            search_hits: vec![HubToolHit {
                qualified_name: "echo__echo".into(),
                description: Some("Echo".into()),
            }],
            tools_list: vec![HubToolInfo {
                name: "echo".into(),
                description: Some("Echo".into()),
                input_schema: Some(json!({"type": "object", "properties": {}})),
            }],
            call_result: json!({"content": [{"type": "text", "text": "through proxy"}]}),
            ..Default::default()
        };
        let mut catalog = catalog_with(vec![tool("pbot_task")], Some(hub));

        let r = catalog.call(
            "pbot_tools",
            &json!({"action": "search", "query": "echo task"}),
        );
        let CatalogContent::Text { text } = &r.content[0] else {
            panic!("expected text")
        };
        let parsed: Value = serde_json::from_str(text).unwrap();
        let names: Vec<&str> = parsed["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["pbot_task", "echo__echo"]);

        let r = catalog.call(
            "pbot_tools",
            &json!({"action": "describe", "name": "echo__echo"}),
        );
        let CatalogContent::Text { text } = &r.content[0] else {
            panic!("expected text")
        };
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(parsed["name"], json!("echo__echo"));

        let r = catalog.call(
            "pbot_tools",
            &json!({"action": "call", "name": "echo__echo", "args": {"message": "namespaced"}}),
        );
        assert_eq!(
            r.content,
            vec![CatalogContent::Text {
                text: "through proxy".into()
            }]
        );
    }

    #[test]
    fn pbot_tools_discovery_rejects_bad_arguments() {
        let mut catalog = catalog_with(vec![tool("pbot_task")], None);
        let cases = [
            (
                json!({"action": "nope"}),
                "'action' must be one of: search, describe, call",
            ),
            (json!({"action": "describe"}), "describe needs 'name'"),
            (
                json!({"action": "call"}),
                "call needs the 'name' of another tool",
            ),
            (
                json!({"action": "call", "name": "pbot_tools"}),
                "call needs the 'name' of another tool",
            ),
            (
                json!({"action": "call", "name": "pbot_task", "args": [1]}),
                "'args' must be an object",
            ),
        ];
        for (args, expected) in cases {
            let r = catalog.call("pbot_tools", &args);
            assert_eq!(
                r.content,
                vec![CatalogContent::Text {
                    text: expected.to_string()
                }]
            );
            assert_eq!(r.is_error, Some(true));
        }
        // describe of an unknown tool reports the message, not a panic.
        let r = catalog.call("pbot_tools", &json!({"action": "describe", "name": "nope"}));
        assert_eq!(r.is_error, Some(true));
        // call of an unknown tool inside pbot_tools call is an error result.
        let r = catalog.call("pbot_tools", &json!({"action": "call", "name": "nope"}));
        assert_eq!(r.is_error, Some(true));
    }

    #[test]
    fn hub_is_resolved_once_closed_and_cached_across_calls() {
        let hub = FakeHub::default();
        let closed = hub.closed.clone();
        let mut catalog = catalog_with(vec![tool("pbot_memory")], Some(hub));
        let _ = catalog.search("x");
        let _ = catalog.search("y");
        catalog.close();
        assert!(*closed.borrow());
    }
}

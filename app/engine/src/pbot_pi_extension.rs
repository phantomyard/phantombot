//! The pi adapter for the shared tool catalog (issue #820) —
//! `src/pbot/piExtension.ts`.
//!
//! An inline extension of the EMBEDDED pi engine (`phantombot __pi`): it
//! converts the catalog's MCP-shaped tools — the `pbot_*` tools and the
//! persona's registered servers' tools — into native pi tools that run IN THIS
//! PROCESS: a pbot call is a function call into the same `run*` action the CLI
//! uses, with no MCP server hop and no `phantombot` process spawn.
//!
//! Loading follows the catalog's one rule: the eager core (`pbot_memory`,
//! `pbot_vault`, `pbot_tools`) registers at load; a lazy tool registers the
//! moment `pbot_tools describe` loads it (pi re-reads its registry on a late
//! `registerTool` and activates the new tool for the next model call). Until
//! then `pbot_tools call` reaches it with the same validation.
//!
//! Registers NOTHING unless the harness set `PHANTOMBOT_PBOT_TOOLS=1` for this
//! spawn (normal foreground native turns only) — a judge, background or
//! sandboxed turn keeps exactly today's tool surface. Sandboxed turns are
//! refused twice: a live security session also disables registration.
//!
//! TypeScript imports `ToolCatalog` from `catalog.ts`. In Rust the catalog's
//! shapes live in `mcp_catalog` (its own R6 PR), so the extension takes them
//! through the [`PbotCatalog`] seam with the same field names (`CatalogResult`,
//! `CatalogContent` → [`PbotCallResult`], [`PbotContent`]); the pi host drives
//! a registered tool through [`CatalogExtension::execute`] instead of a JS
//! closure holding the catalog.

use std::collections::HashSet;

use serde_json::{Map, Value};

pub use crate::pbot_env::{ENV_PBOT_TOOLS, PBOT_TOOLS_NAME};
use crate::sandbox::session::ENV_SECURITY_SESSION;

/// A tool as a harness sees it (`CatalogToolSchema`).
#[derive(Clone, Debug, PartialEq)]
pub struct PbotToolSchema {
    pub name: String,
    pub description: String,
    pub input_schema: Map<String, Value>,
}

/// One content block of a catalog result (`CatalogContent`).
#[derive(Clone, Debug, PartialEq)]
pub enum PbotContent {
    Text { text: String },
    Image { data: String, mime_type: String },
}

/// The result of one tool call (`CatalogResult`).
#[derive(Clone, Debug, PartialEq)]
pub struct PbotCallResult {
    pub content: Vec<PbotContent>,
    /// Present only when the tool/call errored.
    pub is_error: Option<bool>,
    /// An upstream MCP tool's `structuredContent`, carried through untouched.
    pub structured_content: Option<Map<String, Value>>,
}

/// The slice of the shared tool catalog this adapter reads (`ToolCatalog` in
/// TypeScript). Kept as a seam so the extension compiles and is tested before
/// `mcp_catalog` lands.
pub trait PbotCatalog {
    /// `catalog.initialTools()`: the eager core + `pbot_tools`.
    fn initial_tools(&self) -> Vec<PbotToolSchema>;
    /// `catalog.activeTools()`: initial tools plus everything described so far.
    fn active_tools(&self) -> Vec<PbotToolSchema>;
    /// `catalog.call(name, args)`.
    fn call(&mut self, name: &str, args: &Value) -> PbotCallResult;
}

/// The tool object handed to pi's `registerTool`. The execute half of the TS
/// object is [`CatalogExtension::execute`], keyed by `name`.
#[derive(Clone, Debug, PartialEq)]
pub struct PiTool {
    pub name: String,
    pub label: String,
    pub description: String,
    pub parameters: Map<String, Value>,
}

/// The slice of pi's ExtensionAPI this adapter uses.
pub trait PbotPiApi {
    /// `pi.registerTool({ name, label, description, parameters })`. An `Err`
    /// is a failed registration (TS: `registerTool` threw).
    fn register_tool(&mut self, tool: PiTool) -> Result<(), String>;
}

/// What a registered tool's `execute` returns: `{ content, details, isError? }`.
#[derive(Clone, Debug, PartialEq)]
pub struct PiToolResult {
    pub content: Vec<PbotContent>,
    pub details: Map<String, Value>,
    pub is_error: Option<bool>,
}

/// Whether this pi process should host the `pbot_*` tools.
pub fn pbot_tools_enabled(env: impl Fn(&str) -> Option<String>) -> bool {
    env(ENV_PBOT_TOOLS).as_deref() == Some("1") && env(ENV_SECURITY_SESSION).is_none()
}

/// `pbotToolsEnabled(process.env)`. `var_os` for the security session so a
/// non-UTF-8 value still reads as present (fail-closed, like TS `=== undefined`).
pub fn pbot_tools_enabled_process() -> bool {
    std::env::var(ENV_PBOT_TOOLS).ok().as_deref() == Some("1")
        && std::env::var_os(ENV_SECURITY_SESSION).is_none()
}

fn to_pi_result(r: PbotCallResult) -> PiToolResult {
    let mut details = Map::new();
    if let Some(sc) = r.structured_content {
        details.insert("structuredContent".into(), Value::Object(sc));
    }
    let is_error = (r.is_error == Some(true)).then_some(true);
    PiToolResult {
        content: r.content,
        details,
        is_error,
    }
}

/// The live registration state: the catalog plus the set of tool names
/// already handed to pi.
pub struct CatalogExtension<C: PbotCatalog> {
    catalog: C,
    registered: HashSet<String>,
}

impl<C: PbotCatalog> CatalogExtension<C> {
    /// `register(schema)`: throws like TS — the name is marked before the
    /// call, so a failed registration leaves it absent only via the lazy
    /// sweep's catch, never on the eager load path.
    fn register(&mut self, pi: &mut impl PbotPiApi, schema: &PbotToolSchema) -> Result<(), String> {
        if self.registered.contains(&schema.name) {
            return Ok(());
        }
        self.registered.insert(schema.name.clone());
        let tool = PiTool {
            name: schema.name.clone(),
            label: schema.name.clone(),
            description: schema.description.clone(),
            parameters: schema.input_schema.clone(),
        };
        pi.register_tool(tool)
    }

    /// One registered tool's `execute(_id, params)`: run
    /// `catalog.call(name, params ?? {})`.
    ///
    /// A describe loaded a lazy tool: make it native for the rest of the turn.
    pub fn execute(
        &mut self,
        pi: &mut impl PbotPiApi,
        name: &str,
        params: Option<&Value>,
    ) -> PiToolResult {
        let args = match params {
            None | Some(Value::Null) => Value::Object(Map::new()),
            Some(v) => v.clone(),
        };
        let result = self.catalog.call(name, &args);
        if name == PBOT_TOOLS_NAME {
            for t in self.catalog.active_tools() {
                if !self.registered.contains(&t.name) {
                    // Registration failing is not fatal here — pbot_tools
                    // call still works, and the next sweep retries it.
                    if self.register(pi, &t).is_err() {
                        self.registered.remove(&t.name);
                    }
                }
            }
        }
        to_pi_result(result)
    }

    /// The tool names pi currently has registered (for the host / tests).
    pub fn registered(&self) -> &HashSet<String> {
        &self.registered
    }

    /// Access to the underlying catalog (the host owns the session).
    pub fn catalog(&self) -> &C {
        &self.catalog
    }

    pub fn catalog_mut(&mut self) -> &mut C {
        &mut self.catalog
    }
}

/// Register the catalog's tools on a pi extension API:
/// `registerCatalogOnPi(pi, catalog)`. Exported with the catalog as a
/// parameter so tests can drive it with a fake pi and fake catalog.
pub fn register_catalog_on_pi<C: PbotCatalog>(
    pi: &mut impl PbotPiApi,
    catalog: C,
) -> Result<CatalogExtension<C>, String> {
    let mut ext = CatalogExtension {
        catalog,
        registered: HashSet::new(),
    };
    for t in ext.catalog.initial_tools() {
        // TS `register()` has no try/catch on the load loop: a throw
        // propagates out of registerCatalogOnPi / phantombotPbotExtension.
        ext.register(pi, &t)?;
    }
    Ok(ext)
}

/// `phantombotPbotExtension(pi)`: the inline extension factory embeddedPi
/// hands to pi's `main()`. Registers nothing unless the harness opted this
/// spawn in. `build_host_catalog` is `host.ts::buildHostCatalog` (its own R6
/// PR), injected so the gate is testable.
pub fn phantombot_pbot_extension<P: PbotPiApi, C: PbotCatalog, E: Fn(&str) -> Option<String>>(
    pi: &mut P,
    env: E,
    build_host_catalog: impl FnOnce() -> C,
) -> Result<Option<CatalogExtension<C>>, String> {
    if !pbot_tools_enabled(env) {
        return Ok(None);
    }
    register_catalog_on_pi(pi, build_host_catalog()).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct FakeCatalog {
        tools: Vec<PbotToolSchema>,
        eager: Vec<String>,
        loaded: Vec<String>,
        calls: Vec<(String, Value)>,
    }

    impl FakeCatalog {
        /// Mirrors the TS `catalog()` helper: eager core + `pbot_tools`, with
        /// `pbot_task` lazy until `pbot_tools describe` loads it.
        fn new() -> Self {
            let schema = |name: &str| PbotToolSchema {
                name: name.to_string(),
                description: format!("{name} tool"),
                input_schema: Map::new(),
            };
            Self {
                tools: vec![
                    schema("pbot_memory"),
                    schema("pbot_vault"),
                    schema("pbot_task"),
                ],
                eager: vec!["pbot_memory".into(), "pbot_vault".into()],
                loaded: Vec::new(),
                calls: Vec::new(),
            }
        }

        fn schema(&self, name: &str) -> PbotToolSchema {
            self.tools.iter().find(|t| t.name == name).unwrap().clone()
        }

        fn describe(&mut self, name: &str) -> PbotCallResult {
            if name == "pbot_task" {
                self.loaded.push(name.to_string());
            }
            PbotCallResult {
                content: vec![PbotContent::Text {
                    text: format!("{name}:described"),
                }],
                is_error: None,
                structured_content: None,
            }
        }
    }

    impl PbotCatalog for FakeCatalog {
        fn initial_tools(&self) -> Vec<PbotToolSchema> {
            let mut out: Vec<PbotToolSchema> = self.eager.iter().map(|n| self.schema(n)).collect();
            out.push(PbotToolSchema {
                name: PBOT_TOOLS_NAME.into(),
                description: "discover tools".into(),
                input_schema: Map::new(),
            });
            out
        }

        fn active_tools(&self) -> Vec<PbotToolSchema> {
            let mut out = self.initial_tools();
            for n in &self.loaded {
                if n != PBOT_TOOLS_NAME && !out.iter().any(|t| &t.name == n) {
                    out.push(self.schema(n));
                }
            }
            out
        }

        fn call(&mut self, name: &str, args: &Value) -> PbotCallResult {
            self.calls.push((name.to_string(), args.clone()));
            match name {
                "pbot_tools" => {
                    let action = args.get("action").and_then(Value::as_str);
                    if action == Some("describe") {
                        let target = args
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        return self.describe(&target);
                    }
                    if action == Some("call") {
                        let target = args
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let inner = args.get("args").cloned().unwrap_or_else(|| json!({}));
                        return self.call(&target, &inner);
                    }
                    PbotCallResult {
                        content: vec![PbotContent::Text {
                            text: format!("pbot_tools:ok:{}", json!(args)),
                        }],
                        is_error: None,
                        structured_content: None,
                    }
                }
                other => PbotCallResult {
                    content: vec![PbotContent::Text {
                        text: format!("{other}:ok:{}", json!(args)),
                    }],
                    is_error: None,
                    structured_content: None,
                },
            }
        }
    }

    struct FakePi {
        tools: Vec<PiTool>,
        fail: Vec<String>,
    }

    impl FakePi {
        fn new() -> Self {
            Self {
                tools: Vec::new(),
                fail: Vec::new(),
            }
        }

        /// Register a tool name whose first `registerTool` call throws.
        fn failing_once(name: &str) -> Self {
            Self {
                tools: Vec::new(),
                fail: vec![name.to_string()],
            }
        }

        fn names(&self) -> Vec<String> {
            let mut n: Vec<String> = self.tools.iter().map(|t| t.name.clone()).collect();
            n.sort();
            n
        }
    }

    impl PbotPiApi for FakePi {
        fn register_tool(&mut self, tool: PiTool) -> Result<(), String> {
            if let Some(i) = self.fail.iter().position(|n| n == &tool.name) {
                self.fail.remove(i);
                return Err("pi refused".into());
            }
            self.tools.push(tool);
            Ok(())
        }
    }

    #[test]
    fn registers_only_the_eager_core_at_load() {
        let mut pi = FakePi::new();
        let ext = register_catalog_on_pi(&mut pi, FakeCatalog::new()).unwrap();
        assert_eq!(pi.names(), vec!["pbot_memory", "pbot_tools", "pbot_vault"]);
        assert_eq!(pi.tools[0].label, pi.tools[0].name);
        assert!(ext.registered().contains("pbot_tools"));
    }

    #[test]
    fn describe_registers_the_lazy_tool_natively_which_then_runs_in_process() {
        let mut pi = FakePi::new();
        let mut ext = register_catalog_on_pi(&mut pi, FakeCatalog::new()).unwrap();
        let r = ext.execute(
            &mut pi,
            "pbot_tools",
            Some(&json!({"action": "describe", "name": "pbot_task"})),
        );
        assert_eq!(
            r.content,
            vec![PbotContent::Text {
                text: "pbot_task:described".into()
            }]
        );
        assert!(pi.names().contains(&"pbot_task".to_string()));

        let r = ext.execute(&mut pi, "pbot_task", Some(&json!({"action": "list"})));
        assert_eq!(
            r.content,
            vec![PbotContent::Text {
                text: "pbot_task:ok:{\"action\":\"list\"}".into()
            }]
        );
        assert_eq!(r.is_error, None);
    }

    #[test]
    fn pbot_tools_call_reaches_a_lazy_tool_without_describe() {
        let mut pi = FakePi::new();
        let mut ext = register_catalog_on_pi(&mut pi, FakeCatalog::new()).unwrap();
        let r = ext.execute(
            &mut pi,
            "pbot_tools",
            Some(&json!({"action": "call", "name": "pbot_task", "args": {"action": "list"}})),
        );
        let text = match &r.content[0] {
            PbotContent::Text { text } => text,
            other => panic!("expected text, got {other:?}"),
        };
        assert!(text.contains("pbot_task:ok"), "{text}");
        assert_eq!(r.is_error, None);
        // `call` reaches it without loading it as a native tool.
        assert!(!pi.names().contains(&"pbot_task".to_string()));
    }

    #[test]
    fn enabled_only_when_the_harness_set_the_flag_and_no_security_session_is_live() {
        let env = |pairs: &[(&str, &str)]| {
            let pairs: Vec<(String, String)> = pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| k == name)
                    .map(|(_, v)| v.clone())
            }
        };
        assert!(!pbot_tools_enabled(env(&[])));
        assert!(pbot_tools_enabled(env(&[(ENV_PBOT_TOOLS, "1")])));
        assert!(!pbot_tools_enabled(env(&[
            (ENV_PBOT_TOOLS, "1"),
            (ENV_SECURITY_SESSION, "{}")
        ])));
        assert!(!pbot_tools_enabled(env(&[(ENV_PBOT_TOOLS, "0")])));
    }

    #[test]
    fn missing_params_default_to_an_empty_object() {
        let mut pi = FakePi::new();
        let mut ext = register_catalog_on_pi(&mut pi, FakeCatalog::new()).unwrap();
        ext.execute(&mut pi, "pbot_memory", None);
        assert_eq!(
            ext.catalog().calls.last().unwrap().1,
            json!({}),
            "params ?? {{}}"
        );
        ext.execute(&mut pi, "pbot_memory", Some(&Value::Null));
        assert_eq!(ext.catalog().calls.last().unwrap().1, json!({}));
    }

    #[test]
    fn structured_content_rides_in_details_and_is_error_is_carried() {
        let mut ext = CatalogExtension {
            catalog: FakeCatalog::new(),
            registered: HashSet::new(),
        };
        let mut pi = FakePi::new();
        // Drive to_pi_result through the seam types directly.
        let ok = to_pi_result(PbotCallResult {
            content: vec![PbotContent::Text { text: "x".into() }],
            is_error: None,
            structured_content: Some(Map::from_iter([("rows".to_string(), json!([1, 2]))])),
        });
        assert_eq!(
            ok.details.get("structuredContent"),
            Some(&json!({"rows": [1, 2]}))
        );
        assert_eq!(ok.is_error, None);

        let err = to_pi_result(PbotCallResult {
            content: vec![PbotContent::Text { text: "bad".into() }],
            is_error: Some(true),
            structured_content: None,
        });
        assert_eq!(err.is_error, Some(true));
        assert!(err.details.is_empty());

        // And execute carries a fake's plain result through.
        let r = ext.execute(&mut pi, "pbot_memory", Some(&json!({"action": "search"})));
        assert_eq!(r.is_error, None);
        assert!(r.details.is_empty());
    }

    #[test]
    fn a_failed_lazy_registration_is_not_fatal_and_retries_next_time() {
        let mut pi = FakePi::failing_once("pbot_task");
        let mut ext = register_catalog_on_pi(&mut pi, FakeCatalog::new()).unwrap();
        let r = ext.execute(
            &mut pi,
            "pbot_tools",
            Some(&json!({"action": "describe", "name": "pbot_task"})),
        );
        // pbot_tools call still worked.
        assert_eq!(
            r.content,
            vec![PbotContent::Text {
                text: "pbot_task:described".into()
            }]
        );
        assert!(!pi.names().contains(&"pbot_task".to_string()));
        assert!(!ext.registered().contains("pbot_task"));

        // The next pbot_tools execution re-attempts and succeeds.
        ext.execute(
            &mut pi,
            "pbot_tools",
            Some(&json!({"action": "call", "name": "pbot_task", "args": {}})),
        );
        assert!(pi.names().contains(&"pbot_task".to_string()));
        assert!(ext.registered().contains("pbot_task"));
    }

    #[test]
    fn a_failed_eager_registration_propagates_like_ts() {
        let mut pi = FakePi::failing_once("pbot_vault");
        let err = register_catalog_on_pi(&mut pi, FakeCatalog::new())
            .err()
            .expect("eager failure must propagate");
        assert_eq!(err, "pi refused");
        // The load loop aborted at the failing tool, like TS.
        assert_eq!(pi.names(), vec!["pbot_memory"]);

        // The factory propagates the same throw (TS has no catch there).
        let mut pi = FakePi::failing_once("pbot_vault");
        let err = phantombot_pbot_extension(
            &mut pi,
            |name| (name == ENV_PBOT_TOOLS).then(|| "1".to_string()),
            FakeCatalog::new,
        )
        .err()
        .expect("factory must propagate the eager throw");
        assert_eq!(err, "pi refused");
    }

    #[test]
    fn the_extension_factory_registers_nothing_without_the_opt_in_flag() {
        let mut pi = FakePi::new();
        let mut built = false;
        let ext = phantombot_pbot_extension(
            &mut pi,
            |_| None,
            || {
                built = true;
                FakeCatalog::new()
            },
        )
        .unwrap();
        assert!(ext.is_none());
        assert!(
            !built,
            "host catalog must not be built when the gate is shut"
        );
        assert!(pi.tools.is_empty());

        let ext = phantombot_pbot_extension(
            &mut pi,
            |name| (name == ENV_PBOT_TOOLS).then(|| "1".to_string()),
            FakeCatalog::new,
        )
        .unwrap();
        assert!(ext.is_some());
        assert_eq!(pi.names(), vec!["pbot_memory", "pbot_tools", "pbot_vault"]);
    }

    #[test]
    fn a_live_security_session_keeps_the_extension_shut() {
        let mut pi = FakePi::new();
        let ext = phantombot_pbot_extension(
            &mut pi,
            |name| match name {
                ENV_PBOT_TOOLS => Some("1".into()),
                ENV_SECURITY_SESSION => Some("{}".into()),
                _ => None,
            },
            FakeCatalog::new,
        )
        .unwrap();
        assert!(ext.is_none());
        assert!(pi.tools.is_empty());
    }
}

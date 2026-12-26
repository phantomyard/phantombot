//! The live `buildHostCatalog` (src/pbot/host.ts): the `pbot_*` tools over the
//! production action runner, plus the persona's registered MCP servers, opened
//! on the first upstream search, describe or call.

use std::collections::BTreeMap;
use std::rc::Rc;

use serde_json::{Map, Value};

use crate::mcp_catalog::{CatalogHub, PbotTool, PbotToolOutput, ToolCatalog};
use crate::mcp_hub::McpHub;
use crate::mcp_proxy_stdio::HubCatalog;
use crate::mcp_registry;
use crate::mcp_transport::{LiveMcpConnector, LiveMcpTransportHost};
use crate::pbot_runner::NativeRunner;
use crate::pbot_tools::{
    pbot_context_from_env, pbot_tool_specs, run_pbot_tool, PbotContext, PbotToolSpec,
};

/// One `pbot_*` tool, run in process.
struct NativeTool(PbotToolSpec);

impl PbotTool<PbotContext> for NativeTool {
    fn name(&self) -> &str {
        self.0.name
    }
    fn description(&self) -> &str {
        self.0.description
    }
    fn input_schema(&self) -> Map<String, Value> {
        self.0.input_schema.as_object().cloned().unwrap_or_default()
    }
    fn run(&self, args: &Value, ctx: &PbotContext) -> PbotToolOutput {
        let result = run_pbot_tool(self.0.name, args, ctx, &mut NativeRunner::new());
        PbotToolOutput {
            text: result.text,
            is_error: result.is_error.then_some(true),
        }
    }
}

/// `openPersonaHub(persona)`: `Ok(None)` when the persona registers no server;
/// the vault is then never opened.
pub(crate) fn open_persona_hub(persona: Option<&str>) -> Result<Option<McpHub>, String> {
    let cfg = crate::config::load(None).map_err(|e| e.to_string())?;
    let persona = crate::ask::resolve_persona(persona, &cfg);
    let dir = cfg.personas_dir.join(&persona);
    let registry = mcp_registry::load_registry(&dir)?;
    if registry.mcp_servers.is_empty() {
        return Ok(None);
    }
    let vault = Rc::new(crate::vault::resolve::open_or_create(&dir)?);
    let host = LiveMcpTransportHost::with_vault(Rc::clone(&vault));
    Ok(Some(McpHub::new(
        registry,
        Box::new(LiveMcpConnector::new(host, vault)),
    )))
}

/// `buildHostCatalog(env, explicitPersona)`. A hub that cannot be opened reads
/// as no hub (`hubFactory().catch(() => undefined)`).
pub fn host_catalog(
    env: &BTreeMap<String, String>,
    explicit_persona: Option<&str>,
) -> ToolCatalog<PbotContext> {
    let mut ctx = pbot_context_from_env(env);
    if let Some(p) = explicit_persona.filter(|p| !p.is_empty()) {
        ctx.persona = Some(p.to_string());
    }
    let persona = ctx.persona.clone();
    let tools = pbot_tool_specs()
        .into_iter()
        .map(|spec| Box::new(NativeTool(spec)) as Box<dyn PbotTool<PbotContext>>)
        .collect();
    ToolCatalog::new(
        ctx,
        tools,
        Some(Box::new(move || {
            let hub = open_persona_hub(persona.as_deref()).ok().flatten()?;
            Some(Box::new(HubCatalog::new(hub)) as Box<dyn CatalogHub>)
        })),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_catalog_starts_with_the_eager_core_and_loads_the_rest_on_describe() {
        let env = BTreeMap::from([("PHANTOMBOT_PERSONA".to_string(), "robbie".to_string())]);
        let mut catalog = host_catalog(&env, None);
        let names = |c: &ToolCatalog<PbotContext>| -> Vec<String> {
            c.active_tools().into_iter().map(|t| t.name).collect()
        };
        assert_eq!(names(&catalog), ["pbot_memory", "pbot_vault", "pbot_tools"]);
        for spec in pbot_tool_specs() {
            if !catalog.is_loaded(spec.name) {
                catalog.describe(spec.name).unwrap();
            }
        }
        assert_eq!(names(&catalog).len(), pbot_tool_specs().len() + 1);
    }

    #[test]
    fn a_bad_call_is_an_error_result_not_a_crash() {
        let mut catalog = host_catalog(&BTreeMap::new(), Some("robbie"));
        let r = catalog.call("pbot_memory", &json!({ "action": "fly" }));
        assert_eq!(r.is_error, Some(true));
    }
}

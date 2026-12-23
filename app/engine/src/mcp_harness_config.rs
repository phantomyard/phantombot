//! Build the `--mcp-config` payload phantombot hands to MCP-native harnesses
//! so they see phantombot's OWN registered servers — and ONLY those
//! (src/mcp/harnessConfig.ts, R6).
//!
//! Since #820 the proxy is projected on EVERY foreground turn, registered
//! servers or not: it carries the typed `pbot_*` tools, which every persona
//! has. Background/nightly turns (`mcpMode "none"`) still get
//! `EMPTY_MCP_CONFIG`, and the isolation guarantee holds either way because
//! claude runs with `--strict-mcp-config`.
//!
//! The env a proxy child needs comes from [`proxy_env`]: the location vars of
//! the current engine scope (or the parent's own host locations), the persona
//! and the turn context. Never a secret: the proxy opens the vault itself.

use std::collections::BTreeMap;

use crate::engine_scope::{current_engine_scope, scoped_child_env, HOST_LOCATION_ENV};
use crate::turn::env::TRUSTED_ENV_VAR;
use crate::turn::harness::HarnessRequest;

/// Empty (zero-server) strict config — the safe default and the
/// nightly/background payload.
pub const EMPTY_MCP_CONFIG: &str = "{\"mcpServers\":{}}";

/// The XDG base directories phantombot derives its stores from.
const XDG_LOCATION_ENV: [&str; 3] = ["XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME"];

/// An ordered set of env pairs, mirroring a JS object literal's key order
/// (assigning an existing key replaces its value in place).
type OrderedEnv = Vec<(String, String)>;

fn set_env(env: &mut OrderedEnv, key: &str, value: String) {
    if let Some(slot) = env.iter_mut().find(|(k, _)| k == key) {
        slot.1 = value;
    } else {
        env.push((key.to_string(), value));
    }
}

/// `proxyInvocation(persona?)`: the argv that re-invokes THIS phantombot to
/// run the proxy. Under a compiled binary `exec_path` IS phantombot; under
/// `bun src/index.ts` the entrypoint is the first arg.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyInvocation {
    pub command: String,
    pub args: Vec<String>,
}

pub fn proxy_invocation(
    exec_path: &str,
    argv1: Option<&str>,
    persona: Option<&str>,
) -> ProxyInvocation {
    let entry = argv1.unwrap_or("");
    let dev = entry.ends_with(".ts") || entry.ends_with(".js");
    let mut args: Vec<String> = Vec::new();
    if dev {
        args.push(entry.to_string());
    }
    args.push("mcp".into());
    args.push("proxy".into());
    if let Some(p) = persona.filter(|p| !p.is_empty()) {
        args.push("--persona".into());
        args.push(p.to_string());
    }
    ProxyInvocation {
        command: exec_path.to_string(),
        args,
    }
}

/// The turn the proxy child serves. Passed explicitly: an MCP client is not
/// required to hand its own environment to a stdio server (codex does not).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProxyTurnContext {
    pub conversation: Option<String>,
    pub turn_id: Option<String>,
    pub trusted: bool,
}

/// `proxyLocationEnv(env)` — where the proxy child must look for personas,
/// vault, registry and memory. Inside an engine scope: exactly the scoped
/// roots + marker; host location overrides are deliberately NOT forwarded.
/// Outside a scope: the parent's own XDG roots and host location overrides,
/// explicitly.
pub fn proxy_location_env(env: &BTreeMap<String, String>) -> OrderedEnv {
    if current_engine_scope().is_some() {
        // `scopedChildEnv()` records in TS insertion order: the three XDG
        // roots, then the marker (a BTreeMap would sort the marker first).
        let scoped = scoped_child_env();
        let order = [
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_STATE_HOME",
            crate::engine_scope::ENV_ENGINE_SCOPE,
        ];
        return order
            .into_iter()
            .filter_map(|k| scoped.get(k).map(|v| (k.to_string(), v.clone())))
            .collect();
    }
    let mut out: OrderedEnv = Vec::new();
    for k in XDG_LOCATION_ENV.iter().chain(HOST_LOCATION_ENV.iter()) {
        if let Some(v) = env.get(*k) {
            if !v.is_empty() {
                out.push(((*k).to_string(), v.clone()));
            }
        }
    }
    out
}

/// `proxyEnv(persona, ctx)`: the env a proxy child needs to act for this
/// turn — locations, persona, conversation, turn id, trust tier.
pub fn proxy_env(
    persona: &str,
    ctx: &ProxyTurnContext,
    env: &BTreeMap<String, String>,
) -> OrderedEnv {
    let mut out = proxy_location_env(env);
    set_env(&mut out, "PHANTOMBOT_PERSONA", persona.to_string());
    if let Some(c) = ctx.conversation.as_deref().filter(|s| !s.is_empty()) {
        set_env(&mut out, "PHANTOMBOT_CONVERSATION", c.to_string());
    }
    if let Some(t) = ctx.turn_id.as_deref().filter(|s| !s.is_empty()) {
        set_env(&mut out, "PHANTOMBOT_TURN_ID", t.to_string());
    }
    if ctx.trusted {
        set_env(&mut out, TRUSTED_ENV_VAR, "1".into());
    }
    out
}

fn json_string(s: &str) -> String {
    serde_json::to_string(s).expect("string serializes")
}

fn mcp_config_json(inv: &ProxyInvocation, env: &OrderedEnv) -> String {
    let args = inv
        .args
        .iter()
        .map(|a| json_string(a))
        .collect::<Vec<_>>()
        .join(",");
    let env_json = env
        .iter()
        .map(|(k, v)| format!("{}:{}", json_string(k), json_string(v)))
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "{{\"mcpServers\":{{\"phantombot\":{{\"command\":{},\"args\":[{}],\"env\":{{{}}}}}}}}}",
        json_string(&inv.command),
        args,
        env_json
    )
}

/// `buildForegroundMcpConfig(persona, ctx)`: resolve the `--mcp-config` JSON
/// for a foreground claude turn. Best-effort: any failure resolves to the
/// empty config, so a broken config can never break a turn.
///
/// `default_persona` is `loadConfig().defaultPersona`; `Err` mirrors a throw
/// from `loadConfig`, which yields [`EMPTY_MCP_CONFIG`].
#[allow(clippy::too_many_arguments)]
pub fn build_foreground_mcp_config(
    persona: Option<&str>,
    ctx: &ProxyTurnContext,
    env: &BTreeMap<String, String>,
    exec_path: &str,
    argv1: Option<&str>,
    default_persona: impl FnOnce() -> Result<String, ()>,
) -> String {
    let Some(name) = resolve_proxy_persona(persona, env, default_persona) else {
        return EMPTY_MCP_CONFIG.to_string();
    };
    let inv = proxy_invocation(exec_path, argv1, Some(&name));
    let child_env = proxy_env(&name, ctx, env);
    mcp_config_json(&inv, &child_env)
}

/// [`build_foreground_mcp_config`] for the turn `req` describes, in this
/// process.
pub fn foreground_mcp_config_for(req: &HarnessRequest) -> String {
    let exe = std::env::current_exe().unwrap_or_else(|_| "phantombot".into());
    build_foreground_mcp_config(
        req.persona.as_deref(),
        &ProxyTurnContext {
            conversation: req.conversation.clone(),
            turn_id: req.turn_id.clone(),
            trusted: req.trusted,
        },
        &crate::turn::env::process_env(),
        &exe.to_string_lossy(),
        None,
        || crate::vault::spawn_env::default_persona().map_err(drop),
    )
}

/// `resolveProxyPersona(persona)`: the explicit persona, else
/// `PHANTOMBOT_PERSONA || defaultPersona` after `loadConfig()` succeeds.
fn resolve_proxy_persona(
    persona: Option<&str>,
    env: &BTreeMap<String, String>,
    default_persona: impl FnOnce() -> Result<String, ()>,
) -> Option<String> {
    if let Some(p) = persona.filter(|p| !p.is_empty()) {
        return Some(p.to_string());
    }
    let cfg_default = default_persona().ok()?;
    let env_persona = env
        .get("PHANTOMBOT_PERSONA")
        .filter(|s| !s.is_empty())
        .cloned();
    env_persona.or(Some(cfg_default))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn compiled_invocation_has_no_entrypoint() {
        let inv = proxy_invocation("/usr/bin/pb", Some("/usr/bin/pb"), None);
        assert_eq!(inv.command, "/usr/bin/pb");
        assert_eq!(inv.args, vec!["mcp", "proxy"]);
    }

    #[test]
    fn dev_invocation_passes_entrypoint_and_persona() {
        let inv = proxy_invocation("/usr/bin/bun", Some("/repo/src/index.ts"), Some("omar"));
        assert_eq!(inv.command, "/usr/bin/bun");
        assert_eq!(
            inv.args,
            vec!["/repo/src/index.ts", "mcp", "proxy", "--persona", "omar"]
        );
        let js = proxy_invocation("/usr/bin/bun", Some("/repo/dist/index.js"), None);
        assert_eq!(js.args, vec!["/repo/dist/index.js", "mcp", "proxy"]);
    }

    #[test]
    fn missing_argv1_is_not_a_dev_entry() {
        let inv = proxy_invocation("/usr/bin/pb", None, Some("kai"));
        assert_eq!(inv.args, vec!["mcp", "proxy", "--persona", "kai"]);
    }

    #[test]
    fn proxy_location_env_outside_scope_copies_only_location_vars() {
        let env = env_of(&[
            ("XDG_CONFIG_HOME", "/u/cfg"),
            ("XDG_DATA_HOME", ""),
            ("XDG_STATE_HOME", "/u/state"),
            ("PHANTOMBOT_STATE", "/u/pb-state"),
            ("PHANTOMBOT_CONFIG", "/u/config.toml"),
            ("SECRET_TOKEN", "never"),
        ]);
        let out = proxy_location_env(&env);
        let keys: Vec<&str> = out.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "XDG_CONFIG_HOME",
                "XDG_STATE_HOME",
                "PHANTOMBOT_CONFIG",
                "PHANTOMBOT_STATE"
            ]
        );
        assert!(out.iter().all(|(k, _)| k != "SECRET_TOKEN"));
        assert!(out.iter().all(|(k, _)| k != "XDG_DATA_HOME"));
    }

    #[test]
    fn proxy_location_env_inside_scope_is_the_scoped_child_env() {
        let scope = crate::engine_scope::EngineScope {
            config_home: "/r/cfg".into(),
            data_home: "/r/data".into(),
            state_home: "/r/state".into(),
            log_sink: None,
            persona: None,
        };
        let env = env_of(&[("PHANTOMBOT_CONFIG", "/host/config.toml")]);
        let out = crate::engine_scope::run_in_engine_scope(scope, || proxy_location_env(&env));
        let keys: Vec<&str> = out.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "XDG_CONFIG_HOME",
                "XDG_DATA_HOME",
                "XDG_STATE_HOME",
                "PHANTOMBOT_ENGINE_SCOPE"
            ]
        );
        // Host location overrides are never forwarded into a scope.
        assert!(out.iter().all(|(k, _)| k != "PHANTOMBOT_CONFIG"));
    }

    #[test]
    fn proxy_env_adds_persona_turn_context_and_trust_only_when_set() {
        let env = env_of(&[("XDG_CONFIG_HOME", "/u/cfg")]);
        let plain = proxy_env("omar", &ProxyTurnContext::default(), &env);
        assert_eq!(plain.len(), 2);
        assert_eq!(plain[1], ("PHANTOMBOT_PERSONA".into(), "omar".into()));

        let ctx = ProxyTurnContext {
            conversation: Some("conv-1".into()),
            turn_id: Some("turn-9".into()),
            trusted: true,
        };
        let full = proxy_env("omar", &ctx, &env);
        assert_eq!(
            full,
            vec![
                ("XDG_CONFIG_HOME".to_string(), "/u/cfg".to_string()),
                ("PHANTOMBOT_PERSONA".to_string(), "omar".to_string()),
                ("PHANTOMBOT_CONVERSATION".to_string(), "conv-1".to_string()),
                ("PHANTOMBOT_TURN_ID".to_string(), "turn-9".to_string()),
                (TRUSTED_ENV_VAR.to_string(), "1".to_string()),
            ]
        );
    }

    #[test]
    fn proxy_env_skips_empty_context_strings() {
        let ctx = ProxyTurnContext {
            conversation: Some(String::new()),
            turn_id: None,
            trusted: false,
        };
        let out = proxy_env("omar", &ctx, &BTreeMap::new());
        let keys: Vec<&str> = out.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, vec!["PHANTOMBOT_PERSONA"]);
    }

    #[test]
    fn foreground_config_is_strict_json_with_proxy_server() {
        let env = env_of(&[("PHANTOMBOT_STATE", "/u/state")]);
        let ctx = ProxyTurnContext {
            conversation: Some("c1".into()),
            turn_id: None,
            trusted: true,
        };
        let json = build_foreground_mcp_config(
            Some("omar"),
            &ctx,
            &env,
            "/usr/bin/pb",
            Some("/usr/bin/pb"),
            || Err(()),
        );
        assert_eq!(
            json,
            concat!(
                "{\"mcpServers\":{\"phantombot\":{\"command\":\"/usr/bin/pb\",",
                "\"args\":[\"mcp\",\"proxy\",\"--persona\",\"omar\"],",
                "\"env\":{\"PHANTOMBOT_STATE\":\"/u/state\",",
                "\"PHANTOMBOT_PERSONA\":\"omar\",",
                "\"PHANTOMBOT_CONVERSATION\":\"c1\",",
                "\"PHANTOMBOT_TRUSTED\":\"1\"}}}}"
            )
        );
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            parsed["mcpServers"]["phantombot"]["args"][3],
            serde_json::json!("omar")
        );
    }

    #[test]
    fn foreground_config_defaults_persona_to_env_then_config() {
        let env = env_of(&[("PHANTOMBOT_PERSONA", "kai")]);
        let json = build_foreground_mcp_config(
            None,
            &ProxyTurnContext::default(),
            &env,
            "/usr/bin/pb",
            None,
            || Ok("default-persona".into()),
        );
        assert!(json.contains("\"--persona\",\"kai\""), "{json}");
        let env2 = BTreeMap::new();
        let json2 = build_foreground_mcp_config(
            None,
            &ProxyTurnContext::default(),
            &env2,
            "/usr/bin/pb",
            None,
            || Ok("default-persona".into()),
        );
        assert!(
            json2.contains("\"--persona\",\"default-persona\""),
            "{json2}"
        );
    }

    #[test]
    fn foreground_config_falls_back_to_empty_when_config_fails() {
        let env = env_of(&[("PHANTOMBOT_PERSONA", "kai")]);
        let json = build_foreground_mcp_config(
            None,
            &ProxyTurnContext::default(),
            &env,
            "/usr/bin/pb",
            None,
            || Err(()),
        );
        assert_eq!(json, EMPTY_MCP_CONFIG);
    }

    #[test]
    fn explicit_persona_never_reads_config() {
        let called = std::cell::Cell::new(false);
        let json = build_foreground_mcp_config(
            Some("lena"),
            &ProxyTurnContext::default(),
            &BTreeMap::new(),
            "/usr/bin/pb",
            None,
            || {
                called.set(true);
                Err(())
            },
        );
        assert!(!called.get());
        assert!(json.contains("--persona"), "{json}");
        assert!(json.contains("lena"), "{json}");
    }

    #[test]
    fn foreground_config_inside_a_scope_carries_scoped_roots_and_no_host_vars() {
        let scope = crate::engine_scope::EngineScope {
            config_home: "/r/cfg".into(),
            data_home: "/r/data".into(),
            state_home: "/r/state".into(),
            log_sink: None,
            persona: None,
        };
        let env = env_of(&[("PHANTOMBOT_STATE", "/host/state")]);
        let json = crate::engine_scope::run_in_engine_scope(scope, || {
            build_foreground_mcp_config(
                Some("omar"),
                &ProxyTurnContext::default(),
                &env,
                "/usr/bin/pb",
                None,
                || Err(()),
            )
        });
        assert!(json.contains("\"XDG_CONFIG_HOME\":\"/r/cfg\""), "{json}");
        assert!(json.contains("\"PHANTOMBOT_ENGINE_SCOPE\":\"1\""), "{json}");
        assert!(!json.contains("PHANTOMBOT_STATE"), "{json}");
    }
}

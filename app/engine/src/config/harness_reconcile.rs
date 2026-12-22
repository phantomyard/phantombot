//! The ONE legacy-`pi` reconcile pass (`src/lib/harnessReconcile.ts`).
//!
//! Before the native harness there was a single `pi` harness id. It meant two
//! different things depending on config: "phantombot drives pi's provider and
//! models" (`[harnesses.pi.routing]` present) or "pi decides for itself" (no
//! routing, or the `use_local_config` opt-out). Those are now two ids:
//! `native` (the pi engine embedded in the phantombot binary) and `pi-host`
//! (the user's own installed `pi`).
//!
//! Two callers share the single decision: `loadConfig` (read time, maps legacy
//! ids in memory, never writes, no filesystem probe) and `phantombot doctor`
//! (repair on, with a live probe and a written config). This module is the
//! pure decision + the pure TOML document rewrite; the doctor's file walker
//! (`harnessConfigRepair.ts`) is separate.
//!
//! Decision table (legacy `pi` only):
//!   routing configured, key resolvable                 -> native
//!   routing configured, key NOWHERE, host pi present/unknown -> pi-host
//!   routing configured, key NOWHERE, host pi ABSENT    -> native
//!   no routing, host pi known ABSENT                   -> native
//!   no routing, host pi present OR unknown             -> pi-host
//!
//! Idempotent by construction: the output contains no legacy ids, so a second
//! pass finds nothing to change and reports zero changes.

use toml::Value;

use crate::config::pi_routing::ROUTING_LOCAL_CONFIG_KEY;
use crate::config::{Harnesses, PiRouting};
use crate::js;

pub const NATIVE_HARNESS_ID: &str = "native";
pub const PI_HOST_HARNESS_ID: &str = "pi-host";
pub const LEGACY_PI_HARNESS_ID: &str = "pi";

/// `PiEngineType`: what a pi-engine harness slot is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PiEngine {
    Native,
    Host,
}

impl PiEngine {
    /// The config id for this engine.
    pub fn id(self) -> &'static str {
        match self {
            PiEngine::Native => NATIVE_HARNESS_ID,
            PiEngine::Host => PI_HOST_HARNESS_ID,
        }
    }
}

/// `LegacyPiFacts` — the three injected facts the decision needs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LegacyPiFacts {
    /// Does this slot have phantombot-managed routing (and no local opt-out)?
    pub routing_configured: bool,
    /// Is a host `pi` binary installed? `None` = not probed (read time). Only
    /// a definite `false` may repair a routing-less legacy pi to native.
    pub host_pi_installed: Option<bool>,
    /// Can the slot's provider key be resolved for native mode? `None` = not
    /// checked (read time). Only a definite `false` may block the switch while
    /// the host pi can still serve (the 2026-09-13 Atlas defect).
    pub native_key_resolvable: Option<bool>,
}

/// `decideLegacyPi`: the single decision.
pub fn decide_legacy_pi(facts: &LegacyPiFacts) -> PiEngine {
    if facts.routing_configured {
        if facts.native_key_resolvable == Some(false) && facts.host_pi_installed != Some(false) {
            // A key exists nowhere and the host pi can still answer with its
            // own configuration: DON'T switch — that would break a working setup.
            return PiEngine::Host;
        }
        // Key resolvable, or no host pi to fall back to (then native is the
        // only engine that could ever serve this slot).
        return PiEngine::Native;
    }
    if facts.host_pi_installed == Some(false) {
        return PiEngine::Native;
    }
    PiEngine::Host
}

/// `isPiEngineType`: is this a pi-engine instance type, legacy or current?
pub fn is_pi_engine_type(kind: &str) -> bool {
    kind == NATIVE_HARNESS_ID || kind == PI_HOST_HARNESS_ID || kind == LEGACY_PI_HARNESS_ID
}

/// `routingIsConfigured` over a RAW TOML table or resolved routing object:
/// any model or provider stated, and no `use_local_config` opt-out. Accepts
/// both the TOML snake_case keys and the resolved camelCase fields.
pub fn routing_is_configured_raw(routing: Option<&Value>) -> bool {
    let Some(Value::Table(r)) = routing else {
        return false;
    };
    if r.get(ROUTING_LOCAL_CONFIG_KEY).and_then(Value::as_bool) == Some(true)
        || r.get("useLocalConfig").and_then(Value::as_bool) == Some(true)
    {
        return false;
    }
    [
        "provider",
        "primary_model",
        "image_model",
        "coding_model",
        "primaryModel",
        "imageModel",
        "codingModel",
    ]
    .iter()
    .any(|k| {
        r.get(*k)
            .and_then(Value::as_str)
            .is_some_and(|s| !js::trim(s).is_empty())
    })
}

/// `routingIsConfigured` over the typed `PiRouting` (read-time harnesses).
pub fn routing_is_configured(routing: Option<&PiRouting>) -> bool {
    let Some(r) = routing else { return false };
    if r.use_local_config == Some(true) {
        return false;
    }
    [
        &r.provider,
        &r.primary_model,
        &r.image_model,
        &r.coding_model,
    ]
    .iter()
    .any(|v| v.as_deref().is_some_and(|s| !js::trim(s).is_empty()))
}

/// `piEngineFor`: which pi engine a chain id runs on, or `None` for a non-pi
/// id (claude, codex, unknown). A legacy `pi` goes through the same decision.
pub fn pi_engine_for(h: &Harnesses, id: &str) -> Option<PiEngine> {
    match id {
        NATIVE_HARNESS_ID => return Some(PiEngine::Native),
        PI_HOST_HARNESS_ID => return Some(PiEngine::Host),
        LEGACY_PI_HARNESS_ID => {
            return Some(decide_legacy_pi(&LegacyPiFacts {
                routing_configured: routing_is_configured(h.pi.routing.as_ref()),
                ..Default::default()
            }))
        }
        _ => {}
    }
    let inst = h.instances.as_ref()?.get(id)?;
    match inst.kind.as_str() {
        NATIVE_HARNESS_ID => Some(PiEngine::Native),
        PI_HOST_HARNESS_ID => Some(PiEngine::Host),
        LEGACY_PI_HARNESS_ID => Some(decide_legacy_pi(&LegacyPiFacts {
            routing_configured: routing_is_configured(inst.routing.as_ref()),
            ..Default::default()
        })),
        _ => None,
    }
}

/// `mapLegacyChain`: map one chain's legacy ids. Returns the same ids when
/// nothing changed; a duplicate target (e.g. `["pi", "pi-host"]`) collapses.
pub fn map_legacy_chain(chain: &[String], facts: &LegacyPiFacts) -> Vec<String> {
    if !chain.iter().any(|id| id == LEGACY_PI_HARNESS_ID) {
        return chain.to_vec();
    }
    let target = decide_legacy_pi(facts).id();
    let mut out: Vec<String> = Vec::new();
    for id in chain {
        let next = if id == LEGACY_PI_HARNESS_ID {
            target
        } else {
            id.as_str()
        };
        if out.iter().any(|x| x == next) && next != id.as_str() {
            continue;
        }
        out.push(next.to_string());
    }
    out
}

/// One changed dotted TOML path, e.g. `harnesses.chain`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcileChange {
    pub path: String,
    pub from: String,
    pub to: String,
    pub reason: String,
}

/// Key resolvability probe: `(persona, instance_id)` -> resolvable. Persona
/// `None` = the file's own `[harnesses]` section; instance id `None` = the
/// unnamed `[harnesses.pi]` slot.
pub type NativeKeyProbe<'a> = &'a dyn Fn(Option<&str>, Option<&str>) -> Option<bool>;

/// `ReconcileFacts` — the injected facts for a whole document walk. Closures
/// take `persona` (None = the file's own `[harnesses].chain`); the key probe
/// also takes `instance_id` (None = the unnamed `[harnesses.pi]` slot).
pub struct ReconcileFacts<'a> {
    pub routing_configured: &'a dyn Fn(Option<&str>) -> bool,
    pub host_pi_installed: Option<bool>,
    pub native_key_resolvable: Option<NativeKeyProbe<'a>>,
}

static NO_ROUTING: fn(Option<&str>) -> bool = |_| false;

impl Default for ReconcileFacts<'_> {
    fn default() -> Self {
        ReconcileFacts {
            routing_configured: &NO_ROUTING,
            host_pi_installed: None,
            native_key_resolvable: None,
        }
    }
}

/// `ReconcileResult`: the rewritten document plus the changes; zero changes
/// means the caller must not write.
#[derive(Debug, Clone, PartialEq)]
pub struct ReconcileResult {
    pub toml: toml::Table,
    pub changes: Vec<ReconcileChange>,
}

fn reason_for(facts: &LegacyPiFacts, to: PiEngine) -> &'static str {
    if to == PiEngine::Host {
        if facts.routing_configured && facts.native_key_resolvable == Some(false) {
            return "routing is configured but no provider key was found anywhere — kept on the host's own pi rather than switch to a native brain that cannot authenticate";
        }
        return "no phantombot routing — runs the host's own pi configuration";
    }
    if facts.routing_configured {
        "phantombot provider/model routing is configured — runs on the embedded pi engine"
    } else {
        "no host pi installed and no routing — repaired to the embedded pi engine"
    }
}

fn json_array(ids: &[String]) -> String {
    serde_json::to_string(ids).unwrap_or_else(|_| "[]".into())
}

fn map_chain_at(
    holder: &mut toml::Table,
    path: &str,
    persona: Option<&str>,
    facts: &ReconcileFacts,
    changes: &mut Vec<ReconcileChange>,
) {
    let Some(chain) = holder.get("chain").and_then(Value::as_array) else {
        return;
    };
    let ids: Vec<String> = chain
        .iter()
        .filter_map(|x| x.as_str().map(str::to_string))
        .collect();
    if !ids.iter().any(|id| id == LEGACY_PI_HARNESS_ID) {
        return;
    }
    let legacy = LegacyPiFacts {
        routing_configured: (facts.routing_configured)(persona),
        host_pi_installed: facts.host_pi_installed,
        native_key_resolvable: facts
            .native_key_resolvable
            .and_then(|probe| probe(persona, None)),
    };
    let next = map_legacy_chain(&ids, &legacy);
    let to = decide_legacy_pi(&legacy);
    holder.insert(
        "chain".into(),
        Value::Array(next.iter().cloned().map(Value::String).collect()),
    );
    changes.push(ReconcileChange {
        path: path.to_string(),
        from: json_array(&ids),
        to: json_array(&next),
        reason: reason_for(&legacy, to).to_string(),
    });
}

/// `reconcileHarnessToml`: reconcile one config.toml document. Pure — returns
/// a NEW document plus the list of changes; the input is never mutated.
/// Zero changes means the caller must not write (which keeps a second doctor
/// run byte-identical).
pub fn reconcile_harness_toml(input: &toml::Table, facts: &ReconcileFacts) -> ReconcileResult {
    let mut toml = input.clone();
    let mut changes = Vec::new();
    {
        let Some(harnesses) = toml.get_mut("harnesses").and_then(Value::as_table_mut) else {
            return ReconcileResult { toml, changes };
        };

        map_chain_at(harnesses, "harnesses.chain", None, facts, &mut changes);
    }

    let persona_names: Vec<String> = toml
        .get("harnesses")
        .and_then(Value::as_table)
        .and_then(|h| h.get("personas"))
        .and_then(Value::as_table)
        .map(|p| p.keys().cloned().collect())
        .unwrap_or_default();
    for name in persona_names {
        let entry_path = format!("harnesses.personas.{name}.chain");
        let entry = toml
            .get_mut("harnesses")
            .and_then(Value::as_table_mut)
            .and_then(|h| h.get_mut("personas"))
            .and_then(Value::as_table_mut)
            .and_then(|p| p.get_mut(&name))
            .and_then(Value::as_table_mut);
        if let Some(entry) = entry {
            map_chain_at(entry, &entry_path, Some(&name), facts, &mut changes);
        }
    }

    let instance_ids: Vec<String> = toml
        .get("harnesses")
        .and_then(Value::as_table)
        .and_then(|h| h.get("instances"))
        .and_then(Value::as_table)
        .map(|i| i.keys().cloned().collect())
        .unwrap_or_default();
    for id in instance_ids {
        let entry = toml
            .get_mut("harnesses")
            .and_then(Value::as_table_mut)
            .and_then(|h| h.get_mut("instances"))
            .and_then(Value::as_table_mut)
            .and_then(|i| i.get_mut(&id))
            .and_then(Value::as_table_mut);
        let Some(entry) = entry else { continue };
        if entry.get("type").and_then(Value::as_str) != Some(LEGACY_PI_HARNESS_ID) {
            continue;
        }
        let legacy = LegacyPiFacts {
            routing_configured: routing_is_configured_raw(entry.get("routing")),
            host_pi_installed: facts.host_pi_installed,
            native_key_resolvable: facts
                .native_key_resolvable
                .and_then(|probe| probe(None, Some(&id))),
        };
        let to = decide_legacy_pi(&legacy);
        entry.insert("type".into(), Value::String(to.id().into()));
        changes.push(ReconcileChange {
            path: format!("harnesses.instances.{id}.type"),
            from: LEGACY_PI_HARNESS_ID.into(),
            to: to.id().into(),
            reason: reason_for(&legacy, to).to_string(),
        });
    }

    ReconcileResult { toml, changes }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(none_routing: bool) -> LegacyPiFacts {
        LegacyPiFacts {
            routing_configured: !none_routing,
            ..Default::default()
        }
    }

    #[test]
    fn decision_table_matches_ts() {
        // routing configured, key resolvable -> native
        assert_eq!(
            decide_legacy_pi(&LegacyPiFacts {
                routing_configured: true,
                host_pi_installed: Some(true),
                native_key_resolvable: Some(true),
            }),
            PiEngine::Native
        );
        // routing configured, key NOWHERE, host pi present -> pi-host
        assert_eq!(
            decide_legacy_pi(&LegacyPiFacts {
                routing_configured: true,
                host_pi_installed: Some(true),
                native_key_resolvable: Some(false),
            }),
            PiEngine::Host
        );
        // routing configured, key NOWHERE, host pi unknown -> pi-host
        assert_eq!(
            decide_legacy_pi(&LegacyPiFacts {
                routing_configured: true,
                host_pi_installed: None,
                native_key_resolvable: Some(false),
            }),
            PiEngine::Host
        );
        // routing configured, key NOWHERE, host pi ABSENT -> native
        assert_eq!(
            decide_legacy_pi(&LegacyPiFacts {
                routing_configured: true,
                host_pi_installed: Some(false),
                native_key_resolvable: Some(false),
            }),
            PiEngine::Native
        );
        // routing configured, key UNKNOWN (read time) -> native
        assert_eq!(decide_legacy_pi(&facts(false)), PiEngine::Native);
        // no routing, host pi absent -> native
        assert_eq!(
            decide_legacy_pi(&LegacyPiFacts {
                routing_configured: false,
                host_pi_installed: Some(false),
                native_key_resolvable: None,
            }),
            PiEngine::Native
        );
        // no routing, host pi present -> pi-host
        assert_eq!(
            decide_legacy_pi(&LegacyPiFacts {
                routing_configured: false,
                host_pi_installed: Some(true),
                ..Default::default()
            }),
            PiEngine::Host
        );
        // no routing, host pi unknown (read time) -> pi-host
        assert_eq!(decide_legacy_pi(&facts(true)), PiEngine::Host);
    }

    #[test]
    fn engine_type_predicate_covers_legacy_and_current_only() {
        assert!(is_pi_engine_type("native"));
        assert!(is_pi_engine_type("pi-host"));
        assert!(is_pi_engine_type("pi"));
        assert!(!is_pi_engine_type("claude"));
        assert!(!is_pi_engine_type("codex"));
    }

    #[test]
    fn raw_routing_configured_accepts_snake_and_camel_and_respects_opt_out() {
        let t = |s: &str| -> Value { toml::from_str::<toml::Table>(s).unwrap().into() };
        assert!(!routing_is_configured_raw(None));
        assert!(!routing_is_configured_raw(Some(&t(""))));
        assert!(!routing_is_configured_raw(Some(&t("provider = '  '"))));
        assert!(routing_is_configured_raw(Some(&t(
            "provider = 'openrouter'"
        ))));
        assert!(routing_is_configured_raw(Some(&t("primary_model = 'm'"))));
        assert!(routing_is_configured_raw(Some(&t("image_model = 'm'"))));
        assert!(routing_is_configured_raw(Some(&t("coding_model = 'm'"))));
        assert!(routing_is_configured_raw(Some(&t("primaryModel = 'm'"))));
        assert!(routing_is_configured_raw(Some(&t("imageModel = 'm'"))));
        assert!(routing_is_configured_raw(Some(&t("codingModel = 'm'"))));
        // base_url alone is not routing (TS key list omits it).
        assert!(!routing_is_configured_raw(Some(&t(
            "base_url = 'https://x'"
        ))));
        // use_local_config / useLocalConfig opt out.
        assert!(!routing_is_configured_raw(Some(&t(
            "provider = 'x'\nuse_local_config = true"
        ))));
        assert!(!routing_is_configured_raw(Some(&t(
            "provider = 'x'\nuseLocalConfig = true"
        ))));
        // A non-string value never counts.
        assert!(!routing_is_configured_raw(Some(&t("provider = 7"))));
    }

    #[test]
    fn typed_routing_configured_agrees_with_the_raw_rule() {
        let r = PiRouting {
            provider: Some(" openrouter ".into()),
            ..Default::default()
        };
        assert!(routing_is_configured(Some(&r)));
        let opted_out = PiRouting {
            use_local_config: Some(true),
            ..r.clone()
        };
        assert!(!routing_is_configured(Some(&opted_out)));
        let only_base = PiRouting {
            base_url: Some("https://x".into()),
            ..Default::default()
        };
        assert!(!routing_is_configured(Some(&only_base)));
    }

    #[test]
    fn map_legacy_chain_is_unchanged_without_pi() {
        let chain = vec!["claude".to_string(), "codex".to_string()];
        assert_eq!(map_legacy_chain(&chain, &facts(false)), chain);
    }

    #[test]
    fn map_legacy_chain_rewrites_and_dedupes() {
        let chain = vec!["pi".to_string()];
        assert_eq!(
            map_legacy_chain(&chain, &facts(false)),
            vec!["native".to_string()]
        );
        assert_eq!(
            map_legacy_chain(&chain, &facts(true)),
            vec!["pi-host".to_string()]
        );
        // TS only drops an entry it MAPPED onto an existing id: a literal
        // "pi-host" after the mapped pi stays (it is not skipped).
        let dup = vec!["pi".to_string(), "pi-host".to_string()];
        assert_eq!(
            map_legacy_chain(&dup, &facts(true)),
            vec!["pi-host".to_string(), "pi-host".to_string()]
        );
        // ["pi-host","pi"] keeps one pi-host too.
        let dup2 = vec!["pi-host".to_string(), "pi".to_string()];
        assert_eq!(
            map_legacy_chain(&dup2, &facts(true)),
            vec!["pi-host".to_string()]
        );
        // A real duplicate stays a duplicate (only the mapped pi collapses).
        let dup3 = vec!["claude".to_string(), "claude".to_string(), "pi".to_string()];
        assert_eq!(
            map_legacy_chain(&dup3, &facts(false)),
            vec![
                "claude".to_string(),
                "claude".to_string(),
                "native".to_string()
            ]
        );
    }

    fn parse(s: &str) -> toml::Table {
        toml::from_str(s).unwrap()
    }

    #[test]
    fn reconcile_maps_top_level_chain_personas_and_instances() {
        let doc = parse(
            r#"
[harnesses]
chain = ["claude", "pi"]

[harnesses.personas.lena]
chain = ["pi"]

[harnesses.personas.omar]
chain = ["codex"]

[harnesses.instances.old]
type = "pi"
routing = { provider = "openrouter" }

[harnesses.instances.bare]
type = "pi"

[harnesses.instances.other]
type = "claude"
"#,
        );
        let routing_configured = |persona: Option<&str>| -> bool {
            match persona {
                None => true,          // host has routing -> native
                Some("lena") => false, // no routing; host pi unknown -> pi-host
                _ => false,
            }
        };
        let native_key = |persona: Option<&str>, inst: Option<&str>| -> Option<bool> {
            match (persona, inst) {
                (None, None) => Some(true),
                // "bare" instance: no routing and a key exists (irrelevant)
                (None, Some("bare")) => Some(true),
                _ => None,
            }
        };
        let facts = ReconcileFacts {
            routing_configured: &routing_configured,
            host_pi_installed: None,
            native_key_resolvable: Some(&native_key),
        };
        let original = doc.clone();
        let out = reconcile_harness_toml(&doc, &facts);
        // Input never mutated.
        assert_eq!(doc, original);

        let h = out.toml.get("harnesses").unwrap().as_table().unwrap();
        assert_eq!(
            h.get("chain").unwrap().as_array().unwrap(),
            &vec![
                Value::String("claude".into()),
                Value::String("native".into())
            ]
        );
        let personas = h.get("personas").unwrap().as_table().unwrap();
        assert_eq!(
            personas
                .get("lena")
                .unwrap()
                .get("chain")
                .unwrap()
                .as_array()
                .unwrap(),
            &vec![Value::String("pi-host".into())]
        );
        // A persona without a legacy pi is untouched and unreported.
        assert_eq!(
            personas
                .get("omar")
                .unwrap()
                .get("chain")
                .unwrap()
                .as_array()
                .unwrap(),
            &vec![Value::String("codex".into())]
        );
        let instances = h.get("instances").unwrap().as_table().unwrap();
        // Routing-configured instance -> native; routing-less + unknown pi -> pi-host.
        assert_eq!(
            instances.get("old").unwrap().get("type").unwrap().as_str(),
            Some("native")
        );
        assert_eq!(
            instances.get("bare").unwrap().get("type").unwrap().as_str(),
            Some("pi-host")
        );
        assert_eq!(
            instances
                .get("other")
                .unwrap()
                .get("type")
                .unwrap()
                .as_str(),
            Some("claude")
        );

        let paths: Vec<&str> = out.changes.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "harnesses.chain",
                "harnesses.personas.lena.chain",
                "harnesses.instances.bare.type",
                "harnesses.instances.old.type",
            ]
        );
        assert_eq!(out.changes[0].from, r#"["claude","pi"]"#);
        assert_eq!(out.changes[0].to, r#"["claude","native"]"#);
        assert_eq!(out.changes[1].from, r#"["pi"]"#);
        assert_eq!(out.changes[1].to, r#"["pi-host"]"#);
        assert_eq!(out.changes[2].from, "pi");
        assert_eq!(out.changes[2].to, "pi-host");
        assert_eq!(out.changes[3].from, "pi");
        assert_eq!(out.changes[3].to, "native");
    }

    #[test]
    fn reason_strings_match_ts() {
        let chain = parse("[harnesses]\nchain = [\"pi\"]\n");
        let all_native = |_: Option<&str>| true;
        let no_key = |_: Option<&str>, _: Option<&str>| Some(false);
        let doc = chain.clone();

        // routing configured, key resolvable -> native reason
        let facts = ReconcileFacts {
            routing_configured: &all_native,
            host_pi_installed: None,
            native_key_resolvable: None,
        };
        let out = reconcile_harness_toml(&doc, &facts);
        assert_eq!(
            out.changes[0].reason,
            "phantombot provider/model routing is configured — runs on the embedded pi engine"
        );

        // routing configured, key NOWHERE, host pi present -> pi-host reason
        let facts = ReconcileFacts {
            routing_configured: &all_native,
            host_pi_installed: Some(true),
            native_key_resolvable: Some(&no_key),
        };
        let out = reconcile_harness_toml(&doc, &facts);
        assert_eq!(
            out.changes[0].reason,
            "routing is configured but no provider key was found anywhere — kept on the host's own pi rather than switch to a native brain that cannot authenticate"
        );

        // no routing, host pi present -> pi-host reason
        let none = |_: Option<&str>| false;
        let facts = ReconcileFacts {
            routing_configured: &none,
            host_pi_installed: Some(true),
            native_key_resolvable: None,
        };
        let out = reconcile_harness_toml(&doc, &facts);
        assert_eq!(
            out.changes[0].reason,
            "no phantombot routing — runs the host's own pi configuration"
        );

        // no routing, host pi ABSENT -> native repair reason
        let facts = ReconcileFacts {
            routing_configured: &none,
            host_pi_installed: Some(false),
            native_key_resolvable: None,
        };
        let out = reconcile_harness_toml(&doc, &facts);
        assert_eq!(
            out.changes[0].reason,
            "no host pi installed and no routing — repaired to the embedded pi engine"
        );
    }

    #[test]
    fn second_pass_finds_nothing() {
        let doc = parse("[harnesses]\nchain = [\"pi\"]\n");
        let routing = |_: Option<&str>| false;
        let facts = ReconcileFacts {
            routing_configured: &routing,
            host_pi_installed: Some(false),
            native_key_resolvable: None,
        };
        let first = reconcile_harness_toml(&doc, &facts);
        assert_eq!(first.changes.len(), 1);
        let second = reconcile_harness_toml(&first.toml, &facts);
        assert!(second.changes.is_empty());
        assert_eq!(second.toml, first.toml);
    }

    #[test]
    fn no_harnesses_table_is_a_no_op() {
        let doc = parse("model = 'x'\n");
        let facts = ReconcileFacts::default();
        let out = reconcile_harness_toml(&doc, &facts);
        assert!(out.changes.is_empty());
        assert_eq!(out.toml, doc);

        // A claude/codex-only config is normal and reports nothing.
        let doc = parse("[harnesses]\nchain = [\"claude\", \"codex\"]\n");
        let out = reconcile_harness_toml(&doc, &facts);
        assert!(out.changes.is_empty());
        assert_eq!(out.toml, doc);
    }

    #[test]
    fn rk_instances_and_personas_non_table_entries_are_ignored() {
        let doc = parse(
            r#"
[harnesses]
chain = ["pi"]

[harnesses.personas]
weird = 7

[harnesses.instances]
notanobject = 5
"#,
        );
        let routing = |_: Option<&str>| true;
        let facts = ReconcileFacts {
            routing_configured: &routing,
            host_pi_installed: None,
            native_key_resolvable: None,
        };
        let out = reconcile_harness_toml(&doc, &facts);
        assert_eq!(out.changes.len(), 1);
        assert_eq!(out.changes[0].path, "harnesses.chain");
    }
}

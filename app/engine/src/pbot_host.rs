//! The host for the `pbot_*` tool catalog — `src/pbot/host.ts`.
//!
//! Builds the ToolCatalog for the process that hosts the `pbot_*` tools — the
//! `phantombot mcp proxy` child of claude/codex, or the `phantombot __native`
//! engine. Context comes from the env the harness gave that child
//! (`PHANTOMBOT_PERSONA` / `PHANTOMBOT_CONVERSATION` / `PHANTOMBOT_TRUSTED`);
//! the persona's registered MCP servers are opened lazily, on the first
//! upstream search/describe/call.
//!
//! TypeScript imports `loadConfig`, `resolvePersona`, `personaDir`, `McpHub`,
//! `loadRegistry`, `openPersonaVault`, `ToolCatalog` and `pbotContextFromEnv`.
//! In Rust `config::load` is still the R1 stub and the hub, catalog, vault-open
//! and `pbot_tools` ports are separate R6 PRs, so those arrive as seams:
//!   - [`HostVault`] / [`HostHub`] — the `close` half of `Vault` / `McpHub`.
//!   - the `load_config` / `open_vault` / `make_hub` arguments of
//!     [`open_persona_hub`] — the loader half.
//!   - [`HostCatalogOptions`] — what `buildHostCatalog` hands to
//!     `new ToolCatalog({ ctx, hub })`.
//!
//! Ported exactly: `pbotContextFromEnv` (ECMAScript trim, empty → absent, the
//! env carried whole), `resolvePersona` (explicit → `PHANTOMBOT_PERSONA` →
//! `config.defaultPersona`, JS truthiness), `personaDir`, the empty-registry
//! short-circuit (the vault is never opened for a persona with no servers),
//! `OwningHub.close` (hub connections first, then the borrowed vault with its
//! error swallowed), the truthy explicit-persona override in
//! `buildHostCatalog`, and the LAZY hub factory (the opener runs on the
//! catalog's first upstream call, never at build, and is consumed once).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::js;
use crate::mcp_registry::{load_registry, McpRegistry};

/// Env key carrying the turn's persona.
pub const ENV_PERSONA: &str = "PHANTOMBOT_PERSONA";
/// Env key carrying the turn's conversation.
pub const ENV_CONVERSATION: &str = "PHANTOMBOT_CONVERSATION";

/// The turn context the catalog serves (`PbotContext` in `pbot/tools.ts`).
#[derive(Clone, Debug, PartialEq)]
pub struct HostContext {
    pub persona: Option<String>,
    pub conversation: Option<String>,
    /// The env the turn's child runs with (persona, conversation, tier).
    pub env: BTreeMap<String, String>,
}

/// `pbotContextFromEnv(env)`: persona and conversation trimmed with ECMAScript
/// white space, an empty value dropped to `None`; the env is carried whole.
pub fn context_from_env(env: &BTreeMap<String, String>) -> HostContext {
    let field = |key: &str| {
        env.get(key)
            .map(|v| js::trim(v).to_string())
            .filter(|v| !v.is_empty())
    };
    HostContext {
        persona: field(ENV_PERSONA),
        conversation: field(ENV_CONVERSATION),
        env: env.clone(),
    }
}

/// `resolvePersona(explicit, config)`: `explicit || PHANTOMBOT_PERSONA ||
/// config.defaultPersona`. Like TS, the env value is used as-is (not trimmed)
/// and an empty string is falsy at every step.
pub fn resolve_persona(
    explicit: Option<&str>,
    config: &Config,
    env: &BTreeMap<String, String>,
) -> String {
    if let Some(p) = explicit.filter(|p| !p.is_empty()) {
        return p.to_string();
    }
    if let Some(p) = env.get(ENV_PERSONA).filter(|p| !p.is_empty()) {
        return p.clone();
    }
    config.default_persona.clone()
}

/// `personaDir(config, name)` = `join(config.personasDir, name)`.
pub fn persona_dir(config: &Config, name: &str) -> PathBuf {
    config.personas_dir.join(name)
}

/// The `Vault.close()` slice `OwningHub` borrows: idempotent, and a failure
/// at close must not escape (TS catches and ignores it).
pub trait HostVault {
    fn close(&mut self) -> Result<(), String>;
}

/// The `McpHub.close()` slice `OwningHub` delegates to: every open connection
/// is closed best effort.
pub trait HostHub {
    fn close(&mut self);
}

/// `OwningHub`: an `McpHub` that also closes the vault it borrowed.
pub struct OwningHub<H, V> {
    hub: H,
    owned_vault: V,
}

impl<H: HostHub, V: HostVault> OwningHub<H, V> {
    pub fn new(hub: H, owned_vault: V) -> Self {
        Self { hub, owned_vault }
    }

    pub fn hub(&self) -> &H {
        &self.hub
    }

    pub fn hub_mut(&mut self) -> &mut H {
        &mut self.hub
    }

    /// `await super.close(); try { ownedVault.close() } catch {}`: the hub's
    /// connections close first, then the borrowed vault; a vault error is
    /// swallowed and never escapes.
    pub fn close(&mut self) {
        self.hub.close();
        let _ = self.owned_vault.close();
    }
}

/// `openPersonaHub(persona)`: resolve the persona's dir, read its registry,
/// and return `None` when it declares no MCP servers (the vault is then never
/// opened). Otherwise open the vault for that dir and wrap the hub built from
/// the registry with it.
///
/// `load_config` stands in for `loadConfig()` (no persona argument, like TS);
/// `open_vault` for `openPersonaVault(dir)`; `make_hub` for
/// `new OwningHub(registry, vault)`.
pub fn open_persona_hub<H, V>(
    persona: Option<&str>,
    env: &BTreeMap<String, String>,
    load_config: impl FnOnce() -> Result<Config, String>,
    open_vault: impl FnOnce(&Path) -> Result<V, String>,
    make_hub: impl FnOnce(McpRegistry, &V) -> H,
) -> Result<Option<OwningHub<H, V>>, String>
where
    H: HostHub,
    V: HostVault,
{
    let config = load_config()?;
    let dir = persona_dir(&config, &resolve_persona(persona, &config, env));
    let registry = load_registry(&dir)?;
    if registry.mcp_servers.is_empty() {
        return Ok(None);
    }
    let vault = open_vault(&dir)?;
    let hub = make_hub(registry, &vault);
    Ok(Some(OwningHub::new(hub, vault)))
}

/// The catalog options `buildHostCatalog` builds: the turn context plus the
/// lazy hub opener `() => openPersonaHub(ctx.persona)`.
///
/// The catalog hands these to its constructor (`ToolCatalog::new`): `ctx` is
/// the context every tool call runs for, and `open_hub` is invoked ONCE on the
/// first upstream search/describe/call — a turn that never reaches for an
/// upstream server pays nothing.
pub struct HostCatalogOptions<H, F> {
    ctx: HostContext,
    open_hub: Option<F>,
    _hub: std::marker::PhantomData<fn() -> H>,
}

impl<H, F> HostCatalogOptions<H, F>
where
    F: FnOnce(Option<&str>) -> Option<H>,
{
    /// The context the catalog serves (`opts.ctx`).
    pub fn ctx(&self) -> &HostContext {
        &self.ctx
    }

    pub fn ctx_mut(&mut self) -> &mut HostContext {
        &mut self.ctx
    }

    /// The lazy hub open: returns the hub on the first call, `None` on every
    /// later call (TS caches the promise). `None` also means the persona has
    /// no upstream servers. Called with `ctx.persona`, like TS's
    /// `() => openPersonaHub(ctx.persona)`.
    pub fn open_hub(&mut self) -> Option<H> {
        let persona = self.ctx.persona.clone();
        self.open_hub.take().and_then(|f| f(persona.as_deref()))
    }
}

/// `buildHostCatalog(env, explicitPersona)`: build the context from `env`,
/// let a truthy explicit persona override `ctx.persona`, and wrap the lazy
/// opener for `ctx.persona`.
///
/// `open_hub` is this port's `openPersonaHub` (injected so the wiring is
/// testable without a live vault or config).
pub fn build_host_catalog<H, F>(
    env: &BTreeMap<String, String>,
    explicit_persona: Option<&str>,
    open_hub: F,
) -> HostCatalogOptions<H, F>
where
    H: HostHub,
    F: FnOnce(Option<&str>) -> Option<H>,
{
    let mut ctx = context_from_env(env);
    if let Some(p) = explicit_persona.filter(|p| !p.is_empty()) {
        ctx.persona = Some(p.to_string());
    }
    HostCatalogOptions {
        ctx,
        open_hub: Some(open_hub),
        _hub: std::marker::PhantomData,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn config(default_persona: &str, personas_dir: &str) -> Config {
        Config {
            default_persona: default_persona.into(),
            autostart_personas: None,
            autostart_modes: None,
            persona_layer: None,
            harness_idle_timeout_ms: 1,
            harness_hard_timeout_ms: 1,
            harness_soft_timeout_ms: None,
            harness_nudge_cap: None,
            harness_tool_timeout_ms: None,
            harness_thinking_timeout_ms: None,
            harness_startup_timeout_ms: 1,
            personas_dir: PathBuf::from(personas_dir),
            memory_db_path: PathBuf::from("/m.sqlite"),
            config_path: PathBuf::from("/c.toml"),
            harnesses: crate::config::Harnesses {
                chain: Vec::new(),
                personas: None,
                own_bins: None,
                instances: None,
                claude: crate::config::ClaudeHarness {
                    bin: "/bin/claude".into(),
                    model: "m".into(),
                    fallback_model: "f".into(),
                },
                pi: crate::config::PiHarness::default(),
                codex: None,
            },
            channels: serde_json::json!({}),
            telegram_streaming: None,
            prompt_cache: None,
            tick: None,
            chattiness: None,
            update_channel: None,
            vault_agent_env: None,
            embeddings: serde_json::json!({}),
            retrieval: None,
            durable_facts: None,
            voice: serde_json::json!({}),
            jev: None,
            p2p: None,
        }
    }

    #[derive(Default)]
    struct Events(RefCell<Vec<String>>);
    impl Events {
        fn push(&self, s: &str) {
            self.0.borrow_mut().push(s.to_string());
        }
        fn list(&self) -> Vec<String> {
            self.0.borrow().clone()
        }
    }

    struct FakeVault {
        events: std::rc::Rc<Events>,
        fail_close: bool,
    }
    impl HostVault for FakeVault {
        fn close(&mut self) -> Result<(), String> {
            self.events.push("vault.close");
            if self.fail_close {
                Err("vault busy".into())
            } else {
                Ok(())
            }
        }
    }

    struct FakeHub {
        events: std::rc::Rc<Events>,
    }
    impl HostHub for FakeHub {
        fn close(&mut self) {
            self.events.push("hub.close");
        }
    }

    fn write_registry(dir: &Path, body: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("mcp.json"), body).unwrap();
    }

    #[test]
    fn context_from_env_trims_and_drops_empties() {
        let ctx = context_from_env(&env(&[
            ("PHANTOMBOT_PERSONA", "  omar\u{FEFF} "),
            ("PHANTOMBOT_CONVERSATION", "   "),
            ("PHANTOMBOT_TRUSTED", "1"),
        ]));
        assert_eq!(ctx.persona.as_deref(), Some("omar"));
        assert_eq!(ctx.conversation, None);
        // The env travels whole, including the non-context keys.
        assert_eq!(
            ctx.env.get("PHANTOMBOT_TRUSTED").map(String::as_str),
            Some("1")
        );
    }

    #[test]
    fn context_from_env_absent_keys_are_none() {
        let ctx = context_from_env(&BTreeMap::new());
        assert_eq!(ctx.persona, None);
        assert_eq!(ctx.conversation, None);
        assert!(ctx.env.is_empty());
    }

    #[test]
    fn resolve_persona_prefers_explicit_then_env_then_default() {
        let cfg = config("defaultp", "/p");
        assert_eq!(
            resolve_persona(
                Some("explicit"),
                &cfg,
                &env(&[("PHANTOMBOT_PERSONA", "envp")])
            ),
            "explicit"
        );
        assert_eq!(
            resolve_persona(None, &cfg, &env(&[("PHANTOMBOT_PERSONA", "envp")])),
            "envp"
        );
        assert_eq!(resolve_persona(None, &cfg, &BTreeMap::new()), "defaultp");
        // JS truthiness: an empty explicit or env value falls through.
        assert_eq!(
            resolve_persona(Some(""), &cfg, &env(&[("PHANTOMBOT_PERSONA", "envp")])),
            "envp"
        );
        assert_eq!(
            resolve_persona(None, &cfg, &env(&[("PHANTOMBOT_PERSONA", "")])),
            "defaultp"
        );
        // The env persona is not trimmed by resolvePersona (only the context
        // is), matching TS.
        assert_eq!(
            resolve_persona(None, &cfg, &env(&[("PHANTOMBOT_PERSONA", " envp ")])),
            " envp "
        );
    }

    #[test]
    fn persona_dir_joins_personas_dir() {
        let cfg = config("omar", "/home/x/.config/phantombot/personas");
        assert_eq!(
            persona_dir(&cfg, "kai"),
            PathBuf::from("/home/x/.config/phantombot/personas/kai")
        );
    }

    #[test]
    fn open_persona_hub_skips_the_vault_when_the_registry_is_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let personas = tmp.path().join("personas");
        write_registry(&personas.join("omar"), r#"{"mcpServers":{}}"#);
        let cfg = config("omar", personas.to_str().unwrap());
        let vault_opened = Cell::new(false);
        let hub = open_persona_hub::<FakeHub, FakeVault>(
            None,
            &env(&[]),
            || Ok(cfg),
            |_dir| {
                vault_opened.set(true);
                Err("must not be called".into())
            },
            |_reg, _v| panic!("hub must not be built"),
        )
        .unwrap();
        assert!(hub.is_none());
        assert!(!vault_opened.get());
    }

    #[test]
    fn open_persona_hub_opens_the_vault_for_the_resolved_persona_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let personas = tmp.path().join("personas");
        write_registry(
            &personas.join("kai"),
            r#"{"mcpServers":{"odoo":{"transport":"stdio","command":"odoo-mcp"}}}"#,
        );
        let cfg = config("omar", personas.to_str().unwrap());
        let events = std::rc::Rc::new(Events::default());
        let seen_dir = RefCell::new(PathBuf::new());
        let mut hub = open_persona_hub(
            None,
            &env(&[("PHANTOMBOT_PERSONA", "kai")]),
            || Ok(cfg),
            |dir| {
                *seen_dir.borrow_mut() = dir.to_path_buf();
                Ok(FakeVault {
                    events: events.clone(),
                    fail_close: false,
                })
            },
            |registry, _v| {
                assert_eq!(
                    registry.mcp_servers.keys().cloned().collect::<Vec<_>>(),
                    vec!["odoo".to_string()]
                );
                FakeHub {
                    events: events.clone(),
                }
            },
        )
        .unwrap()
        .expect("hub");
        assert_eq!(*seen_dir.borrow(), personas.join("kai"));
        hub.close();
        assert_eq!(events.list(), vec!["hub.close", "vault.close"]);
    }

    #[test]
    fn open_persona_hub_propagates_config_and_registry_errors() {
        let err = open_persona_hub::<FakeHub, FakeVault>(
            None,
            &env(&[]),
            || Err("no config".into()),
            |_dir| Err("must not open".into()),
            |_r, _v| panic!("no hub"),
        )
        .err()
        .expect("config error");
        assert_eq!(err, "no config");

        let tmp = tempfile::tempdir().unwrap();
        let personas = tmp.path().join("personas");
        write_registry(&personas.join("omar"), "{not json");
        let cfg = config("omar", personas.to_str().unwrap());
        let err = open_persona_hub::<FakeHub, FakeVault>(
            None,
            &env(&[]),
            || Ok(cfg),
            |_dir| Err("must not open".into()),
            |_r, _v| panic!("no hub"),
        )
        .err()
        .expect("registry error");
        assert!(err.contains("not valid JSON"), "{err}");
    }

    #[test]
    fn owning_hub_closes_the_hub_then_the_vault_and_swallows_a_vault_error() {
        let events = std::rc::Rc::new(Events::default());
        let mut hub = OwningHub::new(
            FakeHub {
                events: events.clone(),
            },
            FakeVault {
                events: events.clone(),
                fail_close: true,
            },
        );
        hub.close(); // must not panic
        assert_eq!(events.list(), vec!["hub.close", "vault.close"]);
    }

    #[test]
    fn build_host_catalog_uses_the_env_persona_and_opens_the_hub_lazily() {
        let calls = RefCell::new(Vec::new());
        let mut opts =
            build_host_catalog(&env(&[("PHANTOMBOT_PERSONA", " omar ")]), None, |persona| {
                calls.borrow_mut().push(persona.map(str::to_string));
                Some(FakeHub {
                    events: std::rc::Rc::new(Events::default()),
                })
            });
        assert_eq!(opts.ctx().persona.as_deref(), Some("omar"));
        assert!(calls.borrow().is_empty(), "opener must be lazy");
        assert!(opts.open_hub().is_some());
        assert_eq!(*calls.borrow(), vec![Some("omar".to_string())]);
        // Consumed once, like TS's cached hubPromise.
        assert!(opts.open_hub().is_none());
        assert_eq!(calls.borrow().len(), 1);
    }

    #[test]
    fn build_host_catalog_explicit_persona_overrides_the_env() {
        let calls = RefCell::new(Vec::new());
        let mut opts = build_host_catalog(
            &env(&[("PHANTOMBOT_PERSONA", "omar")]),
            Some("kai"),
            |persona| {
                calls.borrow_mut().push(persona.map(str::to_string));
                Some(FakeHub {
                    events: std::rc::Rc::new(Events::default()),
                })
            },
        );
        assert_eq!(opts.ctx().persona.as_deref(), Some("kai"));
        assert!(opts.open_hub().is_some());
        assert_eq!(*calls.borrow(), vec![Some("kai".to_string())]);
    }

    #[test]
    fn build_host_catalog_ignores_an_empty_explicit_persona() {
        let calls = RefCell::new(Vec::new());
        let mut opts = build_host_catalog::<FakeHub, _>(&env(&[]), Some(""), |persona| {
            calls.borrow_mut().push(persona.map(str::to_string));
            None
        });
        assert_eq!(opts.ctx().persona, None);
        assert!(opts.open_hub().is_none());
        assert_eq!(*calls.borrow(), vec![None]);
    }
}

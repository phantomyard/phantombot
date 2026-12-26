//! `lib/modelCommand.ts` (#313): the `/model` slash command — parsing, write
//! planning, and persistence.
//!
//! The channel dispatcher owns Telegram-shaped concerns (usage text, replies,
//! restart); this module owns everything unit-testable:
//!   - `parse_model_request`: arg string → structured request
//!   - `apply_model_request`: persist a set/clear to config.toml and sync the
//!     in-memory Config, mirroring the /chattiness and wizard write patterns
//!   - `format_model_show`: the bare-`/model` reply body per harness
//!
//! ONE STORE (#452): config.toml. The old `~/.env` mirror is gone — nothing
//! reads that file at runtime any more, so a second copy could only drift.
//! Model config still resolves env-over-TOML at startup (config.ts), so a
//! SHELL-EXPORTED PHANTOMBOT_*_MODEL still wins for the process it launched;
//! the in-memory `process.env` sync below keeps the running process consistent
//! with the TOML it just wrote rather than with a stale ambient value.
//!
//! WHERE IT WRITES: `[harnesses]` is persona-scoped (phantombot#441), so a
//! /model typed at one persona must land in THAT persona's config.toml —
//! never in the host file, which every other persona inherits under the
//! per-key merge. The target comes from the same `resolve_harness_write_target`
//! the wizard uses, so the two writers cannot drift.

use std::collections::BTreeMap;

use toml::Value;

use crate::config::harness_reconcile::pi_engine_for;
use crate::config::persona_config::{
    get_in_mut, resolve_harness_write_target, set_in, suffix_env_keys, update_config_toml,
    HarnessWriteHost, HarnessWriteTarget, PersonaWriteScope,
};
use crate::config::pi_routing::{
    ENV_CODING_MODEL, ENV_IMAGE_MODEL, ENV_PRIMARY_MODEL, ROUTING_LOCAL_CONFIG_KEY,
};
use crate::config::{Config, PiRouting};
use crate::turn::harness::HarnessModelInfo;

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelRole {
    Primary,
    Coding,
    Image,
}

impl ModelRole {
    pub fn as_str(self) -> &'static str {
        match self {
            ModelRole::Primary => "primary",
            ModelRole::Coding => "coding",
            ModelRole::Image => "image",
        }
    }

    fn parse(head: &str) -> Option<Self> {
        match head {
            "primary" => Some(ModelRole::Primary),
            "coding" => Some(ModelRole::Coding),
            "image" => Some(ModelRole::Image),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelRequest {
    Show,
    List { filter: Option<String> },
    Set { role: ModelRole, slug: String },
    Clear,
    Usage,
}

/// The narrowed write request `applyModelRequest` accepts
/// (`ModelRequest & { kind: "set" | "clear" }` in TypeScript).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelWrite {
    Set { role: ModelRole, slug: String },
    Clear,
}

impl ModelRequest {
    pub fn as_write(&self) -> Option<ModelWrite> {
        match self {
            ModelRequest::Set { role, slug } => Some(ModelWrite::Set {
                role: *role,
                slug: slug.clone(),
            }),
            ModelRequest::Clear => Some(ModelWrite::Clear),
            _ => None,
        }
    }
}

/// JS `\s` (ECMAScript whitespace: every Unicode space except U+0085, plus
/// U+FEFF), matching `js::trim`.
fn is_js_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{FEFF}'
}

/// `arg.split(/\s+/).filter((t) => t.length > 0)`.
fn split_tokens(arg: &str) -> Vec<&str> {
    arg.split(is_js_space).filter(|t| !t.is_empty()).collect()
}

/// Parse the text after `/model` into a structured request.
///
///   ""                  → show
///   "list [filter]"     → list
///   "clear"             → clear (codex only)
///   "primary <slug>"    → set primary (explicit alias of the bare form)
///   "coding <slug>"     → set coding (pi only)
///   "image <slug>"      → set image (pi only)
///   "<slug>"            → set primary
///   anything else       → usage
///
/// Roles and "list"/"clear" are case-insensitive; the slug is preserved
/// verbatim because model ids are case-sensitive on some providers.
pub fn parse_model_request(arg: &str) -> ModelRequest {
    let tokens = split_tokens(arg);
    let Some((first, rest)) = tokens.split_first() else {
        return ModelRequest::Show;
    };

    let head = first.to_lowercase();
    if head == "list" {
        let joined = rest.join(" ");
        let filter = crate::js::trim(&joined);
        return ModelRequest::List {
            filter: (!filter.is_empty()).then(|| filter.to_string()),
        };
    }
    if head == "clear" {
        return if tokens.len() == 1 {
            ModelRequest::Clear
        } else {
            ModelRequest::Usage
        };
    }
    if let Some(role) = ModelRole::parse(&head) {
        if tokens.len() == 2 {
            return ModelRequest::Set {
                role,
                slug: rest[0].to_string(),
            };
        }
        return ModelRequest::Usage;
    }
    if tokens.len() == 1 {
        return ModelRequest::Set {
            role: ModelRole::Primary,
            slug: first.to_string(),
        };
    }
    ModelRequest::Usage
}

// ---------------------------------------------------------------------------
// Show formatting
// ---------------------------------------------------------------------------

/// Bare-`/model` reply body: what the primary harness is currently running.
pub fn format_model_show(harness_id: &str, info: Option<&HarnessModelInfo>) -> String {
    let Some(info) = info else {
        return format!("{harness_id}: model info unavailable (harness doesn't report it)");
    };
    if harness_id == "pi" || harness_id == "native" || harness_id.starts_with("pi-") {
        let mut lines = vec![format!("{harness_id} primary: {}", info.model)];
        if let Some(provider) = info.provider.as_deref().filter(|s| !s.is_empty()) {
            lines.push(format!("provider:   {provider}"));
        }
        lines.push(format!(
            "coding:     {}",
            info.coding_model.as_deref().unwrap_or("(same as primary)")
        ));
        lines.push(format!(
            "image:      {}",
            info.image_model.as_deref().unwrap_or("(none)")
        ));
        return lines.join("\n");
    }
    match harness_id {
        "claude" => {
            let mut out = format!("claude model: {}", info.model);
            if let Some(fallback) = info.fallback_model.as_deref().filter(|s| !s.is_empty()) {
                out.push_str(&format!("\nfallback:     {fallback}"));
            }
            out
        }
        _ => format!("{harness_id} model: {}", info.model),
    }
}

// ---------------------------------------------------------------------------
// Writes
// ---------------------------------------------------------------------------

/// Claude models are set by alias, validated against a small allowlist to
/// catch typos — a bad --model value fails every turn at runtime, which is a
/// much worse place to discover "opys". Keep in sync with the aliases the
/// claude CLI accepts.
pub const CLAUDE_MODEL_ALIASES: [&str; 3] = ["opus", "sonnet", "haiku"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelApplyResult {
    Ok { summary: String },
    Err { error: String },
}

fn ok(summary: impl Into<String>) -> ModelApplyResult {
    ModelApplyResult::Ok {
        summary: summary.into(),
    }
}

fn err(error: impl Into<String>) -> ModelApplyResult {
    ModelApplyResult::Err {
        error: error.into(),
    }
}

/// Which `[harnesses.pi.routing]` field a role writes (never `use_local_config`).
#[derive(Clone, Copy)]
enum RoutingField {
    Primary,
    Coding,
    Image,
}

impl RoutingField {
    fn set(self, routing: &mut PiRouting, slug: &str) {
        match self {
            RoutingField::Primary => routing.primary_model = Some(slug.to_string()),
            RoutingField::Coding => routing.coding_model = Some(slug.to_string()),
            RoutingField::Image => routing.image_model = Some(slug.to_string()),
        }
    }
}

/// `PI_ROLE_WRITES`: the TOML key, env var and routing field per role.
fn pi_role_write(role: ModelRole) -> (&'static str, &'static str, RoutingField) {
    match role {
        ModelRole::Primary => ("primary_model", ENV_PRIMARY_MODEL, RoutingField::Primary),
        ModelRole::Coding => ("coding_model", ENV_CODING_MODEL, RoutingField::Coding),
        ModelRole::Image => ("image_model", ENV_IMAGE_MODEL, RoutingField::Image),
    }
}

/// Persist a set/clear to config.toml (the only store since #452) and sync the
/// in-memory Config + process.env so the running process agrees with disk until
/// the restart lands.
///
/// Returns a refusal (Err) for requests the harness can't honor:
/// coding/image roles on non-Pi harnesses, clear on pi/claude (both need a
/// model to function — use set instead), and non-allowlisted Claude aliases.
pub fn apply_model_request(
    req: &ModelWrite,
    harness_id: &str,
    config: &mut Config,
    persona: Option<&str>,
) -> ModelApplyResult {
    let target = {
        let host = HarnessWriteHost {
            config_path: &config.config_path,
            personas_dir: &config.personas_dir,
            default_persona: &config.default_persona,
        };
        resolve_harness_write_target(&host, persona)
    };
    let target = match target {
        Ok(t) => t,
        Err(e) => return err(e.to_string()),
    };
    match pi_engine_for(&config.harnesses, harness_id) {
        Some(crate::config::harness_reconcile::PiEngine::Host) => {
            return err(
                "pi-host uses this host's own pi configuration — change its model in pi \
                 itself, or switch the brain to native to manage models here",
            );
        }
        Some(crate::config::harness_reconcile::PiEngine::Native) => {
            let instance_id = config
                .harnesses
                .instances
                .as_ref()
                .is_some_and(|m| m.contains_key(harness_id))
                .then_some(harness_id);
            return apply_pi(req, config, &target, instance_id);
        }
        None => {}
    }
    match harness_id {
        "claude" => apply_claude(req, config, &target),
        "codex" => apply_simple(req, config, &target, "codex", "PHANTOMBOT_CODEX_MODEL"),
        _ => err(format!(
            "/model isn't supported for the '{harness_id}' harness"
        )),
    }
}

fn apply_pi(
    req: &ModelWrite,
    config: &mut Config,
    target: &HarnessWriteTarget,
    instance_id: Option<&str>,
) -> ModelApplyResult {
    let (role, slug) = match req {
        ModelWrite::Clear => {
            return err(
                "pi has no default to clear to — routing needs an explicit primary. \
                 use /model <slug> to switch, or `phantombot harness` to re-run the routing wizard",
            );
        }
        ModelWrite::Set { role, slug } => (*role, slug.as_str()),
    };
    let (toml_key, env_var, routing_field) = pi_role_write(role);
    let base: Vec<&str> = match instance_id {
        Some(id) => vec!["harnesses", "instances", id, "routing"],
        None => vec!["harnesses", "pi", "routing"],
    };
    let write = update_config_toml(&target.path, |toml| {
        if let Some(id) = instance_id {
            set_in(
                toml,
                &["harnesses", "instances", id, "type"],
                Value::String("native".into()),
            );
        }
        let mut path = base.clone();
        path.push(toml_key);
        set_in(toml, &path, Value::String(slug.to_string()));
        // Naming a model REVOKES a previous "use Pi's own config" opt-out,
        // exactly as the wizard's configure path does — otherwise the
        // tombstone would keep short-circuiting resolveRouting and this write
        // would be inert.
        if let Some(Value::Table(routing_toml)) = get_in_mut(toml, &base) {
            routing_toml.remove(ROUTING_LOCAL_CONFIG_KEY);
        }
    });
    if let Err(e) = write {
        return err(e.to_string());
    }
    // In-memory sync — config.ts resolves env-over-TOML at startup, so an
    // ambient env var (a shell export) would otherwise outrank the TOML we
    // just wrote for the rest of this process's life. config.toml is the only
    // STORE since #452; this keeps the live process consistent with it.
    if instance_id.is_none() {
        let env_writes = suffix_env_keys(
            &BTreeMap::from([(env_var.to_string(), slug.to_string())]),
            target.env_suffix.as_deref(),
        );
        for (k, v) in env_writes {
            std::env::set_var(k, v);
        }
    }
    let routing = match instance_id {
        Some(id) => config
            .harnesses
            .instances
            .as_mut()
            .and_then(|m| m.get_mut(id))
            .map(|inst| inst.routing.get_or_insert_with(PiRouting::default)),
        None => Some(
            config
                .harnesses
                .pi
                .routing
                .get_or_insert_with(PiRouting::default),
        ),
    };
    if let Some(routing) = routing {
        routing.use_local_config = None;
        routing_field.set(routing, slug);
    }
    ok(format!(
        "{} {} model → {slug}",
        instance_id.unwrap_or("native"),
        role.as_str()
    ))
}

fn apply_claude(
    req: &ModelWrite,
    config: &mut Config,
    target: &HarnessWriteTarget,
) -> ModelApplyResult {
    let (role, slug) = match req {
        ModelWrite::Clear => {
            return err(
                "claude has no default to clear to — use /model <alias> (opus, sonnet, haiku)",
            );
        }
        ModelWrite::Set { role, slug } => (*role, slug.as_str()),
    };
    if role != ModelRole::Primary {
        return err("claude runs a single model — /model <alias> is the only write");
    }
    let alias = slug.to_lowercase();
    if !CLAUDE_MODEL_ALIASES.contains(&alias.as_str()) {
        return err(format!(
            "unknown claude alias '{slug}' — expected one of: {}",
            CLAUDE_MODEL_ALIASES.join(", ")
        ));
    }
    if let Err(e) = update_config_toml(&target.path, |toml| {
        set_in(
            toml,
            &["harnesses", "claude", "model"],
            Value::String(alias.clone()),
        );
    }) {
        return err(e.to_string());
    }
    let claude_env = suffix_env_keys(
        &BTreeMap::from([("PHANTOMBOT_CLAUDE_MODEL".to_string(), alias.clone())]),
        target.env_suffix.as_deref(),
    );
    config.harnesses.claude.model = alias.clone();
    for (k, v) in claude_env {
        std::env::set_var(k, v);
    }
    ok(format!("claude model → {alias}"))
}

/// Codex uses a single `model` string where "" means "let the CLI pick its
/// default". Set pins it; clear reverts to the default by DELETING the TOML
/// key and unsetting the env var ("" is the env-file unset sentinel), so the
/// config genuinely returns to its unpinned state rather than carrying an
/// empty-string override forever.
fn apply_simple(
    req: &ModelWrite,
    config: &mut Config,
    target: &HarnessWriteTarget,
    id: &str,
    env_var: &str,
) -> ModelApplyResult {
    if let ModelWrite::Set { role, .. } = req {
        if *role != ModelRole::Primary {
            return err(format!(
                "{id} runs a single model — /model <model-id> is the only write"
            ));
        }
    }

    match req {
        ModelWrite::Clear => {
            let write = update_config_toml(&target.path, |toml| {
                if target.scope == PersonaWriteScope::Persona {
                    // In a PERSONA file, deleting the key is not clearing it:
                    // the per-key merge would hand this persona the HOST's
                    // pinned model right back. `model = ""` is the
                    // pinned-to-nothing state config.ts already understands
                    // ("" ⇒ let the CLI pick), and stating it also stops the
                    // host's ambient env var applying to this persona.
                    set_in(
                        toml,
                        &["harnesses", id, "model"],
                        Value::String(String::new()),
                    );
                    return;
                }
                if let Some(Value::Table(harness)) = get_in_mut(toml, &["harnesses", id]) {
                    harness.remove("model");
                }
            });
            if let Err(e) = write {
                return err(e.to_string());
            }
            let clear_env = suffix_env_keys(
                &BTreeMap::from([(env_var.to_string(), String::new())]),
                target.env_suffix.as_deref(),
            );
            if let Some(codex) = config.harnesses.codex.as_mut() {
                codex.model.clear();
            }
            for k in clear_env.keys() {
                std::env::remove_var(k);
            }
            ok(format!("{id} model → (default)"))
        }
        ModelWrite::Set { slug, .. } => {
            if let Err(e) = update_config_toml(&target.path, |toml| {
                set_in(
                    toml,
                    &["harnesses", id, "model"],
                    Value::String(slug.clone()),
                );
            }) {
                return err(e.to_string());
            }
            let set_env = suffix_env_keys(
                &BTreeMap::from([(env_var.to_string(), slug.clone())]),
                target.env_suffix.as_deref(),
            );
            if let Some(codex) = config.harnesses.codex.as_mut() {
                codex.model = slug.clone();
            }
            for (k, v) in set_env {
                std::env::set_var(k, v);
            }
            ok(format!("{id} model → {slug}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::harness_reconcile::NATIVE_HARNESS_ID;
    use crate::config::persona_config::read_config_toml;
    use crate::config::{ClaudeHarness, CodexHarness, HarnessInstance, Harnesses, PiHarness};
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    const TOUCHED_ENV: [&str; 5] = [
        "PHANTOMBOT_PRIMARY_MODEL",
        "PHANTOMBOT_CODING_MODEL",
        "PHANTOMBOT_IMAGE_MODEL",
        "PHANTOMBOT_CLAUDE_MODEL",
        "PHANTOMBOT_CODEX_MODEL",
    ];
    const PERSONA_ENV: [&str; 3] = [
        "PHANTOMBOT_PRIMARY_MODEL_LENA",
        "PHANTOMBOT_CLAUDE_MODEL_LENA",
        "PHANTOMBOT_CODEX_MODEL_LENA",
    ];

    struct EnvGuard {
        saved: Vec<(String, Option<String>)>,
    }

    impl EnvGuard {
        fn capture(keys: &[&str]) -> Self {
            let saved = keys
                .iter()
                .map(|k| ((*k).to_string(), std::env::var(*k).ok()))
                .collect::<Vec<_>>();
            for k in keys {
                std::env::remove_var(k);
            }
            EnvGuard { saved }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (k, v) in &self.saved {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
    }

    fn make_config(dir: &Path, overrides: impl FnOnce(&mut Harnesses)) -> Config {
        let mut harnesses = Harnesses {
            chain: vec!["pi".into()],
            personas: None,
            own_bins: None,
            instances: None,
            claude: ClaudeHarness {
                bin: "claude".into(),
                model: "opus".into(),
                fallback_model: "sonnet".into(),
            },
            pi: PiHarness {
                bin: "pi".into(),
                ..PiHarness::default()
            },
            codex: None,
        };
        overrides(&mut harnesses);
        Config {
            default_persona: "phantom".into(),
            autostart_personas: None,
            autostart_modes: None,
            persona_layer: None,
            harness_idle_timeout_ms: 1000,
            harness_hard_timeout_ms: 1000,
            harness_soft_timeout_ms: None,
            harness_nudge_cap: None,
            harness_tool_timeout_ms: None,
            harness_thinking_timeout_ms: None,
            harness_startup_timeout_ms: 1000,
            personas_dir: dir.to_path_buf(),
            memory_db_path: PathBuf::from(":memory:"),
            config_path: dir.join("config.toml"),
            harnesses,
            channels: serde_json::Value::Null,
            telegram_streaming: None,
            prompt_cache: None,
            tick: None,
            chattiness: None,
            update_channel: None,
            vault_agent_env: None,
            embeddings: serde_json::Value::Null,
            retrieval: None,
            durable_facts: None,
            voice: serde_json::Value::Null,
            jev: None,
            p2p: None,
        }
    }

    fn set_req(role: ModelRole, slug: &str) -> ModelWrite {
        ModelWrite::Set {
            role,
            slug: slug.to_string(),
        }
    }

    fn get_string(toml: &toml::Table, path: &[&str]) -> Option<String> {
        crate::config::persona_config::get_in(toml, path)
            .and_then(Value::as_str)
            .map(str::to_string)
    }

    // -----------------------------------------------------------------------
    // parse_model_request
    // -----------------------------------------------------------------------

    #[test]
    fn parse_bare_is_show() {
        assert_eq!(parse_model_request(""), ModelRequest::Show);
        assert_eq!(parse_model_request("   "), ModelRequest::Show);
    }

    #[test]
    fn parse_list_with_and_without_filter() {
        assert_eq!(
            parse_model_request("list"),
            ModelRequest::List { filter: None }
        );
        assert_eq!(
            parse_model_request("list deepseek"),
            ModelRequest::List {
                filter: Some("deepseek".into())
            }
        );
        assert_eq!(
            parse_model_request("LIST Claude Opus"),
            ModelRequest::List {
                filter: Some("Claude Opus".into())
            }
        );
    }

    #[test]
    fn parse_clear() {
        assert_eq!(parse_model_request("clear"), ModelRequest::Clear);
        assert_eq!(parse_model_request("CLEAR"), ModelRequest::Clear);
        assert_eq!(parse_model_request("clear now"), ModelRequest::Usage);
    }

    #[test]
    fn parse_explicit_roles() {
        assert_eq!(
            parse_model_request("primary openrouter/x"),
            ModelRequest::Set {
                role: ModelRole::Primary,
                slug: "openrouter/x".into()
            }
        );
        assert_eq!(
            parse_model_request("coding deepseek-v3"),
            ModelRequest::Set {
                role: ModelRole::Coding,
                slug: "deepseek-v3".into()
            }
        );
        assert_eq!(
            parse_model_request("IMAGE qwen-vl"),
            ModelRequest::Set {
                role: ModelRole::Image,
                slug: "qwen-vl".into()
            }
        );
    }

    #[test]
    fn parse_bare_slug_is_set_primary_with_case_preserved() {
        assert_eq!(
            parse_model_request("Opus-4.1"),
            ModelRequest::Set {
                role: ModelRole::Primary,
                slug: "Opus-4.1".into()
            }
        );
    }

    #[test]
    fn parse_role_without_slug_or_extra_tokens_is_usage() {
        assert_eq!(parse_model_request("coding"), ModelRequest::Usage);
        assert_eq!(parse_model_request("coding a b"), ModelRequest::Usage);
        assert_eq!(parse_model_request("two tokens"), ModelRequest::Usage);
    }

    // -----------------------------------------------------------------------
    // format_model_show
    // -----------------------------------------------------------------------

    fn info(model: &str) -> HarnessModelInfo {
        HarnessModelInfo {
            model: model.into(),
            provider: None,
            coding_model: None,
            image_model: None,
            fallback_model: None,
        }
    }

    #[test]
    fn show_pi_with_full_routing() {
        let i = HarnessModelInfo {
            model: "deepseek-v3".into(),
            provider: Some("openrouter".into()),
            coding_model: Some("qwen-coder".into()),
            image_model: Some("qwen-vl".into()),
            fallback_model: None,
        };
        let out = format_model_show("pi", Some(&i));
        assert!(out.contains("pi primary: deepseek-v3"));
        assert!(out.contains("provider:   openrouter"));
        assert!(out.contains("coding:     qwen-coder"));
        assert!(out.contains("image:      qwen-vl"));
    }

    #[test]
    fn show_pi_without_delegates_says_so() {
        let out = format_model_show("pi", Some(&info("(pi default)")));
        assert!(out.contains("(same as primary)"));
        assert!(out.contains("(none)"));
    }

    #[test]
    fn show_claude_includes_fallback_when_set() {
        let i = HarnessModelInfo {
            model: "opus".into(),
            provider: None,
            coding_model: None,
            image_model: None,
            fallback_model: Some("sonnet".into()),
        };
        let out = format_model_show("claude", Some(&i));
        assert!(out.contains("claude model: opus"));
        assert!(out.contains("fallback:     sonnet"));
    }

    #[test]
    fn show_missing_info_degrades() {
        assert!(format_model_show("pi", None).contains("unavailable"));
    }

    // -----------------------------------------------------------------------
    // apply_model_request — pi
    // -----------------------------------------------------------------------

    #[test]
    fn pi_set_primary_writes_toml_and_in_memory_and_env() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::capture(&TOUCHED_ENV);
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let mut config = make_config(dir.path(), |_| {});

        let r = apply_model_request(
            &set_req(ModelRole::Primary, "deepseek-v3"),
            NATIVE_HARNESS_ID,
            &mut config,
            None,
        );
        assert_eq!(
            r,
            ModelApplyResult::Ok {
                summary: "native primary model → deepseek-v3".into()
            }
        );
        let toml = read_config_toml(&config_path).unwrap();
        assert_eq!(
            get_string(&toml, &["harnesses", "pi", "routing", "primary_model"]).as_deref(),
            Some("deepseek-v3")
        );
        assert_eq!(
            config
                .harnesses
                .pi
                .routing
                .as_ref()
                .and_then(|r| r.primary_model.clone())
                .as_deref(),
            Some("deepseek-v3")
        );
        assert_eq!(
            std::env::var("PHANTOMBOT_PRIMARY_MODEL").ok().as_deref(),
            Some("deepseek-v3")
        );
    }

    #[test]
    fn pi_coding_and_image_hit_their_own_keys() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::capture(&TOUCHED_ENV);
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let mut config = make_config(dir.path(), |_| {});

        apply_model_request(
            &set_req(ModelRole::Coding, "qwen-coder"),
            NATIVE_HARNESS_ID,
            &mut config,
            None,
        );
        apply_model_request(
            &set_req(ModelRole::Image, "qwen-vl"),
            NATIVE_HARNESS_ID,
            &mut config,
            None,
        );
        let toml = read_config_toml(&config_path).unwrap();
        assert_eq!(
            get_string(&toml, &["harnesses", "pi", "routing", "coding_model"]).as_deref(),
            Some("qwen-coder")
        );
        assert_eq!(
            get_string(&toml, &["harnesses", "pi", "routing", "image_model"]).as_deref(),
            Some("qwen-vl")
        );
        assert_eq!(
            std::env::var("PHANTOMBOT_CODING_MODEL").ok().as_deref(),
            Some("qwen-coder")
        );
        assert_eq!(
            std::env::var("PHANTOMBOT_IMAGE_MODEL").ok().as_deref(),
            Some("qwen-vl")
        );
    }

    #[test]
    fn pi_named_instance_writes_only_its_own_routing_table() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::capture(&TOUCHED_ENV);
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let mut config = make_config(dir.path(), |h| {
            h.chain = vec!["pi-primary".into(), "pi-fallback".into()];
            h.instances = Some(BTreeMap::from([
                (
                    "pi-primary".to_string(),
                    HarnessInstance {
                        kind: "pi".into(),
                        bin: "pi".into(),
                        routing: Some(PiRouting {
                            provider: Some("openrouter".into()),
                            ..PiRouting::default()
                        }),
                        max_old_space_mb: None,
                    },
                ),
                (
                    "pi-fallback".to_string(),
                    HarnessInstance {
                        kind: "pi".into(),
                        bin: "pi".into(),
                        routing: Some(PiRouting {
                            provider: Some("google".into()),
                            primary_model: Some("gemini-old".into()),
                            ..PiRouting::default()
                        }),
                        max_old_space_mb: None,
                    },
                ),
            ]));
        });

        let r = apply_model_request(
            &set_req(ModelRole::Primary, "openrouter-new"),
            "pi-primary",
            &mut config,
            None,
        );
        assert_eq!(
            r,
            ModelApplyResult::Ok {
                summary: "pi-primary primary model → openrouter-new".into()
            }
        );
        let toml = read_config_toml(&config_path).unwrap();
        assert_eq!(
            get_string(
                &toml,
                &[
                    "harnesses",
                    "instances",
                    "pi-primary",
                    "routing",
                    "primary_model"
                ]
            )
            .as_deref(),
            Some("openrouter-new")
        );
        assert_eq!(
            get_string(&toml, &["harnesses", "instances", "pi-primary", "type"]).as_deref(),
            Some("native")
        );
        assert_eq!(
            config
                .harnesses
                .instances
                .as_ref()
                .and_then(|m| m.get("pi-fallback"))
                .and_then(|i| i.routing.as_ref())
                .and_then(|r| r.primary_model.clone())
                .as_deref(),
            Some("gemini-old")
        );
    }

    #[test]
    fn pi_clear_is_refused() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::capture(&TOUCHED_ENV);
        let dir = tempfile::tempdir().unwrap();
        let mut config = make_config(dir.path(), |_| {});
        let r = apply_model_request(&ModelWrite::Clear, NATIVE_HARNESS_ID, &mut config, None);
        assert!(matches!(r, ModelApplyResult::Err { .. }));
    }

    // -----------------------------------------------------------------------
    // apply_model_request — persona scope (phantombot#441)
    // -----------------------------------------------------------------------

    #[test]
    fn persona_model_writes_its_own_file_and_only_suffixed_env() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::capture(&TOUCHED_ENV);
        let _persona_env = EnvGuard::capture(&PERSONA_ENV);
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let mut config = make_config(dir.path(), |_| {});

        apply_model_request(
            &set_req(ModelRole::Primary, "lena-primary"),
            NATIVE_HARNESS_ID,
            &mut config,
            Some("lena"),
        );
        let persona_toml = read_config_toml(&dir.path().join("lena").join("config.toml")).unwrap();
        assert_eq!(
            get_string(
                &persona_toml,
                &["harnesses", "pi", "routing", "primary_model"]
            )
            .as_deref(),
            Some("lena-primary")
        );
        assert!(read_config_toml(&config_path).unwrap().is_empty());
        assert_eq!(
            std::env::var("PHANTOMBOT_PRIMARY_MODEL_LENA")
                .ok()
                .as_deref(),
            Some("lena-primary")
        );
        assert!(std::env::var("PHANTOMBOT_PRIMARY_MODEL").is_err());
    }

    #[test]
    fn persona_claude_and_codex_writes_are_scoped_too() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::capture(&TOUCHED_ENV);
        let _persona_env = EnvGuard::capture(&PERSONA_ENV);
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let mut config = make_config(dir.path(), |h| {
            h.codex = Some(CodexHarness {
                bin: "codex".into(),
                model: String::new(),
            });
        });

        apply_model_request(
            &set_req(ModelRole::Primary, "haiku"),
            "claude",
            &mut config,
            Some("lena"),
        );
        apply_model_request(
            &set_req(ModelRole::Primary, "gpt-5.2-codex"),
            "codex",
            &mut config,
            Some("lena"),
        );
        let persona_toml = read_config_toml(&dir.path().join("lena").join("config.toml")).unwrap();
        assert_eq!(
            get_string(&persona_toml, &["harnesses", "claude", "model"]).as_deref(),
            Some("haiku")
        );
        assert_eq!(
            get_string(&persona_toml, &["harnesses", "codex", "model"]).as_deref(),
            Some("gpt-5.2-codex")
        );
        assert!(read_config_toml(&config_path).unwrap().is_empty());
        assert_eq!(
            std::env::var("PHANTOMBOT_CLAUDE_MODEL_LENA")
                .ok()
                .as_deref(),
            Some("haiku")
        );
        assert_eq!(
            std::env::var("PHANTOMBOT_CODEX_MODEL_LENA").ok().as_deref(),
            Some("gpt-5.2-codex")
        );
    }

    #[test]
    fn persona_codex_clear_is_a_stated_empty_pin_not_a_delete() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::capture(&TOUCHED_ENV);
        let _persona_env = EnvGuard::capture(&PERSONA_ENV);
        let dir = tempfile::tempdir().unwrap();
        let mut config = make_config(dir.path(), |h| {
            h.codex = Some(CodexHarness {
                bin: "codex".into(),
                model: "gpt-5.2-codex".into(),
            });
        });

        apply_model_request(&ModelWrite::Clear, "codex", &mut config, Some("lena"));
        let persona_toml = read_config_toml(&dir.path().join("lena").join("config.toml")).unwrap();
        assert_eq!(
            get_string(&persona_toml, &["harnesses", "codex", "model"]).as_deref(),
            Some("")
        );
    }

    #[test]
    fn naming_a_pi_model_revokes_use_local_config_opt_out() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::capture(&TOUCHED_ENV);
        let _persona_env = EnvGuard::capture(&PERSONA_ENV);
        let dir = tempfile::tempdir().unwrap();
        let mut config = make_config(dir.path(), |_| {});
        std::fs::create_dir_all(dir.path().join("lena")).unwrap();
        std::fs::write(
            dir.path().join("lena").join("config.toml"),
            "[harnesses.pi.routing]\nuse_local_config = true\n",
        )
        .unwrap();

        apply_model_request(
            &set_req(ModelRole::Primary, "lena-primary"),
            NATIVE_HARNESS_ID,
            &mut config,
            Some("lena"),
        );
        let persona_toml = read_config_toml(&dir.path().join("lena").join("config.toml")).unwrap();
        let routing =
            crate::config::persona_config::get_in(&persona_toml, &["harnesses", "pi", "routing"])
                .and_then(Value::as_table)
                .unwrap();
        assert!(routing.get("use_local_config").is_none());
        assert_eq!(
            routing.get("primary_model").and_then(Value::as_str),
            Some("lena-primary")
        );
    }

    #[test]
    fn default_persona_still_writes_the_host_file() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::capture(&TOUCHED_ENV);
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let mut config = make_config(dir.path(), |_| {});

        apply_model_request(
            &set_req(ModelRole::Primary, "host-primary"),
            NATIVE_HARNESS_ID,
            &mut config,
            Some("phantom"),
        );
        let toml = read_config_toml(&config_path).unwrap();
        assert_eq!(
            get_string(&toml, &["harnesses", "pi", "routing", "primary_model"]).as_deref(),
            Some("host-primary")
        );
        assert_eq!(
            std::env::var("PHANTOMBOT_PRIMARY_MODEL").ok().as_deref(),
            Some("host-primary")
        );
    }

    // -----------------------------------------------------------------------
    // apply_model_request — claude
    // -----------------------------------------------------------------------

    #[test]
    fn claude_accepts_allowlisted_aliases_and_writes_toml() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::capture(&TOUCHED_ENV);
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let mut config = make_config(dir.path(), |_| {});

        let r = apply_model_request(
            &set_req(ModelRole::Primary, "Sonnet"),
            "claude",
            &mut config,
            None,
        );
        assert!(matches!(r, ModelApplyResult::Ok { .. }));
        let toml = read_config_toml(&config_path).unwrap();
        assert_eq!(
            get_string(&toml, &["harnesses", "claude", "model"]).as_deref(),
            Some("sonnet")
        );
        assert_eq!(
            std::env::var("PHANTOMBOT_CLAUDE_MODEL").ok().as_deref(),
            Some("sonnet")
        );
        assert_eq!(config.harnesses.claude.model, "sonnet");
    }

    #[test]
    fn claude_rejects_aliases_outside_the_allowlist() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::capture(&TOUCHED_ENV);
        let dir = tempfile::tempdir().unwrap();
        let mut config = make_config(dir.path(), |_| {});
        let r = apply_model_request(
            &set_req(ModelRole::Primary, "opys"),
            "claude",
            &mut config,
            None,
        );
        match r {
            ModelApplyResult::Err { error } => {
                assert!(error.contains(CLAUDE_MODEL_ALIASES[0]))
            }
            other => panic!("expected Err, got {other:?}"),
        }
    }

    #[test]
    fn claude_rejects_clear_and_non_primary_roles() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::capture(&TOUCHED_ENV);
        let dir = tempfile::tempdir().unwrap();
        let mut config = make_config(dir.path(), |_| {});
        assert!(matches!(
            apply_model_request(&ModelWrite::Clear, "claude", &mut config, None),
            ModelApplyResult::Err { .. }
        ));
        assert!(matches!(
            apply_model_request(
                &set_req(ModelRole::Coding, "opus"),
                "claude",
                &mut config,
                None
            ),
            ModelApplyResult::Err { .. }
        ));
    }

    // -----------------------------------------------------------------------
    // apply_model_request — codex
    // -----------------------------------------------------------------------

    #[test]
    fn codex_set_and_clear_work() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::capture(&TOUCHED_ENV);
        let dir = tempfile::tempdir().unwrap();
        let mut config = make_config(dir.path(), |h| {
            h.codex = Some(CodexHarness {
                bin: "codex".into(),
                model: String::new(),
            });
        });

        let set = apply_model_request(
            &set_req(ModelRole::Primary, "gpt-5.2-codex"),
            "codex",
            &mut config,
            None,
        );
        assert!(matches!(set, ModelApplyResult::Ok { .. }));
        assert_eq!(
            config.harnesses.codex.as_ref().map(|c| c.model.as_str()),
            Some("gpt-5.2-codex")
        );
        let clear = apply_model_request(&ModelWrite::Clear, "codex", &mut config, None);
        assert!(matches!(clear, ModelApplyResult::Ok { .. }));
        assert_eq!(
            config.harnesses.codex.as_ref().map(|c| c.model.as_str()),
            Some("")
        );
    }

    #[test]
    fn codex_clear_deletes_the_toml_key_in_host_scope() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::capture(&TOUCHED_ENV);
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let mut config = make_config(dir.path(), |h| {
            h.codex = Some(CodexHarness {
                bin: "codex".into(),
                model: String::new(),
            });
        });
        apply_model_request(
            &set_req(ModelRole::Primary, "gpt-5.2-codex"),
            "codex",
            &mut config,
            None,
        );
        apply_model_request(&ModelWrite::Clear, "codex", &mut config, None);
        let toml = read_config_toml(&config_path).unwrap();
        assert!(
            crate::config::persona_config::get_in(&toml, &["harnesses", "codex", "model"])
                .is_none()
        );
    }

    #[test]
    fn codex_tolerates_an_absent_codex_config_block() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::capture(&TOUCHED_ENV);
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let mut config = make_config(dir.path(), |_| {});
        let r = apply_model_request(
            &set_req(ModelRole::Primary, "gpt-5.2-codex"),
            "codex",
            &mut config,
            None,
        );
        assert!(matches!(r, ModelApplyResult::Ok { .. }));
        let toml = read_config_toml(&config_path).unwrap();
        assert_eq!(
            get_string(&toml, &["harnesses", "codex", "model"]).as_deref(),
            Some("gpt-5.2-codex")
        );
    }

    #[test]
    fn codex_rejects_coding_and_image_roles() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::capture(&TOUCHED_ENV);
        let dir = tempfile::tempdir().unwrap();
        let mut config = make_config(dir.path(), |_| {});
        assert!(matches!(
            apply_model_request(&set_req(ModelRole::Image, "x"), "codex", &mut config, None),
            ModelApplyResult::Err { .. }
        ));
    }

    #[test]
    fn unknown_harness_id_is_refused() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::capture(&TOUCHED_ENV);
        let dir = tempfile::tempdir().unwrap();
        let mut config = make_config(dir.path(), |_| {});
        assert!(matches!(
            apply_model_request(
                &set_req(ModelRole::Primary, "x"),
                "mystery",
                &mut config,
                None
            ),
            ModelApplyResult::Err { .. }
        ));
    }

    #[test]
    fn pi_host_is_refused_as_belonging_to_the_host_own_pi() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::capture(&TOUCHED_ENV);
        let mut config = make_config(Path::new("/nonexistent/personas"), |h| {
            h.chain = vec!["pi-host".into()];
        });
        config.config_path = PathBuf::from("/nonexistent/config.toml");
        config.personas_dir = PathBuf::from("/nonexistent/personas");
        let r = apply_model_request(
            &set_req(ModelRole::Primary, "deepseek-v3"),
            "pi-host",
            &mut config,
            None,
        );
        match r {
            ModelApplyResult::Err { error } => {
                assert!(error.contains("host's own pi configuration"))
            }
            other => panic!("expected Err, got {other:?}"),
        }
    }

    #[test]
    fn as_write_narrows_set_and_clear_only() {
        assert_eq!(
            parse_model_request("clear").as_write(),
            Some(ModelWrite::Clear)
        );
        assert_eq!(
            parse_model_request("opus").as_write(),
            Some(ModelWrite::Set {
                role: ModelRole::Primary,
                slug: "opus".into()
            })
        );
        assert_eq!(parse_model_request("").as_write(), None);
        assert_eq!(parse_model_request("list").as_write(), None);
        assert_eq!(parse_model_request("coding a b").as_write(), None);
    }
}

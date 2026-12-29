//! `persona.configure(settings)`: write a persona's brain, decision model, voice
//! and embeddings into ITS OWN config.toml and its keys into its vault.
//!
//! `settings` is the app's JSON (`PersonaConfig`). Only what it names changes.
//! The whole file is worked out first, so a refused setting leaves config and
//! vault as they were. Then the keys are stored, and the config last: a config
//! that names a key which never landed looks set up and fails on its first turn.

use serde_json::{json, Map, Value};
use toml::{Table, Value as Toml};

use super::{
    about, internal, invalid,
    persona::{check_secret, is_secret_name, read_toml, routing, text, Files},
    write_failed, Persona, Result,
};
use crate::{
    config::{
        persona_config::{get_in, get_in_mut, merge_toml, persona_config_path},
        pi_routing::ENV_PI_API_KEY,
        specialized_providers::VoiceModality,
    },
    embedding_cli::{
        DEFAULT_OPENAI_COMPATIBLE_MAX_CHUNK_CHARS, GEMINI_KEY_ENV, OPENAI_COMPATIBLE_KEY_ENV,
    },
    engine_embeddings::{
        resolve_embeddings_provider, GEMINI_EMBEDDING_DIMS, GEMINI_EMBEDDING_MODEL,
    },
    engine_errors::EngineErrorCode,
    engine_phantomops::{
        phantomops_base_url, probe_platform_embedding_dims, same_endpoint, PlatformFetch,
        ProbeDims, PHANTOMOPS_PLATFORM, PHANTOMOPS_PLATFORM_MODELS,
    },
    engine_voice::{resolve_voice_provider, supports_modality, validate_voice_direction},
    js, test_guard,
    turn::{cooldown_persist::write_file_atomic, decision_model::DECISION_MODEL_DEFAULT_KEY_ENV},
};

type Settings = Map<String, Value>;

const HARNESS_IDS: [&str; 4] = ["native", "pi-host", "claude", "codex"];
const MAX_VOICE_KEY: usize = 65_536;

impl Persona<'_> {
    /// `configure(settings)`. The next turn and search use the new settings.
    /// `fetch` measures the PhantomOps embedding width when none is given.
    pub fn configure(&self, settings: &Settings, fetch: &mut dyn PlatformFetch) -> Result<()> {
        self.engine
            .change(&self.name, || self.files().write_settings(settings, fetch))?;
        // Turns read the config each time. A running channel does not; if its
        // restart fails, its status says so and the settings are still saved.
        self.restart_channel();
        Ok(())
    }
}

/// The config sections `configure` writes.
pub(super) const SECTIONS: [&str; 4] = ["harnesses", "voice", "jev", "embeddings"];

/// `config.toml` as a persona reads it: its own file over this host's, for the
/// sections `configure` writes. In the app's own root the host file says
/// nothing about them.
pub(super) fn effective(host: &Table, own: &Table) -> Table {
    let mut out = own.clone();
    for section in SECTIONS {
        if let Some(Toml::Table(host)) = host.get(section) {
            let empty = Table::new();
            let own = own.get(section).and_then(Toml::as_table).unwrap_or(&empty);
            out.insert(section.into(), Toml::Table(merge_toml(host, own)));
        }
    }
    out
}

/// What the persona's own file must say so that reading it over `host` gives
/// `wanted`: only what differs, plus what the file already said. A setting
/// `wanted` dropped cannot be left out, or the host's would shine through, so
/// it is written empty, which every reader takes as not set.
fn over_host(host: &Table, own: &Table, wanted: &Table) -> Table {
    let mut out = Table::new();
    for (key, value) in wanted {
        let (host, own) = (host.get(key), own.get(key));
        match (host, value) {
            (Some(Toml::Table(host)), Toml::Table(value)) => {
                let empty = Table::new();
                let said = own.and_then(Toml::as_table).unwrap_or(&empty);
                let part = over_host(host, said, value);
                if !part.is_empty() || own.is_some() {
                    out.insert(key.clone(), Toml::Table(part));
                }
            }
            (Some(host), value) if host == value && own.is_none() => {}
            _ => drop(out.insert(key.clone(), value.clone())),
        }
    }
    for (key, value) in host.iter().filter(|(key, _)| !wanted.contains_key(*key)) {
        let empty = match value {
            Toml::String(_) => Toml::String(String::new()),
            Toml::Boolean(_) => Toml::Boolean(false),
            Toml::Table(host) => Toml::Table(over_host(host, &Table::new(), &Table::new())),
            _ => continue,
        };
        out.insert(key.clone(), empty);
    }
    out
}

impl Files<'_> {
    pub(super) fn write_settings(
        &self,
        settings: &Settings,
        fetch: &mut dyn PlatformFetch,
    ) -> Result<()> {
        let (config, _) = self.home()?;
        let path = persona_config_path(&config.personas_dir, self.name);
        let own = read_toml(&path)?;
        let host = read_toml(&config.config_path)?;
        let mut draft = Draft::new(effective(&host, &own));

        let brain = section(settings, "brain")?;
        let native = match brain {
            Some(brain) => section(brain, "native")?,
            None => None,
        };
        if let Some(brain) = brain {
            draft.brain(brain, native, || Ok(self.secret(ENV_PI_API_KEY)?.is_some()))?;
        }
        draft.leave_phantomops();
        if let Some(voice) = section(settings, "voice")? {
            draft.voice(voice)?;
        }
        if let Some(decision) = section(settings, "decisionModel")? {
            draft.decision_model(decision)?;
        }
        if let Some(embeddings) = section(settings, "embeddings")? {
            let inherited;
            let mut embeddings = embeddings;
            if embeddings.get("provider") == Some(&json!(PHANTOMOPS_PLATFORM)) {
                draft.require_platform("embeddings", embeddings, &["apiKey", "baseUrl"])?;
                // The slot stores no key: the config loader reads the brain key
                // by name, so a rotation by any writer reaches it.
                let new_key = native.and_then(|n| n.get("apiKey")).and_then(Value::as_str);
                let token = match new_key.filter(|key| !key.is_empty()) {
                    Some(key) => Some(key.to_owned()),
                    None => self.brain_key()?,
                };
                let token = token.ok_or_else(|| {
                    invalid(
                        "embeddings provider 'phantomops' needs the PhantomOps token stored first",
                    )
                })?;
                inherited = draft.platform_embeddings(embeddings, &token, fetch)?;
                embeddings = &inherited;
            }
            draft.embeddings(embeddings)?;
        }

        let mut keys = draft.voice_keys;
        let mut removed = None;
        if let Some((name, key)) = draft.embedding_key {
            match key {
                Some(key) => keys.push((name.into(), key)),
                None => removed = Some(name),
            }
        }
        if let Some(key) = native.and_then(|n| n.get("apiKey")) {
            keys.push((ENV_PI_API_KEY.into(), key.clone()));
        }
        keys.extend(draft.decision_key);
        // All of them are checked before the first one is stored.
        for (name, key) in &keys {
            check_secret(name, key)?;
        }
        if let Some(name) = removed {
            self.vault()?.unset(name).map_err(internal)?;
        }
        for (name, key) in &keys {
            self.store_secret(name, key)?;
        }
        let failed = |e: String| write_failed(format!("cannot write {}: {e}", path.display()));
        let mut file = own.clone();
        for section in SECTIONS {
            let table = |toml: &Table| toml.get(section).and_then(Toml::as_table).cloned();
            let Some(wanted) = table(&draft.toml) else {
                continue;
            };
            let host = table(&host).unwrap_or_default();
            let part = over_host(&host, &table(&own).unwrap_or_default(), &wanted);
            if !part.is_empty() || own.contains_key(section) {
                file.insert(section.into(), Toml::Table(part));
            }
        }
        let text = toml::to_string(&file).map_err(|e| failed(e.to_string()))?;
        test_guard::assert_test_writable(&path.to_string_lossy(), "config.toml").map_err(failed)?;
        write_file_atomic(&path, &format!("{text}\n")).map_err(|e| failed(e.to_string()))
    }
}

/// The config.toml being worked out, and the vault writes that go with it.
struct Draft {
    toml: Table,
    voice_keys: Vec<(String, Value)>,
    /// `None` removes the stored key.
    embedding_key: Option<(&'static str, Option<Value>)>,
    decision_key: Option<(String, Value)>,
    was_phantomops: bool,
    /// The PhantomOps endpoint before this call.
    old_platform: String,
}

impl Draft {
    fn new(toml: Table) -> Self {
        Draft {
            was_phantomops: on_phantomops(&toml),
            old_platform: phantomops_base_url(routing(&toml, "base_url")),
            toml,
            voice_keys: Vec::new(),
            embedding_key: None,
            decision_key: None,
        }
    }

    fn brain(
        &mut self,
        brain: &Settings,
        native: Option<&Settings>,
        has_key: impl FnOnce() -> Result<bool>,
    ) -> Result<()> {
        let chain = match brain.get("chain") {
            None | Some(Value::Null) => native.map(|_| json!(["native"])),
            Some(chain) => Some(chain.clone()),
        };
        if let Some(chain) = chain {
            let known = |id: &Value| id.as_str().is_some_and(|id| HARNESS_IDS.contains(&id));
            let ids = (chain.as_array()).filter(|ids| !ids.is_empty() && ids.iter().all(known));
            let Some(ids) = ids else {
                return Err(about(
                    EngineErrorCode::InvalidArgument,
                    format!("chain must list one or more of: {}", HARNESS_IDS.join(", ")),
                    json!({"chain": chain}),
                ));
            };
            let ids = ids.iter().filter_map(Value::as_str).map(Toml::from);
            set(
                table(&mut self.toml, "harnesses"),
                "chain",
                Toml::Array(ids.collect()),
            );
        }
        let Some(native) = native else {
            return Ok(());
        };
        let (Some(provider), Some(model)) = (named(native, "provider"), named(native, "model"))
        else {
            return Err(invalid("native needs a provider and a model"));
        };
        // One vault slot holds the native key, whatever the provider. Keeping it
        // across a switch would send the old provider's key to the new one.
        let previous = routing(&self.toml, "provider").map(|p| js::trim(p).to_lowercase());
        let next = provider.to_lowercase();
        if let Some(previous) = previous.filter(|p| *p != next) {
            if !native.contains_key("apiKey") && has_key()? {
                return Err(about(
                    EngineErrorCode::InvalidArgument,
                    format!(
                        "native provider changes from '{previous}' to '{next}': pass apiKey \
                         for the new provider (the stored key belongs to '{previous}')"
                    ),
                    json!({"from": previous, "to": next}),
                ));
            }
        }
        let pi = table(table(&mut self.toml, "harnesses"), "pi");
        let routing = table(pi, "routing");
        // Stating a route ends "use Pi's own config".
        routing.remove("use_local_config");
        set(routing, "provider", provider);
        set(routing, "primary_model", model);
        for (field, key) in [
            ("coderModel", "coding_model"),
            ("visionModel", "image_model"),
        ] {
            // Absent keeps the stored model, blank clears it.
            match string(native, field)?.map(js::trim) {
                None => {}
                Some("") => drop(routing.remove(key)),
                Some(model) => set(routing, key, model),
            }
        }
        Ok(())
    }

    /// When the brain leaves PhantomOps, every slot that borrowed its token is
    /// turned off. The new provider's key lands in the same vault slot, and
    /// would otherwise be sent to PhantomOps on the next call.
    fn leave_phantomops(&mut self) {
        if !self.was_phantomops || on_phantomops(&self.toml) {
            return;
        }
        for direction in ["tts", "stt"] {
            if let Some(block) = existing(&mut self.toml, &["voice", direction]) {
                if borrows_brain_key(block) {
                    set(block, "enabled", false);
                    block.remove("key_env");
                }
            }
        }
        if let Some(jev) = existing(&mut self.toml, &["jev"]) {
            if borrows_brain_key(jev) {
                for key in ["provider", "model", "base_url", "key_env"] {
                    jev.remove(key);
                }
                set(table(jev, "judge"), "enabled", false);
                set(table(jev, "router"), "enabled", false);
            }
        }
        let url = get_in(&self.toml, &["embeddings", "openai_compatible", "base_url"]);
        let url = url.and_then(Toml::as_str).map(Value::from);
        let borrowed = same_endpoint(url.as_ref(), &self.old_platform);
        if let Some(embeddings) = existing(&mut self.toml, &["embeddings"]) {
            let stored = embeddings.get("provider").and_then(Toml::as_str);
            if borrowed && stored == Some("openai-compatible") {
                set(embeddings, "provider", "none");
                self.embedding_key = Some((OPENAI_COMPATIBLE_KEY_ENV, None));
            }
        }
    }

    fn platform_url(&self) -> String {
        phantomops_base_url(routing(&self.toml, "base_url"))
    }

    /// A slot on provider "phantomops" borrows the brain's token and endpoint,
    /// so the brain must be PhantomOps and the caller names neither.
    fn require_platform(&self, slot: &str, given: &Settings, own: &[&str]) -> Result<()> {
        if !on_phantomops(&self.toml) {
            return Err(invalid(format!(
                "{slot} provider 'phantomops' needs a PhantomOps brain"
            )));
        }
        let stray: Vec<_> = (own.iter().copied())
            .filter(|key| given.contains_key(*key))
            .collect();
        if stray.is_empty() {
            return Ok(());
        }
        Err(invalid(format!(
            "{slot} provider 'phantomops' uses the brain's token and endpoint; do not pass {}",
            stray.join(", ")
        )))
    }

    fn voice(&mut self, voice: &Settings) -> Result<()> {
        let platform = &PHANTOMOPS_PLATFORM_MODELS;
        for (direction, modality, platform_model) in [
            ("tts", VoiceModality::Tts, platform.tts),
            ("stt", VoiceModality::Stt, platform.stt),
        ] {
            let Some(asked) = voice.get(direction) else {
                continue;
            };
            let Some(asked) = asked.as_object() else {
                return Err(invalid("voice direction must be an object"));
            };
            let provider = asked.get("provider").and_then(Value::as_str);
            let inherits = provider == Some(PHANTOMOPS_PLATFORM);
            let mut wanted = asked.clone();
            let api_key = wanted.remove("apiKey");
            if inherits {
                self.require_platform("voice", asked, &["apiKey", "baseUrl", "keyEnv"])?;
                let model = string(asked, "model")?.map(js::trim);
                let model = model.filter(|m| !m.is_empty()).unwrap_or(platform_model);
                wanted.insert("provider".into(), json!("openai-compatible"));
                wanted.insert("baseUrl".into(), json!(self.platform_url()));
                wanted.insert("keyEnv".into(), json!(ENV_PI_API_KEY));
                wanted.insert("model".into(), json!(model));
            } else {
                if js::truthy(wanted.get("enabled")) && !supports_modality(provider, modality) {
                    return Err(invalid(format!(
                        "voice provider '{}' has no {} models",
                        provider.unwrap_or_default(),
                        direction.to_uppercase()
                    )));
                }
                wanted = resolve_voice_provider(&wanted);
            }
            validate_voice_direction(&wanted)?;
            let block = table(table(&mut self.toml, "voice"), direction);
            // A key for the previous endpoint must never go to a new one.
            let moved = |field: &str, key: &str| {
                wanted.get(field).and_then(Value::as_str) != block.get(key).and_then(Toml::as_str)
            };
            let changed = wanted.contains_key("provider")
                && (moved("provider", "provider") || moved("baseUrl", "base_url"));
            if !inherits && changed && !js::truthy(api_key.as_ref()) {
                return Err(invalid("a changed voice endpoint needs its API key"));
            }
            let enabled = wanted.get("enabled") == Some(&json!(true));
            if enabled && modality == VoiceModality::Tts && !wanted.contains_key("voice") {
                return Err(invalid("TTS voice is required"));
            }
            if let Some(key) = api_key {
                let usable = key.as_str().is_some_and(|key| {
                    !js::trim(key).is_empty() && key.encode_utf16().count() <= MAX_VOICE_KEY
                });
                if !usable {
                    return Err(invalid("invalid voice apiKey"));
                }
                let Some(name) = named(&wanted, "keyEnv") else {
                    return Err(invalid("voice keyEnv is required with apiKey"));
                };
                self.voice_keys.push((name.into(), key));
            }
            for (field, key) in [
                ("enabled", "enabled"),
                ("provider", "provider"),
                ("model", "model"),
                ("baseUrl", "base_url"),
                ("keyEnv", "key_env"),
                ("voice", "voice"),
                ("speed", "speed"),
            ] {
                match wanted.get(field) {
                    Some(Value::String(s)) => set(block, key, s.as_str()),
                    Some(Value::Bool(b)) => set(block, key, *b),
                    Some(Value::Number(n)) => set(block, key, number(n)),
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// Stored under `[jev]`, the name the file had before the slot was general.
    fn decision_model(&mut self, wanted: &Settings) -> Result<()> {
        let platform_url = self.platform_url();
        let stored = text(get_in(&self.toml, &["jev", "provider"])).map(str::to_owned);
        let asked = string(wanted, "provider")?
            .map(js::trim)
            .filter(|p| !p.is_empty());
        let provider = asked.or(stored.as_deref()).unwrap_or("openrouter");
        let vendor = provider.to_lowercase();
        let inherits = vendor == PHANTOMOPS_PLATFORM;
        if inherits {
            self.require_platform("decisionModel", wanted, &["apiKey", "baseUrl", "keyName"])?;
        }
        let block = table(&mut self.toml, "jev");
        if (stored.as_deref()).is_some_and(|s| js::trim(s).to_lowercase() != vendor) {
            // Another vendor's model, endpoint and key name mean nothing here,
            // and would send the wrong key to the wrong host.
            for key in ["model", "base_url", "key_env"] {
                block.remove(key);
            }
        }
        set(block, "provider", provider);
        if let Some(model) = string(wanted, "model")? {
            set(block, "model", model);
        }
        if let Some(url) = string(wanted, "baseUrl")? {
            set(block, "base_url", url);
        }
        if let Some(name) = string(wanted, "keyName")? {
            if !is_secret_name(name) {
                return Err(invalid(
                    "decisionModel.keyName must be [A-Za-z_][A-Za-z0-9_]*",
                ));
            }
            set(block, "key_env", name);
        }
        if inherits {
            set(block, "provider", PHANTOMOPS_PLATFORM);
            set(block, "base_url", platform_url);
            set(block, "key_env", ENV_PI_API_KEY);
            if text(block.get("model")).is_none() {
                set(block, "model", PHANTOMOPS_PLATFORM_MODELS.decision);
            }
        }
        if !block.contains_key("key_env") {
            set(block, "key_env", DECISION_MODEL_DEFAULT_KEY_ENV);
        }
        let built_in = matches!(vendor.as_str(), "openrouter" | "typesafe");
        if !built_in && text(block.get("base_url")).is_none() {
            // The config loader refuses this once a consumer is on.
            return Err(invalid(format!(
                "decision model provider '{provider}' is not a built-in transport; pass its baseUrl"
            )));
        }
        for consumer in ["judge", "router"] {
            let Some(value) = wanted.get(consumer) else {
                continue;
            };
            let options = match value {
                Value::Bool(_) => None,
                Value::Object(options) => Some(options),
                _ => {
                    return Err(invalid(format!(
                        "decisionModel.{consumer} must be a boolean or an object"
                    )))
                }
            };
            let block = table(block, consumer);
            set(block, "enabled", *value != json!(false));
            let Some(options) = options else {
                continue;
            };
            if let Some(threshold) = options.get("threshold").filter(|_| consumer == "judge") {
                let threshold = integer(threshold).filter(|t| (0..=100).contains(t));
                let threshold = threshold
                    .ok_or_else(|| invalid("judge.threshold must be an integer 0..100"))?;
                set(block, "threshold", threshold);
            }
            if let Some(ms) = options.get("timeoutMs") {
                let ms = positive(ms, &format!("{consumer}.timeoutMs"))?;
                set(block, "timeout_ms", ms);
            }
        }
        if let Some(key) = wanted.get("apiKey") {
            let name = text(block.get("key_env")).unwrap_or(DECISION_MODEL_DEFAULT_KEY_ENV);
            self.decision_key = Some((name.into(), key.clone()));
        }
        Ok(())
    }

    /// The PhantomOps embeddings slot as the endpoint it runs on. The width is
    /// measured with one embed when the app does not state it: a width of 0
    /// would silently leave the persona without embeddings.
    fn platform_embeddings(
        &self,
        wanted: &Settings,
        token: &str,
        fetch: &mut dyn PlatformFetch,
    ) -> Result<Settings> {
        let url = self.platform_url();
        let dims = match wanted.get("dims") {
            Some(dims) => positive(dims, "embeddings dims")?,
            None => match probe_platform_embedding_dims(&url, token, fetch) {
                ProbeDims::Ok { dims } => dims as i64,
                ProbeDims::Error(why) => {
                    return Err(invalid(format!(
                        "embeddings provider 'phantomops': could not read the embedding width \
                         from PhantomOps ({why})"
                    )))
                }
            },
        };
        let slot = json!({
            "provider": "openai-compatible", "baseUrl": url,
            "model": PHANTOMOPS_PLATFORM_MODELS.embeddings, "dims": dims,
        });
        Ok(slot.as_object().cloned().unwrap_or_default())
    }

    fn embeddings(&mut self, wanted: &Settings) -> Result<()> {
        let wanted = Value::Object(wanted.clone());
        let resolved = resolve_embeddings_provider(Some(&wanted))?.unwrap_or_default();
        let empty = Settings::new();
        let wanted = resolved.as_object().unwrap_or(&empty);
        let api_key = wanted.get("apiKey");
        let block = table(&mut self.toml, "embeddings");
        match wanted.get("provider").and_then(Value::as_str) {
            // The provider blocks stay, so turning it on again needs no retyping.
            Some("none") => set(block, "provider", "none"),
            Some("gemini") => {
                let Some(key) = api_key.filter(|_| named(wanted, "apiKey").is_some()) else {
                    return Err(invalid("embeddings.apiKey is required for gemini"));
                };
                let dims = match wanted.get("dims") {
                    None => GEMINI_EMBEDDING_DIMS as i64,
                    Some(dims) => positive(dims, "embeddings.dims")?,
                };
                let model = string(wanted, "model")?.map(js::trim);
                let model = model.filter(|m| !m.is_empty());
                set(block, "provider", "gemini");
                let gemini = table(block, "gemini");
                gemini.remove("api_key"); // the key lives in the vault only
                set(gemini, "model", model.unwrap_or(GEMINI_EMBEDDING_MODEL));
                set(gemini, "dims", dims);
                self.embedding_key = Some((GEMINI_KEY_ENV, Some(key.clone())));
            }
            Some("openai-compatible") => {
                let url = named(wanted, "baseUrl").filter(|url| is_http(url));
                let url = url.ok_or_else(|| {
                    invalid("embeddings.baseUrl must start with http:// or https://")
                })?;
                let model = named(wanted, "model")
                    .ok_or_else(|| invalid("embeddings.model is required for openai-compatible"))?;
                let dims = match wanted.get("dims") {
                    None => 0,
                    Some(dims) => integer(dims)
                        .filter(|d| *d >= 0)
                        .ok_or_else(|| invalid("embeddings.dims must be a non-negative integer"))?,
                };
                if api_key.is_some_and(|key| key.as_str().is_none_or(str::is_empty)) {
                    return Err(invalid("embeddings.apiKey must be non-empty when given"));
                }
                set(block, "provider", "openai-compatible");
                let own = table(block, "openai_compatible");
                own.remove("api_key");
                set(own, "base_url", url);
                set(own, "model", model);
                set(own, "dims", dims);
                let limit = own.get("max_chunk_chars");
                if !limit.is_some_and(|v| v.is_integer() || v.is_float()) {
                    let limit = DEFAULT_OPENAI_COMPATIBLE_MAX_CHUNK_CHARS;
                    set(own, "max_chunk_chars", limit);
                }
                // Without a key any stored one is removed: it belonged to the
                // previous endpoint.
                self.embedding_key = Some((OPENAI_COMPATIBLE_KEY_ENV, api_key.cloned()));
            }
            _ => {
                return Err(invalid(
                    "embeddings.provider must be none, gemini, openai-compatible or a provider \
                     from embeddings.providers()",
                ))
            }
        }
        Ok(())
    }
}

fn on_phantomops(toml: &Table) -> bool {
    routing(toml, "provider").is_some_and(|p| js::trim(p).to_lowercase() == PHANTOMOPS_PLATFORM)
}

fn borrows_brain_key(block: &Table) -> bool {
    block.get("key_env").and_then(Toml::as_str) == Some(ENV_PI_API_KEY)
}

/// `/^https?:\/\/[^\s/]+/i`.
fn is_http(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    let host = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"));
    let first = host.and_then(|host| host.chars().next());
    first.is_some_and(|c| c != '/' && !js::is_space(c))
}

/// One settings group; absent and `null` both mean "leave it".
fn section<'s>(settings: &'s Settings, key: &str) -> Result<Option<&'s Settings>> {
    match settings.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(group)) => Ok(Some(group)),
        Some(_) => Err(invalid(format!("{key} must be an object"))),
    }
}

/// An optional string setting.
fn string<'s>(settings: &'s Settings, key: &str) -> Result<Option<&'s str>> {
    match settings.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(invalid(format!("{key} must be a string"))),
    }
}

/// A string setting, trimmed; `None` unless it says something.
fn named<'s>(settings: &'s Settings, key: &str) -> Option<&'s str> {
    let value = settings.get(key).and_then(Value::as_str).map(js::trim);
    value.filter(|value| !value.is_empty())
}

/// `Number.isInteger`: `1024.0` counts.
fn integer(value: &Value) -> Option<i64> {
    let whole = |f: &f64| f.fract() == 0.0 && f.abs() < 9e15;
    let float = || value.as_f64().filter(whole).map(|f| f as i64);
    value.as_i64().or_else(float)
}

fn positive(value: &Value, name: &str) -> Result<i64> {
    let value = integer(value).filter(|v| *v > 0);
    value.ok_or_else(|| invalid(format!("{name} must be a positive integer")))
}

/// JavaScript has one number type; a whole one is written as an integer.
fn number(n: &serde_json::Number) -> Toml {
    match integer(&Value::Number(n.clone())) {
        Some(whole) => Toml::Integer(whole),
        None => Toml::Float(n.as_f64().unwrap_or_default()),
    }
}

fn set(table: &mut Table, key: &str, value: impl Into<Toml>) {
    table.insert(key.into(), value.into());
}

/// The table at `key`, replacing anything else that is there.
fn table<'t>(parent: &'t mut Table, key: &str) -> &'t mut Table {
    let slot = parent
        .entry(key)
        .or_insert_with(|| Toml::Table(Table::new()));
    if !slot.is_table() {
        *slot = Toml::Table(Table::new());
    }
    slot.as_table_mut().expect("just made a table")
}

fn existing<'t>(toml: &'t mut Table, path: &[&str]) -> Option<&'t mut Table> {
    get_in_mut(toml, path)?.as_table_mut()
}

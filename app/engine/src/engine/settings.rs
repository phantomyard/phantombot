//! One phantom's models, read and changed as a whole: the harness chain with
//! its API provider, the decision model, embeddings and voice.
//!
//! Two callers, one set of rules. The desktop app asks for its own phantoms
//! (`persona.settings*`). For a phantom of the phantombot installed on this PC
//! it runs that phantombot's hidden command, because the app never opens
//! another install's vault:
//!
//! ```text
//! phantombot __phantom_settings get <persona>
//! phantombot __phantom_settings check <persona>    (one slot as JSON on stdin)
//! phantombot __phantom_settings save <persona>     (the settings on stdin)
//! ```
//!
//! Keys come in on stdin, never in an argument, and never go out: an answer
//! says `hasKey`. A save tests every slot it turns on with the key that slot
//! will use, so a phantom is never left on a model that cannot answer.

use std::io::{Read, Write};

use serde_json::{json, Map, Value};
use toml::{Table, Value as Toml};

use super::{
    configure::effective,
    invalid,
    persona::{read_toml, routing, text, Files, Persona},
    Result,
};
use crate::{
    config::{
        persona_config::{get_in, persona_config_path},
        pi_custom_provider::{
            custom_provider_allows_keyless, custom_provider_spec, uses_auto_routing,
        },
        pi_routing::ENV_PI_API_KEY,
        provider_key_probe::KeyProbeStatus,
        Config,
    },
    embedding_cli::{GEMINI_KEY_ENV, OPENAI_COMPATIBLE_KEY_ENV},
    engine_decision_models::{
        check_decision_model, DecisionModelBackends, LiveDecisionModelBackends,
    },
    engine_embeddings::{
        check_embeddings, resolve_embeddings_provider, EmbeddingsBackends, EmbeddingsCheckStatus,
        LiveEmbeddingsBackends,
    },
    engine_harnesses::detect_harnesses,
    engine_phantomops::{LivePlatformFetch, PlatformFetch, PHANTOMOPS_PLATFORM},
    engine_providers::{check_provider, LiveProviderBackends, ProviderBackends},
    engine_voice::{check_voice, resolve_voice_provider},
    js,
    persona_default::list_persona_dirs,
    turn::decision_model::DECISION_MODEL_DEFAULT_KEY_ENV,
    voice::{DeadlineVoiceHttp, VoiceHttp},
};

type Settings = Map<String, Value>;

/// Hidden: only the desktop app runs it.
pub const SETTINGS_SUBCOMMAND: &str = "__phantom_settings";
const MAX_INPUT_BYTES: u64 = 1024 * 1024;

/// The calls that test a slot.
pub struct Probes<'a> {
    pub brain: &'a dyn ProviderBackends,
    pub decision: &'a dyn DecisionModelBackends,
    pub embeddings: &'a dyn EmbeddingsBackends,
    pub voice: &'a mut dyn VoiceHttp,
    /// Whether this PC has the CLI of a harness id.
    pub has_cli: &'a dyn Fn(&Config, &str) -> bool,
}

impl<'a> Probes<'a> {
    pub fn live(voice: &'a mut DeadlineVoiceHttp) -> Self {
        Probes {
            brain: &LiveProviderBackends,
            decision: &LiveDecisionModelBackends,
            embeddings: &LiveEmbeddingsBackends,
            voice,
            has_cli: &|config, id| {
                let found = detect_harnesses(config);
                found
                    .iter()
                    .any(|harness| harness.id == id && harness.found)
            },
        }
    }
}

impl Persona<'_> {
    /// `settings()`: what the phantom runs on. Never a key.
    pub fn settings(&self) -> Result<Value> {
        self.run(|| self.files().settings())
    }

    /// `settingsCheck(slot)`: test a key and list what it can use. Without an
    /// `apiKey` the stored one is used, for its own provider and endpoint only.
    pub fn settings_check(&self, slot: &Settings, probes: &mut Probes<'_>) -> Result<Value> {
        self.run(|| self.files().check(slot, probes))
    }

    /// `settingsSave(settings)`: test what is turned on, then `configure`.
    pub fn settings_save(
        &self,
        settings: &Settings,
        probes: &mut Probes<'_>,
        fetch: &mut dyn PlatformFetch,
    ) -> Result<()> {
        // Outside `configure`'s lock: a provider may take a while to answer.
        let tested = self.run(|| self.files().tested(settings, probes))?;
        self.configure(&tested, fetch)
    }
}

impl Files<'_> {
    fn toml(&self) -> Result<(Config, Table)> {
        let (config, _) = self.home()?;
        let own = read_toml(&persona_config_path(&config.personas_dir, self.name))?;
        let toml = effective(&read_toml(&config.config_path)?, &own);
        Ok((config, toml))
    }

    fn settings(&self) -> Result<Value> {
        let (config, toml) = self.toml()?;
        let has = |name: Option<&str>| match name {
            Some(name) => Ok::<_, super::EngineError>(self.secret(name)?.is_some()),
            None => Ok(false),
        };
        let at = |path: &[&str]| text(get_in(&toml, path)).map(js::trim);
        let on = |path: &[&str]| get_in(&toml, path).and_then(Toml::as_bool) == Some(true);

        let mut out = json!({"chain": config.harnesses.chain});
        if let Some(provider) = routing(&toml, "provider").map(js::trim) {
            out["native"] = json!({
                "provider": provider,
                "model": routing(&toml, "primary_model").map(js::trim),
                "baseUrl": routing(&toml, "base_url")
                    .filter(|_| custom_provider_spec(Some(provider)).is_some()),
                "hasKey": has(Some(ENV_PI_API_KEY))?,
            });
        }

        let (judge, router) = (
            on(&["jev", "judge", "enabled"]),
            on(&["jev", "router", "enabled"]),
        );
        let key_env = at(&["jev", "key_env"]).unwrap_or(DECISION_MODEL_DEFAULT_KEY_ENV);
        out["decisionModel"] = json!({
            "enabled": judge || router, "judge": judge, "router": router,
            "provider": at(&["jev", "provider"]).unwrap_or("openrouter"),
            "model": at(&["jev", "model"]),
            "hasKey": has(Some(key_env))?,
        });

        let block = |name: &str, key: &str| at(&["embeddings", name, key]).map(str::to_owned);
        out["embeddings"] = match at(&["embeddings", "provider"]) {
            Some("gemini") => json!({
                "enabled": has(Some(GEMINI_KEY_ENV))?, "provider": "gemini",
                "model": block("gemini", "model"), "hasKey": has(Some(GEMINI_KEY_ENV))?,
            }),
            Some("openai-compatible") => json!({
                "enabled": true, "provider": "openai-compatible",
                "baseUrl": block("openai_compatible", "base_url"),
                "model": block("openai_compatible", "model"),
                "hasKey": has(Some(OPENAI_COMPATIBLE_KEY_ENV))?,
            }),
            _ => json!({"enabled": false, "hasKey": false}),
        };

        let mut voice = json!({});
        for direction in ["tts", "stt"] {
            let at = |key: &str| at(&["voice", direction, key]);
            voice[direction] = json!({
                "enabled": on(&["voice", direction, "enabled"]),
                "provider": at("provider"), "baseUrl": at("base_url"),
                "model": at("model"), "voice": at("voice"), "hasKey": has(at("key_env"))?,
            });
        }
        // Set up before voice had two directions: it works, and is replaced
        // whole when the phantom gets its own voice models here.
        let older = at(&["voice", "provider"]).filter(|provider| *provider != "none");
        if get_in(&toml, &["voice", "tts"]).is_none() && get_in(&toml, &["voice", "stt"]).is_none()
        {
            voice["older"] = json!(older);
        }
        out["voice"] = voice;
        Ok(out)
    }

    /// The key a slot will use: the given one, else the stored one when it
    /// belongs to the same provider and endpoint.
    fn key_for(&self, toml: &Table, slot: &str, given: &Settings) -> Result<Option<String>> {
        let typed = given.get("apiKey").and_then(Value::as_str).map(js::trim);
        if let Some(typed) = typed.filter(|key| !key.is_empty()) {
            return Ok(Some(typed.to_owned()));
        }
        let at = |path: &[&str]| text(get_in(toml, path)).map(js::trim);
        let same = |a: Option<&str>, b: Option<&str>| {
            let plain = |s: Option<&str>| s.unwrap_or("").trim_end_matches('/').to_lowercase();
            plain(a) == plain(b)
        };
        let (provider, url) = (word(given, "provider"), word(given, "baseUrl"));
        let name = match slot {
            "brain" => {
                same(provider, routing(toml, "provider").map(js::trim)).then_some(ENV_PI_API_KEY)
            }
            "decisionModel" => {
                let stored = at(&["jev", "provider"]).unwrap_or("openrouter");
                (at(&["jev", "base_url"]).is_none() && same(provider, Some(stored)))
                    .then(|| at(&["jev", "key_env"]).unwrap_or(DECISION_MODEL_DEFAULT_KEY_ENV))
            }
            "embeddings" => {
                let mut probe = given.clone();
                // Resolving a preset asks for a key; which one does not matter.
                probe.insert("apiKey".into(), json!("-"));
                let probe = resolve_embeddings_provider(Some(&Value::Object(probe)))?;
                let probe = probe.unwrap_or_default();
                match (probe["provider"].as_str(), at(&["embeddings", "provider"])) {
                    (Some("gemini"), Some("gemini")) => Some(GEMINI_KEY_ENV),
                    (Some("openai-compatible"), Some("openai-compatible")) => same(
                        probe["baseUrl"].as_str(),
                        at(&["embeddings", "openai_compatible", "base_url"]),
                    )
                    .then_some(OPENAI_COMPATIBLE_KEY_ENV),
                    _ => None,
                }
            }
            "tts" | "stt" => {
                let wanted = resolve_voice_provider(given);
                let stored = |key: &str| at(&["voice", slot, key]);
                let fits = same(word(&wanted, "provider"), stored("provider"))
                    && same(word(&wanted, "baseUrl"), stored("base_url"));
                stored("key_env").filter(|_| fits)
            }
            _ => {
                return Err(invalid(
                    "slot must be brain, decisionModel, embeddings, tts or stt",
                ))
            }
        };
        // An empty base URL on both sides is the same endpoint only for a
        // provider that has its own.
        let own_endpoint = provider == Some("openai-compatible");
        match name.filter(|_| !own_endpoint || slot == "brain" || url.is_some()) {
            Some(name) => self.secret(name),
            None => Ok(None),
        }
    }

    fn check(&self, slot: &Settings, probes: &mut Probes<'_>) -> Result<Value> {
        let (_, toml) = self.toml()?;
        let kind = word(slot, "slot").unwrap_or("");
        let key = self.key_for(&toml, kind, slot)?.unwrap_or_default();
        self.probe(&toml, kind, slot, &key, probes)
    }

    /// `{ok, detail, models, voices?, dims?}`. `ok` is null when there was
    /// nothing to test yet.
    fn probe(
        &self,
        toml: &Table,
        kind: &str,
        slot: &Settings,
        key: &str,
        probes: &mut Probes<'_>,
    ) -> Result<Value> {
        let provider = word(slot, "provider").unwrap_or("");
        let verdict = |status| match status {
            KeyProbeStatus::Verified => json!(true),
            KeyProbeStatus::Invalid => json!(false),
            KeyProbeStatus::Unverified => Value::Null,
        };
        Ok(match kind {
            "brain" => {
                let id = provider.to_lowercase();
                // The endpoint of a bring-your-own provider is kept, not edited.
                let url = routing(toml, "base_url").filter(|_| {
                    custom_provider_spec(Some(&id)).is_some()
                        && routing(toml, "provider")
                            .is_some_and(|p| js::trim(p).eq_ignore_ascii_case(&id))
                });
                let check = check_provider(&id, key, url, probes.brain)?;
                let models: Vec<&str> = check.models.iter().map(|m| m.model.as_str()).collect();
                json!({"ok": verdict(check.status), "detail": check.detail, "models": models})
            }
            "decisionModel" => {
                let check = check_decision_model(provider, key, probes.decision)?;
                json!({"ok": verdict(check.status), "detail": check.detail, "models": check.models})
            }
            "embeddings" => {
                let mut input = Value::Object(slot.clone());
                input["apiKey"] = json!(key);
                let check = check_embeddings(&input, probes.embeddings)?;
                let ok = match check.status {
                    EmbeddingsCheckStatus::Verified => json!(true),
                    EmbeddingsCheckStatus::Failed => json!(false),
                    EmbeddingsCheckStatus::Unchecked => Value::Null,
                };
                json!({"ok": ok, "detail": check.detail, "models": check.models, "dims": check.dims})
            }
            "tts" | "stt" => {
                let mut input = slot.clone();
                input.insert("modality".into(), json!(kind));
                input.insert("apiKey".into(), json!(key));
                if key.is_empty() {
                    return Ok(
                        json!({"ok": null, "detail": "no key to check", "models": [], "voices": []}),
                    );
                }
                let check = check_voice(&input, probes.voice)?;
                let models = check["models"].as_array().into_iter().flatten();
                json!({
                    "ok": check["ok"], "detail": check["error"].as_str().unwrap_or(""),
                    "models": models.filter_map(|m| m["id"].as_str()).collect::<Vec<_>>(),
                    "voices": check["voices"],
                })
            }
            _ => {
                return Err(invalid(
                    "slot must be brain, decisionModel, embeddings, tts or stt",
                ))
            }
        })
    }

    /// `settings` with the stored keys a slot keeps, once every slot it turns
    /// on has answered.
    fn tested(&self, settings: &Settings, probes: &mut Probes<'_>) -> Result<Settings> {
        let (config, toml) = self.toml()?;
        let mut out = settings.clone();
        let object = |value: Option<&Value>| value.and_then(Value::as_object).cloned();

        if let Some(brain) = object(settings.get("brain")) {
            let chain = brain.get("chain").and_then(Value::as_array);
            for id in chain.into_iter().flatten().filter_map(Value::as_str) {
                let kept = config.harnesses.chain.iter().any(|known| known == id);
                if id != "native" && !kept && !(probes.has_cli)(&config, id) {
                    return Err(invalid(format!("{id} is not installed on this computer")));
                }
            }
            if let Some(native) = object(brain.get("native")) {
                self.test_brain(&toml, &native, probes)?;
            } else if chain.is_some_and(|ids| ids.contains(&json!("native")))
                && routing(&toml, "provider").is_none()
            {
                return Err(invalid("Choose a provider and a model"));
            }
        }

        if let Some(mut slot) = object(settings.get("decisionModel")) {
            let on = ["judge", "router"]
                .iter()
                .any(|consumer| slot.get(*consumer).is_some_and(|v| *v != json!(false)));
            if on && word(&slot, "provider") != Some(PHANTOMOPS_PLATFORM) {
                slot.entry("provider").or_insert(json!("openrouter"));
                self.prove(&toml, "decisionModel", "Decision model", &mut slot, probes)?;
                out.insert("decisionModel".into(), Value::Object(slot));
            }
        }

        if let Some(mut slot) = object(settings.get("embeddings")) {
            if !matches!(word(&slot, "provider"), Some("none" | PHANTOMOPS_PLATFORM)) {
                let check = self.prove(&toml, "embeddings", "Embeddings", &mut slot, probes)?;
                slot.insert("dims".into(), check["dims"].clone());
                out.insert("embeddings".into(), Value::Object(slot));
            }
        }

        if let Some(mut voice) = object(settings.get("voice")) {
            for (kind, label) in [("tts", "Text to speech"), ("stt", "Speech to text")] {
                let Some(mut slot) = object(voice.get(kind)) else {
                    continue;
                };
                let on = slot.get("enabled") == Some(&json!(true));
                if on && word(&slot, "provider") != Some(PHANTOMOPS_PLATFORM) {
                    self.prove(&toml, kind, label, &mut slot, probes)?;
                    let name = format!("PHANTOMBOT_VOICE_{}_API_KEY", kind.to_uppercase());
                    slot.insert("keyEnv".into(), json!(name));
                    voice.insert(kind.into(), Value::Object(slot));
                }
            }
            out.insert("voice".into(), Value::Object(voice));
        }
        Ok(out)
    }

    fn test_brain(&self, toml: &Table, native: &Settings, probes: &mut Probes<'_>) -> Result<()> {
        let (Some(provider), Some(model)) = (word(native, "provider"), word(native, "model"))
        else {
            return Err(invalid("Choose a provider and a model"));
        };
        let id = provider.to_lowercase();
        let key = self.key_for(toml, "brain", native)?.unwrap_or_default();
        if key.is_empty() && !custom_provider_allows_keyless(Some(&id)) {
            return Err(invalid(format!("Enter the {id} token")));
        }
        let check = self.probe(toml, "brain", native, &key, probes)?;
        if check["ok"] == json!(false) {
            let why = check["detail"].as_str().unwrap_or("");
            return Err(invalid(format!("The provider rejected this token ({why})")));
        }
        if uses_auto_routing(Some(&id)) || custom_provider_spec(Some(&id)).is_some() {
            return Ok(());
        }
        // Only what the provider lists right now counts: the shipped list may
        // be older than the model.
        let live = probes.brain.models(&id, &key, None);
        if !live.is_empty() && !live.iter().any(|m| m.model == model) {
            return Err(invalid(format!("{id} does not offer the model '{model}'")));
        }
        Ok(())
    }

    /// Tests one slot with the key it will use and writes that key into it, so
    /// `configure` keeps it. A slot that does not answer is refused.
    fn prove(
        &self,
        toml: &Table,
        kind: &str,
        label: &str,
        slot: &mut Settings,
        probes: &mut Probes<'_>,
    ) -> Result<Value> {
        if word(slot, "model").is_none() {
            return Err(invalid(format!("{label}: choose a model")));
        }
        let key = self.key_for(toml, kind, slot)?;
        let check = self.probe(toml, kind, slot, key.as_deref().unwrap_or(""), probes)?;
        if check["ok"] != json!(true) {
            let why = check["detail"].as_str().unwrap_or("no answer");
            return Err(invalid(format!("{label}: the test failed ({why})")));
        }
        match key.filter(|key| !key.is_empty()) {
            Some(key) => slot.insert("apiKey".into(), json!(key)),
            None => slot.remove("apiKey"),
        };
        Ok(check)
    }
}

/// A string setting, trimmed; `None` unless it says something.
fn word<'s>(settings: &'s Settings, key: &str) -> Option<&'s str> {
    let value = settings.get(key).and_then(Value::as_str).map(js::trim);
    value.filter(|value| !value.is_empty())
}

/// `phantombot __phantom_settings`: one JSON line on stdout, `{ok, value}` or
/// `{ok: false, error: {code, message}}`, and exit 0 for either. Anything else
/// means this phantombot does not know the command.
pub fn settings_main(args: &[String]) -> i32 {
    let mut http = DeadlineVoiceHttp::new();
    let mut probes = Probes::live(&mut http);
    let answer = answer(
        args,
        &mut std::io::stdin().lock(),
        &mut probes,
        &mut LivePlatformFetch,
    );
    let line = match answer {
        Ok(value) => json!({"ok": true, "value": value}),
        Err(e) => json!({"ok": false, "error": {"code": e.code.as_str(), "message": e.message}}),
    };
    let _ = writeln!(std::io::stdout(), "{line}");
    0
}

fn answer(
    args: &[String],
    stdin: &mut dyn Read,
    probes: &mut Probes<'_>,
    fetch: &mut dyn PlatformFetch,
) -> Result<Value> {
    let [action, persona] = args else {
        return Err(invalid("expected get, check or save, and a persona"));
    };
    let config = super::load(None)?;
    if !list_persona_dirs(&config).contains(persona) {
        return Err(super::not_found(persona));
    }
    let files = Files { name: persona };
    if action == "get" {
        return files.settings();
    }
    let mut text = String::new();
    let read = stdin.take(MAX_INPUT_BYTES).read_to_string(&mut text);
    read.map_err(super::internal)?;
    let input = serde_json::from_str::<Settings>(&text);
    let input = input.map_err(|_| invalid("the settings must be a JSON object"))?;
    match action.as_str() {
        "check" => files.check(&input, probes),
        "save" => {
            let tested = files.tested(&input, probes)?;
            files.write_settings(&tested, fetch)?;
            Ok(Value::Null)
        }
        _ => Err(invalid("expected get, check or save")),
    }
}

//! The Embeddings setting (`app/host/desktop/embeddings.ts`).
//!
//! One embeddings provider for EVERY persona of the bundled engine, so its
//! memory search is hybrid (keywords + meaning). Saved once here, written into
//! each persona with `persona.configure({embeddings})`, and into each persona
//! created later.
//!
//! The engine runs no heartbeat, so the notes are embedded from here:
//! [`EmbeddingsSettings::refresh_all`] calls `persona.memory.refresh` for
//! every persona after a save and on a timer. It is incremental, so a quiet
//! persona costs nothing.
//!
//! The key follows the Decision Model's rules, and is reused only for the same
//! provider AND endpoint: a key for one endpoint is never sent to another.

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use futures_util::{
    future::{BoxFuture, Shared},
    FutureExt,
};
use serde::Serialize;
use serde_json::{json, Value};

use super::{
    decision_model::{apply_everywhere, configure},
    is_provider_id, js_len, lock,
    model_sources::Slot,
    open_key, own_endpoint,
    platform_models::PlatformModels,
    positive_integer, read_json, seal_key, strings, trimmed, without_trailing_slashes,
    write_settings, KeyCipher, Log,
};
use crate::{engine_embeddings::GEMINI_EMBEDDING_MODEL, js};

const GEMINI: &str = "gemini";
const MAX_KEY_CHARS: usize = 4096;
const MAX_MODEL_CHARS: usize = 512;
const MAX_URL_CHARS: usize = 2048;

/// What an engine without `embeddings.providers()` offers.
pub fn builtin_providers() -> Value {
    json!([
        {"id": GEMINI, "label": "Google Gemini", "needsBaseUrl": false, "keyOptional": false},
        {"id": "openai-compatible", "label": "OpenAI Compatible", "needsBaseUrl": true, "keyOptional": true},
    ])
}

/// `embeddings.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Stored {
    pub enabled: bool,
    pub provider: String,
    pub base_url: String,
    pub model: String,
    /// 0 when unknown.
    pub dims: u64,
    /// The encrypted key, base64.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

/// The engine validates the id; this only refuses what cannot be one.
fn provider_id(value: &Value) -> Option<&str> {
    value.as_str().filter(|id| is_provider_id(id))
}

/// What a stored key is tied to.
fn endpoint(provider: &str, base_url: &str) -> String {
    if own_endpoint(provider) {
        format!(
            "{provider}|{}",
            without_trailing_slashes(js::trim(base_url))
        )
    } else {
        provider.to_owned()
    }
}

fn default_model(provider: &str) -> &'static str {
    if provider == GEMINI {
        GEMINI_EMBEDDING_MODEL
    } else {
        ""
    }
}

/// Anything at all to a valid stored setting, or `None` (never saved or
/// unreadable).
pub fn normalize_stored(raw: &Value) -> Option<Stored> {
    let enabled = raw["enabled"].as_bool()?;
    let provider = provider_id(&raw["provider"])?;
    let model = raw["model"]
        .as_str()
        .filter(|model| js_len(model) <= MAX_MODEL_CHARS)
        .map(js::trim)
        .filter(|model| !model.is_empty())
        .unwrap_or(default_model(provider));
    if model.is_empty() {
        return None;
    }
    let base_url = raw["baseUrl"].as_str().filter(|_| own_endpoint(provider));
    Some(Stored {
        enabled,
        provider: provider.to_owned(),
        base_url: base_url.unwrap_or("").to_owned(),
        model: model.to_owned(),
        dims: positive_integer(&raw["dims"]).unwrap_or(0),
        key: raw["key"]
            .as_str()
            .filter(|key| !key.is_empty())
            .map(str::to_owned),
    })
}

/// The `persona.configure` payload. Off is provider "none", which keeps the
/// provider blocks. A payload without `apiKey` makes the engine remove any
/// stored one.
pub fn configure_payload(setting: &Stored, key: Option<&str>) -> Value {
    if !setting.enabled {
        return json!({"embeddings": {"provider": "none"}});
    }
    let mut slot = json!({"provider": setting.provider, "model": setting.model});
    if own_endpoint(&setting.provider) {
        slot["baseUrl"] = setting.base_url.as_str().into();
    }
    if setting.dims > 0 {
        slot["dims"] = setting.dims.into();
    }
    if let Some(key) = key {
        slot["apiKey"] = key.into();
    }
    json!({ "embeddings": slot })
}

type Refresh = (tokio::task::AbortHandle, Shared<BoxFuture<'static, ()>>);

pub struct EmbeddingsSettings {
    file: PathBuf,
    platform: PlatformModels,
    cipher: Arc<dyn KeyCipher>,
    log: Log,
    stored: Mutex<Option<Stored>>,
    /// Held by a save, first come first served; `apply_to` waits its turn.
    saving: tokio::sync::Mutex<()>,
    refreshing: Mutex<Option<Refresh>>,
}

impl EmbeddingsSettings {
    pub fn new(
        file: PathBuf,
        platform: PlatformModels,
        cipher: Arc<dyn KeyCipher>,
        log: Log,
    ) -> Arc<Self> {
        let stored = read_json(&file).as_ref().and_then(normalize_stored);
        Arc::new(Self {
            file,
            platform,
            cipher,
            log,
            stored: Mutex::new(stored),
            saving: tokio::sync::Mutex::new(()),
            refreshing: Mutex::new(None),
        })
    }

    fn stored(&self) -> Option<Stored> {
        lock(&self.stored).clone()
    }

    fn key(&self) -> Option<String> {
        open_key(&*self.cipher, self.stored()?.key.as_deref())
    }

    /// The stored setting, only when it is for this provider and endpoint.
    fn stored_for(&self, provider: &str, base_url: &str) -> Option<Stored> {
        self.stored()
            .filter(|s| endpoint(&s.provider, &s.base_url) == endpoint(provider, base_url))
    }

    fn key_for(&self, provider: &str, base_url: &str) -> Option<String> {
        self.stored_for(provider, base_url).and_then(|_| self.key())
    }

    /// The engine's embedding providers; the built-in two on an older engine.
    pub async fn providers(&self) -> Value {
        let Ok(Value::Array(list)) = (self.platform.call)("embeddings.providers", json!({})).await
        else {
            return builtin_providers();
        };
        let list: Vec<Value> = list
            .iter()
            .filter_map(|p| {
                Some(json!({
                    "id": provider_id(&p["id"])?,
                    "label": p["label"].as_str()?,
                    "needsBaseUrl": js::truthy(p.get("needsBaseUrl")),
                    "keyOptional": js::truthy(p.get("keyOptional")),
                }))
            })
            .collect();
        if list.is_empty() {
            builtin_providers()
        } else {
            Value::Array(list)
        }
    }

    /// What the page sees. Never the key.
    pub fn state(&self) -> Value {
        let stored = self.stored();
        let s = stored.as_ref();
        json!({
            "configured": s.is_some(),
            "enabled": s.is_some_and(|s| s.enabled),
            "provider": s.map_or(GEMINI, |s| &s.provider),
            "baseUrl": s.map_or("", |s| &s.base_url),
            "model": s.map_or(GEMINI_EMBEDDING_MODEL, |s| &s.model),
            "dims": s.map_or(0, |s| s.dims),
            "hasKey": self.key().is_some(),
            "canStoreKey": self.cipher.available(),
        })
    }

    /// Lists the provider's embedding models and, with a model, proves it with
    /// a live embed. An empty key uses the stored one for the same endpoint.
    pub async fn check(&self, input: &Value) -> Result<Value, String> {
        let provider = provider_id(&input["provider"]).ok_or("unknown provider")?;
        let own = own_endpoint(provider);
        let base_url = if own { trimmed(input, "baseUrl") } else { "" };
        if js_len(base_url) > MAX_URL_CHARS {
            return Err("base URL too long".into());
        }
        let typed = trimmed(input, "apiKey");
        if js_len(typed) > MAX_KEY_CHARS {
            return Err("key too long".into());
        }
        let model = trimmed(input, "model");
        if js_len(model) > MAX_MODEL_CHARS {
            return Err("model too long".into());
        }
        if own && base_url.is_empty() {
            return Ok(
                json!({"status": "unchecked", "detail": "enter the base URL", "models": []}),
            );
        }
        let key = match typed {
            "" => self.key_for(provider, base_url),
            typed => Some(typed.to_owned()),
        };
        let mut params = json!({"provider": provider});
        for (name, value) in [
            ("baseUrl", base_url),
            ("apiKey", key.as_deref().unwrap_or("")),
            ("model", model),
        ] {
            if !value.is_empty() {
                params[name] = value.into();
            }
        }
        let answer = (self.platform.call)("embeddings.check", params)
            .await
            .map_err(|error| error.message)?;
        let status = answer["status"]
            .as_str()
            .filter(|status| matches!(*status, "verified" | "failed"))
            .unwrap_or("unchecked");
        let mut check = json!({
            "status": status,
            "detail": answer["detail"].as_str().unwrap_or(""),
            "models": strings(&answer["models"]),
        });
        if let Some(dims) = positive_integer(&answer["dims"]) {
            check["dims"] = dims.into();
        }
        Ok(check)
    }

    /// Saves, then writes the setting into every persona one after another
    /// (`configure` restarts a running channel). Turning it on needs a live
    /// embed with the chosen model first: a failed one saves nothing.
    pub async fn save(self: &Arc<Self>, input: &Value) -> Value {
        let _turn = self.saving.lock().await;
        match self.save_now(input).await {
            Ok((applied, failed)) => json!({
                "ok": true, "state": self.state(), "applied": applied, "failed": failed,
            }),
            Err(error) => json!({"ok": false, "error": error, "state": self.state()}),
        }
    }

    async fn save_now(self: &Arc<Self>, input: &Value) -> Result<(usize, Vec<Value>), String> {
        let enabled = input["enabled"]
            .as_bool()
            .ok_or("enabled must be true or false")?;
        let provider = provider_id(&input["provider"]).ok_or("Choose a provider")?;
        let own = own_endpoint(provider);
        let base_url = if own {
            without_trailing_slashes(trimmed(input, "baseUrl"))
        } else {
            ""
        };
        if js_len(base_url) > MAX_URL_CHARS {
            return Err("That base URL is too long".into());
        }
        let model = match trimmed(input, "model") {
            "" => default_model(provider),
            model => model,
        };
        if model.is_empty() || js_len(model) > MAX_MODEL_CHARS {
            return Err("Choose a model".into());
        }
        let typed = trimmed(input, "apiKey");
        if js_len(typed) > MAX_KEY_CHARS {
            return Err("That key is too long".into());
        }
        let key = match typed {
            "" => self.key_for(provider, base_url),
            typed => Some(typed.to_owned()),
        };

        let mut dims = self
            .stored_for(provider, base_url)
            .filter(|stored| stored.model == model)
            .map_or(0, |stored| stored.dims);
        if enabled {
            if !own && key.is_none() {
                return Err("Enter an API key".into());
            }
            if own && base_url.is_empty() {
                return Err("Enter the base URL".into());
            }
            let verdict = self
                .check(&json!({
                    "provider": provider, "baseUrl": base_url, "apiKey": key, "model": model,
                }))
                .await
                .map_err(|error| format!("Could not check the model: {error}"))?;
            if verdict["status"] != "verified" {
                let detail = verdict["detail"].as_str().unwrap_or("");
                return Err(format!("The model did not embed ({detail})"));
            }
            dims = verdict["dims"].as_u64().unwrap_or(0);
        }

        // Persist BEFORE applying: a persona created while this runs inherits it.
        let next = Stored {
            enabled,
            provider: provider.to_owned(),
            base_url: base_url.to_owned(),
            model: model.to_owned(),
            dims,
            key: key.as_deref().and_then(|key| seal_key(&*self.cipher, key)),
        };
        write_settings(&self.file, &next).map_err(|error| format!("Could not save: {error}"))?;
        let config = configure_payload(&next, key.as_deref());
        *lock(&self.stored) = Some(next);
        let result = apply_everywhere(&self.platform, Slot::Embeddings, &config).await?;
        // Embed the notes now, in the background: a large memory takes a
        // while, and the save itself is done.
        if enabled {
            drop(self.refresh_all());
        }
        Ok(result)
    }

    /// The saved setting for a phantom of the installed phantombot. `None`
    /// when nothing is set up here, or its key is not kept.
    pub fn payload(&self) -> Option<Value> {
        let (stored, key) = (self.stored()?, self.key());
        let usable = !stored.enabled || own_endpoint(&stored.provider) || key.is_some();
        usable.then(|| configure_payload(&stored, key.as_deref()))
    }

    /// Gives a newly created persona the saved setting. A failure is logged
    /// and the persona keeps keyword-only search.
    pub async fn apply_to(&self, persona: &str) {
        drop(self.saving.lock().await);
        let Some(stored) = self.stored() else {
            return;
        };
        if self.platform.sources.owns(persona, Slot::Embeddings)
            || self.platform.is_platform_persona(persona).await
        {
            return;
        }
        let key = self.key();
        if stored.enabled && !own_endpoint(&stored.provider) && key.is_none() {
            (self.log)(&format!(
                "embeddings: {persona} not configured (no stored key)"
            ));
            return;
        }
        let config = configure_payload(&stored, key.as_deref());
        if let Err(error) = configure(&self.platform, persona, &config).await {
            (self.log)(&format!("embeddings: {persona} failed: {error}"));
        }
    }

    /// Embeds changed notes of every persona, one at a time, on its own task.
    /// The returned future only waits for it. A refresh already running is
    /// joined, not doubled. Off: nothing.
    pub fn refresh_all(self: &Arc<Self>) -> Shared<BoxFuture<'static, ()>> {
        let shared = self.stored().is_some_and(|stored| stored.enabled);
        if !shared && !self.platform.sources.any_own(Slot::Embeddings) {
            return std::future::ready(()).boxed().shared();
        }
        let mut refreshing = lock(&self.refreshing);
        if let Some((task, done)) = &*refreshing {
            if !task.is_finished() {
                return done.clone();
            }
        }
        let settings = Arc::clone(self);
        let task = tokio::spawn(async move { settings.refresh_now().await });
        let handle = task.abort_handle();
        let done = task.map(drop).boxed().shared();
        *refreshing = Some((handle, done.clone()));
        done
    }

    /// Embeds one phantom's notes now, on its own task.
    pub fn refresh_one(self: &Arc<Self>, persona: &str) {
        let (settings, persona) = (Arc::clone(self), persona.to_owned());
        tokio::spawn(async move { settings.refresh_persona(&persona).await });
    }

    async fn refresh_now(&self) {
        let personas = (self.platform.call)("personas.list", json!({})).await;
        for persona in strings(&personas.unwrap_or_default()) {
            self.refresh_persona(&persona).await;
        }
    }

    async fn refresh_persona(&self, persona: &str) {
        {
            let params = json!({"persona": persona});
            match (self.platform.call)("persona.memory.refresh", params).await {
                Err(error) => (self.log)(&format!(
                    "embeddings: refresh {persona} failed: {}",
                    error.message
                )),
                Ok(report) if js::truthy(report.get("error")) => (self.log)(&format!(
                    "embeddings: refresh {persona}: {}",
                    js::to_string(report.get("error"))
                )),
                Ok(_) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::test_support::{cipher, no_keystore, read, FakeEngine};
    use std::path::Path;

    const URL: &str = "http://localhost:11434/v1";

    fn engine() -> Arc<FakeEngine> {
        FakeEngine::new(&[("aria", "openrouter"), ("bob", "openrouter")])
    }

    fn file(dir: &Path) -> PathBuf {
        dir.join("embeddings.json")
    }

    fn open(dir: &Path, engine: &Arc<FakeEngine>) -> Arc<EmbeddingsSettings> {
        EmbeddingsSettings::new(file(dir), engine.platform_models(), cipher(), engine.log())
    }

    fn local(enabled: bool, key: &str) -> Value {
        json!({
            "enabled": enabled, "provider": "openai-compatible", "baseUrl": URL,
            "model": "bge-m3", "apiKey": key,
        })
    }

    fn gemini(key: &str) -> Value {
        json!({"enabled": true, "provider": "gemini", "apiKey": key})
    }

    #[tokio::test]
    async fn starts_unconfigured() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), engine());
        let settings = open(dir.path(), &engine);
        assert_eq!(
            settings.state(),
            json!({
                "configured": false, "enabled": false, "provider": "gemini", "baseUrl": "",
                "model": "gemini-embedding-001", "dims": 0, "hasKey": false, "canStoreKey": true,
            })
        );
        settings.apply_to("new").await;
        settings.refresh_all().await;
        assert!(engine.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn turning_it_on_proves_the_model_configures_everyone_and_embeds_their_notes() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), engine());
        let settings = open(dir.path(), &engine);
        let saved = settings.save(&local(true, "sk-1")).await;
        assert_eq!(saved["ok"], true);
        assert_eq!(
            engine.asked("embeddings.check"),
            [json!({
                "provider": "openai-compatible", "baseUrl": URL, "apiKey": "sk-1", "model": "bge-m3",
            })]
        );
        let config = json!({"embeddings": {
            "provider": "openai-compatible", "baseUrl": URL, "model": "bge-m3", "dims": 768,
            "apiKey": "sk-1",
        }});
        assert_eq!(
            engine.configures(),
            [("aria".into(), config.clone()), ("bob".into(), config)]
        );
        settings.refresh_all().await;
        assert_eq!(
            engine.asked("persona.memory.refresh"),
            [json!({"persona": "aria"}), json!({"persona": "bob"})]
        );
        assert!(!read(&file(dir.path())).contains("sk-1"));
        assert_eq!(settings.state()["dims"], 768);
        assert_eq!(settings.state()["hasKey"], true);
    }

    #[tokio::test]
    async fn a_model_that_does_not_embed_saves_nothing() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), engine());
        engine.script(|method, _| {
            (method == "embeddings.check")
                .then(|| Ok(json!({"status": "failed", "detail": "HTTP 401"})))
        });
        let settings = open(dir.path(), &engine);
        let saved = settings.save(&local(true, "bad")).await;
        assert_eq!(saved["error"], "The model did not embed (HTTP 401)");
        assert!(engine.configures().is_empty());
        assert_eq!(settings.state()["configured"], false);
    }

    #[tokio::test]
    async fn a_stored_key_is_reused_for_the_same_provider_and_endpoint_only() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), engine());
        let settings = open(dir.path(), &engine);
        assert_eq!(
            settings.save(&gemini("")).await["error"],
            "Enter an API key"
        );
        assert_eq!(settings.save(&gemini("g-1")).await["ok"], true);
        engine.clear();
        assert_eq!(settings.save(&gemini("")).await["ok"], true);
        assert_eq!(
            engine.asked("embeddings.check"),
            [json!({"provider": "gemini", "apiKey": "g-1", "model": "gemini-embedding-001"})]
        );
        // Another endpoint never gets the Gemini key.
        engine.clear();
        assert_eq!(settings.save(&local(true, "")).await["ok"], true);
        assert!(engine.asked("embeddings.check")[0].get("apiKey").is_none());
        assert!(engine.last_config()["embeddings"].get("apiKey").is_none());

        settings.save(&local(true, "sk-local")).await;
        engine.clear();
        for url in ["https://evil.example/v1", "http://localhost:11434/v1/"] {
            let form = json!({"provider": "openai-compatible", "baseUrl": url});
            settings.check(&form).await.unwrap();
        }
        let checks = engine.asked("embeddings.check");
        assert!(checks[0].get("apiKey").is_none());
        assert_eq!(checks[1]["apiKey"], "sk-local");
    }

    #[tokio::test]
    async fn off_writes_provider_none_keeps_the_key_and_embeds_nothing() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), engine());
        let settings = open(dir.path(), &engine);
        settings.save(&local(true, "sk-1")).await;
        settings.refresh_all().await;
        engine.clear();
        assert_eq!(settings.save(&local(false, "")).await["ok"], true);
        assert!(engine.asked("embeddings.check").is_empty());
        assert_eq!(
            engine.last_config(),
            json!({"embeddings": {"provider": "none"}})
        );
        settings.refresh_all().await;
        assert!(engine.asked("persona.memory.refresh").is_empty());
        assert_eq!(settings.state()["hasKey"], true);
        assert_eq!(settings.state()["dims"], 768);
    }

    #[tokio::test]
    async fn refresh_all_joins_a_refresh_already_running_and_logs_failures() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), engine());
        let settings = open(dir.path(), &engine);
        settings.save(&local(true, "sk-1")).await;
        settings.refresh_all().await;
        engine.clear();
        tokio::join!(settings.refresh_all(), settings.refresh_all());
        assert_eq!(engine.asked("persona.memory.refresh").len(), 2);

        engine.script(|method, params| {
            (method == "persona.memory.refresh").then(|| {
                if params["persona"] == "aria" {
                    Err(crate::desktop::CallError::new("engine", "locked"))
                } else {
                    Ok(json!({"error": "HTTP 429"}))
                }
            })
        });
        settings.refresh_all().await;
        assert_eq!(
            *engine.logs.lock().unwrap(),
            [
                "embeddings: refresh aria failed: locked",
                "embeddings: refresh bob: HTTP 429"
            ]
        );
    }

    #[tokio::test]
    async fn without_a_keystore_the_key_is_used_but_never_written() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), engine());
        let settings = EmbeddingsSettings::new(
            file(dir.path()),
            engine.platform_models(),
            no_keystore(),
            engine.log(),
        );
        settings.save(&local(true, "sk-1")).await;
        assert_eq!(engine.last_config()["embeddings"]["apiKey"], "sk-1");
        assert!(!read(&file(dir.path())).contains("key"));
        assert_eq!(settings.state()["canStoreKey"], false);
        // A bring-your-own endpoint may need no key, so a new persona still
        // gets it; Gemini cannot work without one.
        engine.clear();
        settings.apply_to("cara").await;
        assert_eq!(engine.configured(), ["cara"]);
        settings.save(&gemini("g-1")).await;
        engine.clear();
        settings.apply_to("dave").await;
        assert!(engine.configures().is_empty());
        assert!(engine.logs.lock().unwrap()[0].contains("no stored key"));
    }

    /// Written by the TypeScript host with the app key `[7; 32]`.
    #[tokio::test]
    async fn opens_the_file_the_typescript_host_wrote() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), engine());
        let written = r#"{
  "enabled": true,
  "provider": "openai-compatible",
  "baseUrl": "http://localhost:11434/v1",
  "model": "bge-m3",
  "dims": 768,
  "key": "AbkXa+oERw7ywue59CDZuSClDPZHtfY45dYcNNApLLng6bw="
}
"#;
        std::fs::write(file(dir.path()), written).unwrap();
        let settings = EmbeddingsSettings::new(
            file(dir.path()),
            engine.platform_models(),
            Arc::new(crate::desktop::cipher::AppKeyCipher::new(Some(&[7; 32]))),
            engine.log(),
        );
        settings.apply_to("cara").await;
        assert_eq!(
            engine.last_config(),
            json!({"embeddings": {
                "provider": "openai-compatible", "baseUrl": URL, "model": "bge-m3", "dims": 768,
                "apiKey": "sk-emb",
            }})
        );
        let stored = settings.stored().unwrap();
        write_settings(&file(dir.path()), &stored).unwrap();
        assert_eq!(read(&file(dir.path())), written);
    }

    #[tokio::test]
    async fn providers_come_from_the_engine_or_fall_back_to_the_built_in_two() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), engine());
        let settings = open(dir.path(), &engine);
        assert_eq!(settings.providers().await, builtin_providers());
        engine.script(|method, _| {
            (method == "embeddings.providers").then(|| {
                Ok(json!([
                    {"id": "openai", "label": "OpenAI", "keyOptional": false, "transport": {}},
                    {"id": "Bad Id", "label": "x"}, {"id": "nolabel"}, null,
                ]))
            })
        });
        assert_eq!(
            settings.providers().await,
            json!([{"id": "openai", "label": "OpenAI", "needsBaseUrl": false, "keyOptional": false}])
        );
    }

    #[tokio::test]
    async fn a_phantomops_persona_is_skipped() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), FakeEngine::with_ops());
        let settings = open(dir.path(), &engine);
        settings.save(&gemini("g-1")).await;
        settings.apply_to("ops").await;
        assert_eq!(engine.configured(), ["plain"]);
    }

    #[test]
    fn a_preset_provider_is_sent_as_itself_with_no_base_url() {
        let stored = normalize_stored(&json!({
            "enabled": true, "provider": "openai", "baseUrl": "https://evil.example/v1",
            "model": "text-embedding-3-small", "dims": 1536,
        }))
        .unwrap();
        assert_eq!(stored.base_url, "");
        assert_eq!(
            configure_payload(&stored, Some("sk-1")),
            json!({"embeddings": {
                "provider": "openai", "apiKey": "sk-1", "model": "text-embedding-3-small", "dims": 1536,
            }})
        );
    }

    #[test]
    fn rejects_junk_and_fills_the_gemini_default_model() {
        for junk in [
            Value::Null,
            json!({"enabled": true, "provider": "cohere"}),
            json!({"enabled": true, "provider": "Not An Id!", "model": "m"}),
            json!({"enabled": true, "provider": "openai-compatible", "baseUrl": "x"}),
        ] {
            assert_eq!(normalize_stored(&junk), None, "{junk}");
        }
        let gemini = json!({"enabled": true, "provider": "gemini", "dims": 1.5});
        let gemini = normalize_stored(&gemini).unwrap();
        assert_eq!(
            (gemini.model.as_str(), gemini.dims),
            ("gemini-embedding-001", 0)
        );
    }
}

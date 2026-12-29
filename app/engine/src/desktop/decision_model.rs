//! The Decision Model setting (`app/host/desktop/decisionModel.ts`, issue
//! #449).
//!
//! One decision model (e.g. TypeSafe Jev) for EVERY persona of the bundled
//! engine: saved once here, written into each persona with
//! `persona.configure({decisionModel})`, and into each persona created later.
//!
//! The key lives here, encrypted with the app's [`KeyCipher`]. The page types
//! it once and only ever learns `hasKey` afterwards. Each persona keeps its
//! own copy in its encrypted vault. Without an OS keystore the key is not kept
//! here at all: personas that exist get it, one created later gets nothing
//! until it is entered again.

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use serde::Serialize;
use serde_json::{json, Value};

use super::{
    js_len, lock, model_sources::Slot, open_key, platform_models::PlatformModels, read_json,
    seal_key, strings, trimmed, write_settings, KeyCipher, Log,
};
use crate::js;

pub const PROVIDERS: [&str; 2] = ["openrouter", "typesafe"];
pub const DEFAULT_DECISION_MODEL: &str = "typesafe/jev-1.13";
const MAX_KEY_CHARS: usize = 4096;
const MAX_MODEL_CHARS: usize = 200;

/// `decision-model.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Stored {
    pub enabled: bool,
    pub provider: String,
    pub model: String,
    /// The encrypted key, base64.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

fn known_provider(value: &Value) -> Option<&'static str> {
    PROVIDERS.into_iter().find(|id| value == id)
}

/// Anything at all to a valid stored setting, or `None` (never saved or
/// unreadable).
pub fn normalize_stored(raw: &Value) -> Option<Stored> {
    let model = raw["model"]
        .as_str()
        .filter(|model| !js::trim(model).is_empty() && js_len(model) <= MAX_MODEL_CHARS);
    Some(Stored {
        enabled: raw["enabled"].as_bool()?,
        provider: known_provider(&raw["provider"])?.to_owned(),
        model: js::trim(model.unwrap_or(DEFAULT_DECISION_MODEL)).to_owned(),
        key: raw["key"]
            .as_str()
            .filter(|key| !key.is_empty())
            .map(str::to_owned),
    })
}

/// The `persona.configure` payload for a setting. Off keeps provider, model
/// and key.
pub fn configure_payload(enabled: bool, provider: &str, model: &str, key: Option<&str>) -> Value {
    if !enabled {
        return json!({"decisionModel": {"judge": false, "router": false}});
    }
    let mut slot = json!({"provider": provider, "model": model, "judge": true, "router": true});
    if let Some(key) = key {
        slot["apiKey"] = key.into();
    }
    json!({ "decisionModel": slot })
}

pub struct DecisionModelSettings {
    file: PathBuf,
    platform: PlatformModels,
    cipher: Arc<dyn KeyCipher>,
    log: Log,
    stored: Mutex<Option<Stored>>,
    /// Held by a save, first come first served; `apply_to` waits its turn.
    saving: tokio::sync::Mutex<()>,
}

impl DecisionModelSettings {
    pub fn new(
        file: PathBuf,
        platform: PlatformModels,
        cipher: Arc<dyn KeyCipher>,
        log: Log,
    ) -> Self {
        let stored = read_json(&file).as_ref().and_then(normalize_stored);
        Self {
            file,
            platform,
            cipher,
            log,
            stored: Mutex::new(stored),
            saving: tokio::sync::Mutex::new(()),
        }
    }

    fn stored(&self) -> Option<Stored> {
        lock(&self.stored).clone()
    }

    fn key(&self) -> Option<String> {
        open_key(&*self.cipher, self.stored()?.key.as_deref())
    }

    /// The stored key, only for the provider it belongs to.
    fn key_for(&self, provider: &str) -> Option<String> {
        self.stored()
            .filter(|stored| stored.provider == provider)
            .and_then(|_| self.key())
    }

    /// What the page sees. Never the key. `configured` is false until the
    /// first save: new personas are left alone.
    pub fn state(&self) -> Value {
        let stored = self.stored();
        let s = stored.as_ref();
        json!({
            "configured": s.is_some(),
            "enabled": s.is_some_and(|s| s.enabled),
            "provider": s.map_or(PROVIDERS[0], |s| &s.provider),
            "model": s.map_or(DEFAULT_DECISION_MODEL, |s| &s.model),
            "hasKey": self.key().is_some(),
            "canStoreKey": self.cipher.available(),
        })
    }

    /// Checks a key and lists the provider's decision models. An empty key
    /// uses the stored one when it belongs to the same provider.
    pub async fn check(&self, provider: &Value, api_key: &Value) -> Result<Value, String> {
        let provider = known_provider(provider).ok_or("unknown provider")?;
        let typed = js::trim(api_key.as_str().unwrap_or(""));
        if js_len(typed) > MAX_KEY_CHARS {
            return Err("key too long".into());
        }
        let key = match typed {
            "" => self.key_for(provider),
            typed => Some(typed.to_owned()),
        };
        let Some(key) = key else {
            return Ok(json!({"status": "unverified", "detail": "no key to check", "models": []}));
        };
        let answer = (self.platform.call)(
            "decisionModels.check",
            json!({"provider": provider, "apiKey": key}),
        )
        .await
        .map_err(|error| error.message)?;
        let status = answer["status"]
            .as_str()
            .filter(|status| matches!(*status, "verified" | "invalid"))
            .unwrap_or("unverified");
        Ok(json!({
            "status": status,
            "detail": answer["detail"].as_str().unwrap_or(""),
            "models": strings(&answer["models"]),
        }))
    }

    /// Saves, then writes the setting into every persona, one after another
    /// (`configure` restarts a running channel, so N personas = N restarts).
    /// A new key is checked first: a rejected key saves nothing.
    pub async fn save(&self, input: &Value) -> Value {
        let _turn = self.saving.lock().await;
        match self.save_now(input).await {
            Ok((applied, failed)) => json!({
                "ok": true, "state": self.state(), "applied": applied, "failed": failed,
            }),
            Err(error) => json!({"ok": false, "error": error, "state": self.state()}),
        }
    }

    async fn save_now(&self, input: &Value) -> Result<(usize, Vec<Value>), String> {
        let enabled = input["enabled"]
            .as_bool()
            .ok_or("enabled must be true or false")?;
        let provider = known_provider(&input["provider"]).ok_or("Choose OpenRouter or TypeSafe")?;
        let model = trimmed(input, "model");
        if model.is_empty() || js_len(model) > MAX_MODEL_CHARS {
            return Err("Choose a model".into());
        }
        let typed = trimmed(input, "apiKey");
        if js_len(typed) > MAX_KEY_CHARS {
            return Err("That key is too long".into());
        }
        let key = match typed {
            "" => self.key_for(provider),
            typed => Some(typed.to_owned()),
        };
        if enabled && key.is_none() {
            return Err("Enter an API key".into());
        }

        // Switching it on tests the key in use (typed or stored) live; a typed
        // key is tested even when switching off, so a bad one is never stored.
        if enabled || !typed.is_empty() {
            let verdict = self
                .check(&json!(provider), &json!(key))
                .await
                .map_err(|error| format!("Could not check the key: {error}"))?;
            let detail = verdict["detail"].as_str().unwrap_or("");
            if verdict["status"] == "invalid" {
                return Err(format!("Key rejected ({detail})"));
            }
            if enabled && verdict["status"] != "verified" {
                return Err(format!("Could not confirm the key works ({detail})"));
            }
        }

        // Persist BEFORE applying: a persona created while this runs inherits
        // the new setting through `apply_to`.
        let next = Stored {
            enabled,
            provider: provider.to_owned(),
            model: model.to_owned(),
            key: key.as_deref().and_then(|key| seal_key(&*self.cipher, key)),
        };
        write_settings(&self.file, &next).map_err(|error| format!("Could not save: {error}"))?;
        *lock(&self.stored) = Some(next);
        let config = configure_payload(enabled, provider, model, key.as_deref());
        apply_everywhere(&self.platform, Slot::DecisionModel, &config).await
    }

    /// The saved setting for a phantom of the installed phantombot. `None`
    /// when nothing is set up here, or its key is not kept.
    pub fn payload(&self) -> Option<Value> {
        let (stored, key) = (self.stored()?, self.key());
        let usable = !stored.enabled || key.is_some();
        usable.then(|| {
            configure_payload(
                stored.enabled,
                &stored.provider,
                &stored.model,
                key.as_deref(),
            )
        })
    }

    /// Gives a newly created persona the saved setting. A failure is logged
    /// and the persona keeps the engine default (no decision model).
    pub async fn apply_to(&self, persona: &str) {
        drop(self.saving.lock().await);
        let Some(stored) = self.stored() else {
            return;
        };
        if self.platform.sources.owns(persona, Slot::DecisionModel)
            || self.platform.is_platform_persona(persona).await
        {
            return;
        }
        let key = self.key();
        if stored.enabled && key.is_none() {
            (self.log)(&format!(
                "decision model: {persona} not configured (no stored key)"
            ));
            return;
        }
        let config = configure_payload(
            stored.enabled,
            &stored.provider,
            &stored.model,
            key.as_deref(),
        );
        if let Err(error) = configure(&self.platform, persona, &config).await {
            (self.log)(&format!("decision model: {persona} failed: {error}"));
        }
    }
}

pub(super) async fn configure(
    platform: &PlatformModels,
    persona: &str,
    config: &Value,
) -> Result<(), String> {
    let params = json!({"persona": persona, "config": config});
    match (platform.call)("persona.configure", params).await {
        Ok(_) => Ok(()),
        Err(error) => Err(error.message),
    }
}

/// Writes an app-wide setting into every persona except the PhantomOps ones,
/// which take their models from their server, and those with their own. Returns how many took it, and
/// `{persona, error}` for each that did not.
pub(super) async fn apply_everywhere(
    platform: &PlatformModels,
    slot: Slot,
    config: &Value,
) -> Result<(usize, Vec<Value>), String> {
    let names = (platform.call)("personas.list", json!({}))
        .await
        .map_err(|error| format!("Saved, but could not list personas: {}", error.message))?;
    let names = strings(&names);
    let skip = platform.personas(&names).await;
    let keeps_own = |name: &str| platform.sources.owns(name, slot);
    let (mut applied, mut failed) = (0, Vec::new());
    for persona in names
        .iter()
        .filter(|name| !skip.contains(*name) && !keeps_own(name))
    {
        match configure(platform, persona, config).await {
            Ok(()) => applied += 1,
            Err(error) => failed.push(json!({"persona": persona, "error": error})),
        }
    }
    Ok((applied, failed))
}

/// The persona a successful `personas.create` made: it inherits the saved
/// settings before the page's next call, so it costs no extra channel restart.
pub fn created_persona<'a>(method: &str, params: &'a Value, ok: bool) -> Option<&'a str> {
    if method != "personas.create" || !ok {
        return None;
    }
    params["persona"].as_str()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::test_support::{cipher, no_keystore, read, FakeEngine};
    use std::path::Path;

    const MODEL: &str = DEFAULT_DECISION_MODEL;

    fn engine() -> Arc<FakeEngine> {
        FakeEngine::new(&[("aria", "openrouter"), ("bob", "openrouter")])
    }

    fn file(dir: &Path) -> PathBuf {
        dir.join("decision-model.json")
    }

    fn open(dir: &Path, engine: &Arc<FakeEngine>) -> DecisionModelSettings {
        DecisionModelSettings::new(file(dir), engine.platform_models(), cipher(), engine.log())
    }

    fn on(key: &str) -> Value {
        json!({"decisionModel": {
            "provider": "openrouter", "model": MODEL, "apiKey": key, "judge": true, "router": true,
        }})
    }

    fn off() -> Value {
        json!({"decisionModel": {"judge": false, "router": false}})
    }

    fn form(enabled: bool, key: &str) -> Value {
        json!({"enabled": enabled, "provider": "openrouter", "model": MODEL, "apiKey": key})
    }

    fn both(config: Value) -> Vec<(String, Value)> {
        vec![("aria".into(), config.clone()), ("bob".into(), config)]
    }

    #[test]
    fn the_payload_carries_everything_when_on_and_only_the_switches_when_off() {
        assert_eq!(
            configure_payload(true, "openrouter", MODEL, Some("sk-or-1")),
            on("sk-or-1")
        );
        assert_eq!(
            configure_payload(true, "typesafe", "m", None),
            json!({"decisionModel": {"provider": "typesafe", "model": "m", "judge": true, "router": true}})
        );
        assert_eq!(configure_payload(false, "typesafe", "m", Some("k")), off());
    }

    #[tokio::test]
    async fn starts_unconfigured_and_leaves_new_personas_alone() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), engine());
        let settings = open(dir.path(), &engine);
        assert_eq!(
            settings.state(),
            json!({
                "configured": false, "enabled": false, "provider": "openrouter",
                "model": MODEL, "hasKey": false, "canStoreKey": true,
            })
        );
        settings.apply_to("new").await;
        assert!(engine.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn save_checks_the_key_then_applies_the_payload_to_every_persona() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), engine());
        let settings = open(dir.path(), &engine);
        let saved = settings.save(&form(true, " sk-or-1 ")).await;
        assert_eq!(
            saved,
            json!({"ok": true, "applied": 2, "failed": [], "state": {
                "configured": true, "enabled": true, "provider": "openrouter",
                "model": MODEL, "hasKey": true, "canStoreKey": true,
            }})
        );
        assert_eq!(engine.configures(), both(on("sk-or-1")));
        assert_eq!(
            engine.calls.lock().unwrap()[0],
            (
                "decisionModels.check".into(),
                json!({"provider": "openrouter", "apiKey": "sk-or-1"})
            )
        );
        assert!(!read(&file(dir.path())).contains("sk-or-1"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(file(dir.path())).unwrap().permissions();
            assert_eq!(mode.mode() & 0o777, 0o600);
        }
    }

    #[tokio::test]
    async fn a_rejected_or_unconfirmed_key_saves_nothing_and_configures_nobody() {
        for (status, error) in [
            ("invalid", "Key rejected (HTTP 401)"),
            ("odd", "Could not confirm the key works (HTTP 401)"),
        ] {
            let (dir, engine) = (tempfile::tempdir().unwrap(), engine());
            engine.script(move |method, _| {
                (method == "decisionModels.check")
                    .then(|| Ok(json!({"status": status, "detail": "HTTP 401"})))
            });
            let settings = open(dir.path(), &engine);
            let saved = settings.save(&form(true, "bad")).await;
            assert_eq!(
                (&saved["ok"], &saved["error"]),
                (&json!(false), &json!(error))
            );
            assert!(engine.configures().is_empty());
            assert!(!file(dir.path()).exists());
            assert_eq!(settings.state()["configured"], false);
        }
    }

    #[tokio::test]
    async fn off_keeps_provider_model_and_key_and_on_again_tests_the_stored_key() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), engine());
        let settings = open(dir.path(), &engine);
        settings.save(&form(true, "sk-or-1")).await;
        engine.clear();
        settings.save(&form(false, "")).await;
        assert_eq!(engine.configures(), both(off()));
        assert!(engine.asked("decisionModels.check").is_empty());
        assert_eq!(settings.state()["enabled"], false);
        assert_eq!(settings.state()["hasKey"], true);

        engine.clear();
        settings.save(&form(true, "")).await;
        assert_eq!(engine.configures(), both(on("sk-or-1")));
        assert_eq!(
            engine.asked("decisionModels.check"),
            [json!({"provider": "openrouter", "apiKey": "sk-or-1"})]
        );

        engine.clear();
        engine.refuse("decisionModels.check", None, "offline");
        let refused = settings.save(&form(true, "")).await;
        assert_eq!(refused["error"], "Could not check the key: offline");
        assert!(engine.configures().is_empty());
    }

    #[tokio::test]
    async fn the_old_providers_key_is_never_sent_to_a_new_provider() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), engine());
        let settings = open(dir.path(), &engine);
        settings.save(&form(true, "sk-or-1")).await;
        engine.clear();
        let switched = json!({"enabled": true, "provider": "typesafe", "model": MODEL});
        assert_eq!(settings.save(&switched).await["error"], "Enter an API key");
        assert_eq!(
            settings
                .check(&json!("typesafe"), &json!(""))
                .await
                .unwrap(),
            json!({"status": "unverified", "detail": "no key to check", "models": []})
        );
        assert!(engine.calls.lock().unwrap().is_empty());

        let checked = settings.check(&json!("openrouter"), &Value::Null).await;
        assert_eq!(
            checked.unwrap()["models"],
            json!(["typesafe/jev-1.13", "liquid/d1"])
        );
        assert_eq!(engine.asked("decisionModels.check")[0]["apiKey"], "sk-or-1");
        assert_eq!(
            settings.check(&json!("custom"), &json!("k")).await,
            Err("unknown provider".into())
        );
    }

    #[tokio::test]
    async fn a_persona_created_later_inherits_the_setting_even_after_a_restart() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), engine());
        open(dir.path(), &engine).save(&form(true, "sk-or-1")).await;
        engine.clear();
        let again = open(dir.path(), &engine);
        again.apply_to("carol").await;
        assert_eq!(engine.configures(), [("carol".into(), on("sk-or-1"))]);
        again.save(&form(false, "")).await;
        engine.clear();
        again.apply_to("dave").await;
        assert_eq!(engine.configures(), [("dave".into(), off())]);
    }

    /// Written by the TypeScript host with the app key `[7; 32]`.
    #[tokio::test]
    async fn opens_the_file_the_typescript_host_wrote() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), engine());
        let written = r#"{
  "enabled": true,
  "provider": "openrouter",
  "model": "typesafe/jev-1.13",
  "key": "AecxCrelKCRsvpIkwkinW7698TtczBAHFQmh+6j/yqCYxa5XMQ=="
}
"#;
        std::fs::write(file(dir.path()), written).unwrap();
        let cipher = Arc::new(crate::desktop::cipher::AppKeyCipher::new(Some(&[7; 32])));
        let settings = DecisionModelSettings::new(
            file(dir.path()),
            engine.platform_models(),
            cipher,
            engine.log(),
        );
        assert_eq!(settings.state()["hasKey"], true);
        settings.apply_to("erin").await;
        assert_eq!(engine.configures(), [("erin".into(), on("sk-dm-é"))]);
        // And what is written back has the same layout.
        let stored = settings.stored().unwrap();
        write_settings(&file(dir.path()), &stored).unwrap();
        assert_eq!(read(&file(dir.path())), written);
    }

    #[tokio::test]
    async fn without_a_keystore_the_key_is_used_but_never_stored() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), engine());
        let settings = DecisionModelSettings::new(
            file(dir.path()),
            engine.platform_models(),
            no_keystore(),
            engine.log(),
        );
        settings.save(&form(true, "sk-or-1")).await;
        assert_eq!(engine.configures(), both(on("sk-or-1")));
        assert!(!read(&file(dir.path())).contains("key"));
        assert_eq!(settings.state()["hasKey"], false);
        assert_eq!(settings.state()["canStoreKey"], false);
        engine.clear();
        // Skipped rather than left keyless.
        settings.apply_to("frank").await;
        assert!(engine.configures().is_empty());
        assert!(engine.logs.lock().unwrap()[0].contains("no stored key"));
    }

    #[tokio::test]
    async fn reports_the_personas_that_failed_and_still_applies_the_rest() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), engine());
        engine.refuse("persona.configure", Some("aria"), "disk full");
        let saved = open(dir.path(), &engine).save(&form(true, "sk-or-1")).await;
        assert_eq!(saved["applied"], 1);
        assert_eq!(
            saved["failed"],
            json!([{"persona": "aria", "error": "disk full"}])
        );
    }

    #[tokio::test]
    async fn refuses_bad_input_before_anything_is_checked_or_written() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), engine());
        let settings = open(dir.path(), &engine);
        for input in [
            Value::Null,
            json!({"enabled": "yes", "provider": "openrouter", "model": "m"}),
            json!({"enabled": true, "provider": "custom", "model": "m", "apiKey": "k"}),
            json!({"enabled": true, "provider": "openrouter", "model": "  ", "apiKey": "k"}),
            json!({"enabled": true, "provider": "openrouter", "model": "m"}),
            json!({"enabled": true, "provider": "openrouter", "model": "m", "apiKey": "k".repeat(4097)}),
        ] {
            assert_eq!(settings.save(&input).await["ok"], false, "{input}");
        }
        assert!(engine.calls.lock().unwrap().is_empty());
        assert!(!file(dir.path()).exists());
    }

    #[test]
    fn a_corrupt_settings_file_reads_as_unconfigured() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), engine());
        std::fs::write(file(dir.path()), "{\"enabled\": tru").unwrap();
        assert_eq!(open(dir.path(), &engine).state()["configured"], false);
        let stored = normalize_stored(&json!({"enabled": true, "provider": "openrouter"}));
        assert_eq!(stored.unwrap().model, MODEL);
        assert_eq!(
            normalize_stored(&json!({"enabled": true, "provider": "evil"})),
            None
        );
    }

    #[tokio::test]
    async fn a_persona_created_during_a_save_waits_for_it_and_gets_the_new_setting() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), engine());
        let settings = open(dir.path(), &engine);
        let on_form = form(true, "sk-or-1");
        tokio::join!(settings.save(&on_form), settings.apply_to("late"));
        assert_eq!(
            engine.configures().last().unwrap(),
            &("late".into(), on("sk-or-1"))
        );
    }

    #[tokio::test]
    async fn a_phantomops_persona_is_skipped_unless_the_engine_cannot_inherit() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), FakeEngine::with_ops());
        let settings = open(dir.path(), &engine);
        settings.save(&form(true, "sk-or-1")).await;
        settings.apply_to("ops").await;
        assert_eq!(engine.configured(), ["plain"]);
        *engine.supported.lock().unwrap() = false;
        engine.clear();
        settings.save(&form(true, "")).await;
        assert_eq!(engine.configured(), ["ops", "plain"]);
    }

    #[test]
    fn only_a_successful_personas_create_names_a_new_persona() {
        let new = json!({"persona": "new"});
        assert_eq!(created_persona("personas.create", &new, true), Some("new"));
        assert_eq!(created_persona("personas.create", &new, false), None);
        assert_eq!(created_persona("persona.configure", &new, true), None);
        assert_eq!(
            created_persona("personas.create", &json!({"persona": 7}), true),
            None
        );
    }
}

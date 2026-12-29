//! One phantom's models, as its Edit screen shows and saves them: its main
//! model and fallbacks, and for the decision model, embeddings and voice
//! either its own or the app's shared setting ([`super::model_sources`]).
//!
//! `target` says which phantom: `{persona, host}`. `host` is a phantom of the
//! phantombot installed on this PC. It stays where it is: its settings are
//! read and saved by that phantombot ([`scan::phantom_settings`]).

use std::sync::Arc;

use serde_json::{json, Map, Value};

use super::{
    model_sources::{Slot, SLOTS},
    scan,
    services::DesktopServices,
    voice_models::VoiceError,
    CallError, CallResult,
};

struct Target<'a> {
    persona: &'a str,
    host: bool,
}

fn target(raw: &Value) -> Result<Target<'_>, CallError> {
    Ok(Target {
        persona: raw["persona"]
            .as_str()
            .ok_or_else(|| invalid("persona must be a string"))?,
        host: raw["host"] == true,
    })
}

fn invalid(message: impl Into<String>) -> CallError {
    CallError::new("invalid_argument", message)
}

fn stored(result: std::io::Result<()>) -> Result<(), CallError> {
    result.map_err(|error| CallError::new("write_failed", error.to_string()))
}

impl DesktopServices {
    async fn host(&self, action: &str, persona: &str, input: Option<&Value>) -> CallResult {
        let installed = (self.options.installed_phantombot)();
        let run = &self.options.runner;
        scan::phantom_settings(installed.as_deref(), action, persona, input, run).await
    }

    /// The phantom's settings, plus `sources` and the Voice ID it has from the
    /// shared setting (`appVoice`).
    pub(super) async fn settings_get(&self, raw: &Value) -> CallResult {
        let Target { persona, host } = target(raw)?;
        let sources = &self.platform.sources;
        let mut out = if host {
            self.host("get", persona, None).await?
        } else {
            (self.options.call)("persona.settings", json!({"persona": persona})).await?
        };
        out["sources"] = sources.of(persona, host);
        out["appVoice"] = json!(match host {
            true => sources.follows(persona, Slot::Voice).unwrap_or_default(),
            false => self
                .voice_models()
                .map_or_else(|_| String::new(), |v| v.voice_of(persona)),
        });
        Ok(out)
    }

    pub(super) async fn settings_check(&self, raw: &Value, slot: &Value) -> CallResult {
        let Target { persona, host } = target(raw)?;
        if !slot.is_object() {
            return Err(invalid("slot must be an object"));
        }
        if host {
            return self.host("check", persona, Some(slot)).await;
        }
        let params = json!({"persona": persona, "slot": slot});
        (self.options.call)("persona.settingsCheck", params).await
    }

    /// `change`: `{config, sources?, appVoice?}`. `config` holds the settings
    /// that changed; `sources` moves a slot to `"own"` (its `config` says to
    /// what) or to `"app"`. What is not named stays as it is.
    pub(super) async fn settings_save(self: &Arc<Self>, raw: &Value, change: &Value) -> CallResult {
        let target = target(raw)?;
        let empty = Map::new();
        let mut config = change["config"].as_object().unwrap_or(&empty).clone();
        let moves = |slot: Slot, to: &str| change["sources"][slot.id()] == to;
        for slot in SLOTS {
            if moves(slot, "app") && config.contains_key(slot.id()) {
                return Err(invalid(format!(
                    "{} cannot be both shared and its own",
                    slot.id()
                )));
            }
        }
        let voice = change["appVoice"].as_str().unwrap_or("");
        if target.host {
            for slot in SLOTS.into_iter().filter(|slot| moves(*slot, "app")) {
                let shared = self.shared(slot, voice)?;
                config.insert(slot.id().into(), shared);
            }
            let saved = match config.is_empty() {
                true => json!({"restarted": false}),
                false => {
                    let config = Value::Object(config);
                    self.host("save", target.persona, Some(&config)).await?
                }
            };
            for slot in SLOTS {
                let voice = if slot == Slot::Voice { voice } else { "" };
                if moves(slot, "app") {
                    stored(
                        self.platform
                            .sources
                            .set_follows(target.persona, slot, Some(voice)),
                    )?;
                } else if moves(slot, "own") {
                    stored(
                        self.platform
                            .sources
                            .set_follows(target.persona, slot, None),
                    )?;
                }
            }
            return Ok(saved);
        }
        self.save_own(target.persona, config, change, voice).await
    }

    async fn save_own(
        self: &Arc<Self>,
        persona: &str,
        config: Map<String, Value>,
        change: &Value,
        voice: &str,
    ) -> CallResult {
        let sources = &self.platform.sources;
        // Marked first, so a shared setting saved at the same time leaves the
        // phantom alone; unmarked again when its own is refused.
        let mut marked = Vec::new();
        for slot in SLOTS {
            let own = change["sources"][slot.id()] == "own";
            if own && !sources.owns(persona, slot) {
                stored(sources.set_own(persona, slot, true))?;
                marked.push(slot);
            }
        }
        if !config.is_empty() {
            let call = self.options.call.clone();
            let params = json!({"persona": persona, "config": config});
            let run = |method: &str, params| call(method, params);
            if let Err(error) = self.phantombot("persona.settingsSave", params, run).await {
                for slot in marked {
                    stored(sources.set_own(persona, slot, false))?;
                }
                return Err(error);
            }
        }
        if marked.contains(&Slot::Voice) {
            if let Ok(shared) = self.voice_models() {
                shared.drop_pick(persona).await;
            }
        }
        if marked.contains(&Slot::Embeddings) {
            self.embeddings.refresh_one(persona);
        }
        for slot in SLOTS {
            if change["sources"][slot.id()] != "app" {
                continue;
            }
            match slot {
                Slot::Voice => {
                    let shared = self
                        .voice_models()
                        .map_err(|e| CallError::new("voice", e))?;
                    match shared.set_shared(persona, voice).await {
                        // The setting is saved; the channel says what is wrong.
                        Ok(()) | Err(VoiceError::ChannelRestart) => {}
                        Err(error) => return Err(CallError::new("voice", error.to_string())),
                    }
                }
                Slot::DecisionModel | Slot::Embeddings => {
                    let off = match slot {
                        Slot::DecisionModel => json!({"judge": false, "router": false}),
                        _ => json!({"provider": "none"}),
                    };
                    // Nothing shared yet means off, as for every other phantom.
                    let shared = self.payload(slot)?.unwrap_or(off);
                    let params = json!({"persona": persona, "config": {slot.id(): shared}});
                    (self.options.call)("persona.configure", params).await?;
                    stored(sources.set_own(persona, slot, false))?;
                }
            }
        }
        Ok(json!({"restarted": false}))
    }

    /// The shared setting of a slot. `None` when it was never set up.
    fn payload(&self, slot: Slot) -> Result<Option<Value>, CallError> {
        let (configured, payload) = match slot {
            Slot::DecisionModel => (
                self.decision_model.state()["configured"] == true,
                self.decision_model.payload(),
            ),
            Slot::Embeddings => (
                self.embeddings.state()["configured"] == true,
                self.embeddings.payload(),
            ),
            Slot::Voice => return Err(invalid("voice needs a Voice ID")),
        };
        match payload {
            Some(payload) => Ok(Some(payload[slot.id()].clone())),
            None if configured => Err(invalid(
                "The app's key for this is not kept on this computer. Enter it again in Settings > Specialized Models",
            )),
            None => Ok(None),
        }
    }

    /// The shared setting for an installed phantom. It has models of its own,
    /// so a setting that does not exist is refused instead of read as off.
    fn shared(&self, slot: Slot, voice: &str) -> CallResult {
        if slot != Slot::Voice {
            return self
                .payload(slot)?
                .ok_or_else(|| invalid("Set this up in Settings > Specialized Models first"));
        }
        let shared = self
            .voice_models()
            .map_err(|e| CallError::new("voice", e))?;
        let offers = shared.offers(voice);
        offers.map_err(|error| CallError::new("voice", error.to_string()))?;
        Ok(shared.payload(voice))
    }

    /// After a shared setting was saved: gives it to the installed phantoms
    /// that follow it, and adds them to the answer the page shows.
    pub(super) async fn update_followers(&self, slot: Slot, answer: &mut Value) {
        for (persona, voice) in self.platform.sources.followers(slot) {
            let config = match slot {
                // A Voice ID the new model lacks turns voice off, as it does
                // for the app's own phantoms.
                Slot::Voice => self
                    .voice_models()
                    .map_err(|e| CallError::new("voice", e))
                    .map(|shared| match shared.offers(&voice) {
                        Ok(()) => shared.payload(&voice),
                        Err(_) => shared.payload(""),
                    }),
                _ => self.shared(slot, ""),
            };
            let saved = match config {
                Ok(config) => {
                    let config = json!({slot.id(): config});
                    self.host("save", &persona, Some(&config)).await
                }
                Err(error) => Err(error),
            };
            match saved {
                Ok(_) => answer["applied"] = json!(answer["applied"].as_u64().unwrap_or(0) + 1),
                Err(error) => {
                    let (list, item) = match slot {
                        Slot::Voice => ("failures", json!(persona)),
                        _ => (
                            "failed",
                            json!({"persona": persona, "error": error.message}),
                        ),
                    };
                    if let Some(list) = answer[list].as_array_mut() {
                        list.push(item);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::{
        cipher::AppKeyCipher, scan::RunOutput, services::DesktopServicesOptions,
        test_support::FakeEngine,
    };
    use futures_util::FutureExt;
    use std::{path::PathBuf, sync::Mutex};

    type Ran = Arc<Mutex<Vec<(String, Option<Value>)>>>;

    /// The app with phantoms `ana` and `bob`, beside an installed phantombot
    /// `version` that refuses a model named `bad`.
    struct App {
        _dir: tempfile::TempDir,
        engine: Arc<FakeEngine>,
        services: Arc<DesktopServices>,
        ran: Ran,
    }

    fn app(version: &'static str) -> App {
        let dir = tempfile::tempdir().unwrap();
        let engine = FakeEngine::new(&[("ana", "openrouter"), ("bob", "openrouter")]);
        let ran = Ran::default();
        let mut options = DesktopServicesOptions::new(
            dir.path().to_owned(),
            dir.path().join("phantombot"),
            engine.call(),
            Arc::new(AppKeyCipher::new(Some(&[7; 32]))),
            engine.log(),
        );
        options.installed_phantombot = || Some(PathBuf::from("/bin/phantombot"));
        let log = ran.clone();
        options.runner = Arc::new(move |_, args, input| {
            let line = args.join(" ");
            let refused = input
                .as_ref()
                .is_some_and(|input| input.contains("\"bad\""));
            let input = input.map(|input| serde_json::from_str(&input).unwrap());
            log.lock().unwrap().push((line.clone(), input));
            let stdout = match line.as_str() {
                "--version" => version.to_owned(),
                _ if refused => json!({"ok": false, "error": {
                    "code": "invalid_argument", "message": "does not offer the model",
                }})
                .to_string(),
                "__phantom_settings get max" => {
                    json!({"ok": true, "value": {"chain": ["claude", "native"]}}).to_string()
                }
                _ => json!({"ok": true, "value": null}).to_string(),
            };
            std::future::ready(RunOutput {
                stdout: format!("{stdout}\n"),
                ..RunOutput::default()
            })
            .boxed()
        });
        App {
            services: DesktopServices::new(options).unwrap(),
            _dir: dir,
            engine,
            ran,
        }
    }

    impl App {
        async fn ask(&self, method: &str, args: Value) -> Value {
            let args = args.as_array().unwrap().clone();
            self.services.desktop(method, &args).await.unwrap()
        }
        async fn save(&self, target: Value, change: Value) -> Value {
            self.ask("desktop.phantomSettings.save", json!([target, change]))
                .await
        }
        async fn sources(&self, target: Value) -> Value {
            let got = self
                .ask("desktop.phantomSettings.get", json!([target]))
                .await;
            got["value"]["sources"].clone()
        }
        async fn share_decision_model(&self, key: &str) -> Value {
            let form =
                json!([{"enabled": true, "provider": "openrouter", "model": "m", "apiKey": key}]);
            self.ask("desktop.decisionModel.save", form).await
        }
        /// What the installed phantombot was given to save, in order.
        fn saved(&self) -> Vec<Value> {
            let ran = self.ran.lock().unwrap();
            let saves = ran
                .iter()
                .filter(|(line, _)| line == "__phantom_settings save max");
            saves.map(|(_, input)| input.clone().unwrap()).collect()
        }
        fn restarts(&self) -> usize {
            let ran = self.ran.lock().unwrap();
            ran.iter().filter(|(line, _)| line == "restart").count()
        }
    }

    fn ana() -> Value {
        json!({"persona": "ana"})
    }

    fn max() -> Value {
        json!({"persona": "max", "host": true})
    }

    const NEW: &str = "phantombot 1.1.570";

    #[tokio::test]
    async fn a_phantom_with_its_own_model_is_left_alone_by_the_shared_one() {
        let app = app(NEW);
        app.share_decision_model("shared").await;
        app.engine.clear();
        let own = json!({"provider": "typesafe", "model": "mine", "apiKey": "k", "judge": true});
        let change = json!({"config": {"decisionModel": own}, "sources": {"decisionModel": "own"}});
        assert_eq!(app.save(ana(), change).await["ok"], true);
        let asked = app.engine.asked("persona.settingsSave");
        assert_eq!(asked[0]["config"]["decisionModel"]["model"], "mine");
        assert_eq!(app.sources(ana()).await["decisionModel"], "own");

        app.engine.clear();
        let saved = app.share_decision_model("newer").await;
        assert_eq!(saved["applied"], 1);
        assert_eq!(app.engine.configured(), ["bob"]);

        // Back on the shared one: it gets the current key at once.
        app.engine.clear();
        app.save(ana(), json!({"sources": {"decisionModel": "app"}}))
            .await;
        assert_eq!(app.engine.last_config()["decisionModel"]["apiKey"], "newer");
        assert_eq!(app.sources(ana()).await["decisionModel"], "app");
        assert_eq!(app.share_decision_model("x").await["applied"], 2);
    }

    #[tokio::test]
    async fn a_refused_save_leaves_the_phantom_on_the_shared_model() {
        let app = app(NEW);
        app.engine
            .refuse("persona.settingsSave", None, "does not offer the model");
        let change = json!({"config": {"embeddings": {"provider": "gemini", "model": "bad"}},
            "sources": {"embeddings": "own"}});
        let answer = app.save(ana(), change).await;
        assert_eq!(answer["error"]["message"], "does not offer the model");
        assert_eq!(app.sources(ana()).await["embeddings"], "app");
    }

    #[tokio::test]
    async fn a_deleted_phantoms_choices_do_not_pass_to_a_new_one() {
        let app = app(NEW);
        let off = json!({"config": {"decisionModel": {"judge": false, "router": false}},
            "sources": {"decisionModel": "own"}});
        app.save(ana(), off).await;
        assert_eq!(app.sources(ana()).await["decisionModel"], "own");
        let done = |_: &str, _| std::future::ready(Ok(Value::Null));
        app.services
            .phantombot("personas.delete", ana(), done)
            .await
            .unwrap();
        assert_eq!(app.sources(ana()).await["decisionModel"], "app");
    }

    #[tokio::test]
    async fn an_installed_phantom_keeps_its_models_until_it_follows_the_app() {
        let app = app(NEW);
        app.share_decision_model("shared").await;
        assert!(app.saved().is_empty());
        let got = app.ask("desktop.phantomSettings.get", json!([max()])).await;
        assert_eq!(got["value"]["chain"], json!(["claude", "native"]));
        assert_eq!(got["value"]["sources"]["decisionModel"], "own");

        let brain = json!({"chain": ["native", "claude"]});
        let change = json!({"config": {"brain": brain}, "sources": {"decisionModel": "app"}});
        let saved = app.save(max(), change).await;
        assert_eq!(saved["value"], json!({"restarted": true}));
        assert_eq!(app.restarts(), 1);
        assert_eq!(app.saved()[0]["brain"], brain);
        assert_eq!(app.saved()[0]["decisionModel"]["apiKey"], "shared");
        // The app's own phantoms are not involved.
        assert!(app.engine.asked("persona.settingsSave").is_empty());

        // A new shared model reaches it, and is counted.
        assert_eq!(app.share_decision_model("newer").await["applied"], 3);
        assert_eq!(app.saved()[1]["decisionModel"]["apiKey"], "newer");

        let own = json!({"provider": "typesafe", "model": "m", "apiKey": "k", "judge": true});
        let change = json!({"config": {"decisionModel": own}, "sources": {"decisionModel": "own"}});
        app.save(max(), change).await;
        assert_eq!(app.share_decision_model("last").await["applied"], 2);
        assert_eq!(app.saved().len(), 3);
        // No key ever went out as an argument.
        let ran = app.ran.lock().unwrap();
        assert!(ran
            .iter()
            .all(|(line, _)| !line.contains("shared") && !line.contains("newer")));
    }

    #[tokio::test]
    async fn an_installed_phantom_is_not_touched_when_a_save_cannot_work() {
        let app = app(NEW);
        // Nothing is set up in the app: "off" would be a surprise.
        for slot in ["decisionModel", "embeddings"] {
            let answer = app.save(max(), json!({"sources": {slot: "app"}})).await;
            assert_eq!(answer["ok"], false);
        }
        assert!(app.saved().is_empty());
        let bad =
            json!({"config": {"brain": {"native": {"provider": "openrouter", "model": "bad"}}}});
        let answer = app.save(max(), bad).await;
        assert_eq!(answer["error"]["message"], "does not offer the model");
        assert_eq!(app.restarts(), 0);

        let app = self::app("phantombot 1.1.569");
        let answer = app.ask("desktop.phantomSettings.get", json!([max()])).await;
        assert_eq!(answer["error"]["code"], "outdated");
        assert_eq!(app.ran.lock().unwrap().len(), 1);
    }
}

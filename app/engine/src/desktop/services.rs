//! The desktop services behind the shell (`app/host/services.ts`).
//!
//! Two entry points, both answering the shell's requests:
//!  - [`DesktopServices::phantombot`]: one allowlisted engine call, plus the
//!    side effects around it (new personas inherit the Decision Model and
//!    Embeddings settings and drop a stale Voice ID; a brain change moves a
//!    contact onto or off its PhantomOps server's models).
//!  - [`DesktopServices::desktop`]: the `desktop.*` methods. `args` is the
//!    positional argument list the page passed, validated here.
//!
//! The page caller check (only the app's own top frame) runs in the shell
//! before anything reaches this file.

use std::{
    future::Future,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use serde_json::{json, Value};

use super::{
    call_result_value,
    decision_model::{created_persona, DecisionModelSettings},
    embeddings::EmbeddingsSettings,
    local_access::CallGroupInfo,
    local_tools::{LocalToolsHost, LocalToolsOptions},
    lock,
    model_sources::{ModelSources, Slot},
    platform_models::{brain_target, AdoptFollowers, AdoptedFile, BrainFollowers, PlatformModels},
    scan::{
        allow_on_local_persona, default_runner, installed_phantombot, list_local_personas, Runner,
    },
    strings,
    voice_models::VoiceModels,
    CallError, CallResult, EngineCall, KeyCipher, Log,
};

pub const DESKTOP_METHODS: [&str; 17] = [
    "desktop.decisionModel.get",
    "desktop.decisionModel.check",
    "desktop.decisionModel.save",
    "desktop.embeddings.get",
    "desktop.embeddings.providers",
    "desktop.embeddings.check",
    "desktop.embeddings.save",
    "desktop.voiceModels",
    "desktop.localPersonas.list",
    "desktop.localPersonas.allow",
    "desktop.phantomSettings.get",
    "desktop.phantomSettings.check",
    "desktop.phantomSettings.save",
    "desktop.localTools.setOwner",
    "desktop.localTools.enabled",
    "desktop.localTools.set",
    "desktop.localTools.message",
];

pub fn is_desktop_method(method: &str) -> bool {
    DESKTOP_METHODS.contains(&method)
}

pub const EMBEDDINGS_FIRST_REFRESH: Duration = Duration::from_secs(60);
pub const EMBEDDINGS_REFRESH: Duration = Duration::from_secs(30 * 60);
pub const ADOPT_PLATFORM_DELAY: Duration = Duration::from_secs(45);

pub struct DesktopServicesOptions {
    /// The app's data dir: settings files live here.
    pub data_dir: PathBuf,
    /// The engine root (`<data_dir>/phantombot`).
    pub root: PathBuf,
    pub call: EngineCall,
    pub cipher: Arc<dyn KeyCipher>,
    pub log: Log,
    /// The phantombot installed on this PC, for Scan.
    pub installed_phantombot: fn() -> Option<PathBuf>,
    pub runner: Runner,
}

impl DesktopServicesOptions {
    pub fn new(
        data_dir: PathBuf,
        root: PathBuf,
        call: EngineCall,
        cipher: Arc<dyn KeyCipher>,
        log: Log,
    ) -> Self {
        Self {
            data_dir,
            root,
            call,
            cipher,
            log,
            installed_phantombot,
            runner: default_runner(),
        }
    }
}

pub struct DesktopServices {
    pub(super) options: DesktopServicesOptions,
    pub(super) platform: PlatformModels,
    pub(super) decision_model: DecisionModelSettings,
    pub(super) embeddings: Arc<EmbeddingsSettings>,
    voice: Mutex<Option<Arc<VoiceModels>>>,
    local_tools: LocalToolsHost,
}

/// Stops the timers of [`DesktopServices::start_background`] when dropped.
/// Work a timer already started runs on.
pub struct Background(Vec<tokio::task::AbortHandle>);

impl Drop for Background {
    fn drop(&mut self) {
        for timer in &self.0 {
            timer.abort();
        }
    }
}

impl DesktopServices {
    /// Fails only when the local-tools state cannot be written.
    pub fn new(options: DesktopServicesOptions) -> std::io::Result<Arc<Self>> {
        let platform = PlatformModels::new(options.call.clone()).with_sources(ModelSources::open(
            options.data_dir.join("model-sources.json"),
        ));
        let prefixed = |prefix: &'static str| -> Log {
            let log = options.log.clone();
            Arc::new(move |line| log(&format!("[{prefix}] {line}")))
        };
        Ok(Arc::new(Self {
            decision_model: DecisionModelSettings::new(
                options.data_dir.join("decision-model.json"),
                platform.clone(),
                options.cipher.clone(),
                prefixed("decision-model"),
            ),
            embeddings: EmbeddingsSettings::new(
                options.data_dir.join("embeddings.json"),
                platform.clone(),
                options.cipher.clone(),
                prefixed("embeddings"),
            ),
            voice: Mutex::new(None),
            local_tools: LocalToolsHost::open(LocalToolsOptions::new(
                options.data_dir.join("local-tools"),
                options.call.clone(),
            ))?,
            platform,
            options,
        }))
    }

    /// Opened on first use: a `voice-models.enc` that cannot be opened (no OS
    /// keystore, corrupt contents) must stay local to the voice methods, never
    /// stop the app from starting. A failed open is retried on the next voice
    /// call; a good one is kept.
    pub(super) fn voice_models(&self) -> Result<Arc<VoiceModels>, String> {
        let mut voice = lock(&self.voice);
        if let Some(voice) = &*voice {
            return Ok(voice.clone());
        }
        let opened = Arc::new(VoiceModels::open(
            self.options.data_dir.join("voice-models.enc"),
            self.options.cipher.clone(),
            self.platform.clone(),
        )?);
        *voice = Some(opened.clone());
        Ok(opened)
    }

    /// Runs one engine call through `run`, with the side effects around it.
    pub async fn phantombot<Run: Future<Output = CallResult>>(
        self: &Arc<Self>,
        method: &str,
        params: Value,
        run: impl FnOnce(&str, Value) -> Run,
    ) -> CallResult {
        // A brain save may move a contact onto or off PhantomOps: note where
        // it was.
        let brain = match brain_target(method, &params) {
            Some((persona, after)) => {
                let before = self.platform.brain_provider(&persona).await;
                Some((persona, before, after))
            }
            None => None,
        };
        let result = run(method, params.clone()).await;
        if method == "personas.delete" && result.is_ok() {
            self.forget_sources(params["persona"].as_str().unwrap_or(""));
        }
        if let Some(persona) = created_persona(method, &params, result.is_ok()) {
            self.forget_sources(persona);
            self.decision_model.apply_to(persona).await;
            self.embeddings.apply_to(persona).await;
            // A new persona has no Voice ID yet: this only drops a stale one.
            if let Ok(voice) = self.voice_models() {
                voice.apply_new_persona(persona).await;
            }
        }
        if let Some((persona, before, after)) = brain.filter(|_| result.is_ok()) {
            // Self-logging and detached, so the Save returns at once.
            let services = Arc::clone(self);
            tokio::spawn(async move {
                services
                    .platform
                    .follow_brain_change(&persona, &before, &after, &*services)
                    .await;
            });
        }
        result
    }

    /// A phantom made later under the same name starts on the shared settings.
    fn forget_sources(&self, persona: &str) {
        if let Err(error) = self.platform.sources.forget(persona) {
            (self.options.log)(&format!("[model-sources] {persona}: {error}"));
        }
    }

    /// Answers one `desktop.*` method. `Err` is a failure the page's call
    /// rejects with (an unknown method, or local-tools state that cannot be
    /// written).
    pub async fn desktop(self: &Arc<Self>, method: &str, args: &[Value]) -> Result<Value, String> {
        let arg = |i: usize| args.get(i).unwrap_or(&Value::Null);
        let (a, b, c) = (arg(0), arg(1), arg(2));
        let io = |error: std::io::Error| error.to_string();
        Ok(match method {
            "desktop.decisionModel.get" => self.decision_model.state(),
            "desktop.decisionModel.check" => checked(self.decision_model.check(a, b).await),
            "desktop.decisionModel.save" => {
                let saved = self.decision_model.save(a).await;
                self.shared_saved(Slot::DecisionModel, saved).await
            }
            "desktop.embeddings.get" => self.embeddings.state(),
            "desktop.embeddings.providers" => self.embeddings.providers().await,
            "desktop.embeddings.check" => checked(self.embeddings.check(a).await),
            "desktop.embeddings.save" => {
                let saved = self.embeddings.save(a).await;
                self.shared_saved(Slot::Embeddings, saved).await
            }
            "desktop.voiceModels" => match self.voice_models() {
                Ok(voice) => {
                    let mut answer = voice.handle(a, b).await;
                    if a == "save" && answer["ok"] == true {
                        self.update_followers(Slot::Voice, &mut answer["value"])
                            .await;
                    }
                    answer
                }
                Err(_) => call_result_value(Err(CallError::new(
                    "unavailable",
                    "Encrypted voice settings are unavailable",
                ))),
            },
            "desktop.localPersonas.list" => {
                let installed = (self.options.installed_phantombot)();
                let npub = a.as_str().unwrap_or("");
                list_local_personas(installed.as_deref(), npub, &self.options.runner).await
            }
            "desktop.localPersonas.allow" => match (a.as_str(), b.as_str()) {
                (Some(persona), Some(npub)) => {
                    let installed = (self.options.installed_phantombot)();
                    let run = &self.options.runner;
                    allow_on_local_persona(installed.as_deref(), persona, npub, run).await
                }
                _ => call_result_value(Err(CallError::new(
                    "failed",
                    "persona and npub must be strings",
                ))),
            },
            "desktop.phantomSettings.get" => call_result_value(self.settings_get(a).await),
            "desktop.phantomSettings.check" => call_result_value(self.settings_check(a, b).await),
            "desktop.phantomSettings.save" => call_result_value(self.settings_save(a, b).await),
            "desktop.localTools.setOwner" => match a.as_str() {
                Some(owner) => {
                    self.local_tools.set_owner(owner).map_err(io)?;
                    json!({
                        "enabled": self.local_tools.enabled(),
                        "capability": self.local_tools.capability(),
                    })
                }
                None => json!({"enabled": [], "capability": null}),
            },
            "desktop.localTools.enabled" => json!(self.local_tools.enabled()),
            // Adding a phantom to the desktop app is the grant; the contact
            // name is unused.
            "desktop.localTools.set" => match (a.as_str(), b.as_bool()) {
                (Some(pubkey), Some(on)) => {
                    self.local_tools.set_local_access(pubkey, on).map_err(io)?
                }
                _ => json!({"enabled": false, "notify": null}),
            },
            "desktop.localTools.message" => match a.as_str() {
                Some(sender) => {
                    let group = c["isSession"]
                        .as_bool()
                        .filter(|_| c["members"].is_array())
                        .map(|is_session| CallGroupInfo {
                            is_session,
                            members: strings(&c["members"]),
                        });
                    let answer = self.local_tools.handle_message(sender, b, group.as_ref());
                    Value::Array(answer.await.map_err(io)?)
                }
                None => json!([]),
            },
            _ => return Err(format!("unknown desktop method: {method}")),
        })
    }

    async fn shared_saved(&self, slot: Slot, mut answer: Value) -> Value {
        if answer["ok"] == true {
            self.update_followers(slot, &mut answer).await;
        }
        answer
    }

    /// The background jobs: embed changed notes after a minute and every half
    /// hour, and move contacts already on PhantomOps onto their server's
    /// models once.
    pub fn start_background(self: &Arc<Self>) -> Background {
        let embeddings = self.embeddings.clone();
        let first = tokio::spawn(async move {
            tokio::time::sleep(EMBEDDINGS_FIRST_REFRESH).await;
            drop(embeddings.refresh_all());
        });
        let embeddings = self.embeddings.clone();
        let every = tokio::spawn(async move {
            loop {
                tokio::time::sleep(EMBEDDINGS_REFRESH).await;
                drop(embeddings.refresh_all());
            }
        });
        let mut timers = vec![first.abort_handle(), every.abort_handle()];
        if self.options.root.exists() {
            let services = Arc::clone(self);
            let adopt = tokio::spawn(async move {
                tokio::time::sleep(ADOPT_PLATFORM_DELAY).await;
                tokio::spawn(async move {
                    let file = services
                        .options
                        .data_dir
                        .join("platform-models-adopted.json");
                    services
                        .platform
                        .adopt_contacts(&mut AdoptedFile::open(file), &*services)
                        .await;
                });
            });
            timers.push(adopt.abort_handle());
        }
        Background(timers)
    }

    fn log_platform(&self, line: &str) {
        (self.options.log)(&format!("[platform-models] {line}"));
    }
}

#[async_trait]
impl BrainFollowers for DesktopServices {
    async fn reapply_app_wide(&self, persona: &str) {
        self.decision_model.apply_to(persona).await;
        self.embeddings.apply_to(persona).await;
    }

    async fn reset_voice(&self, persona: &str) {
        if let Ok(voice) = self.voice_models() {
            voice.reset_persona(persona).await;
        }
    }

    fn log(&self, line: &str) {
        self.log_platform(line);
    }
}

#[async_trait]
impl AdoptFollowers for DesktopServices {
    async fn adopt_voice(&self, persona: &str, voices: &[String]) -> Result<(), String> {
        self.voice_models()?
            .adopt_platform_voice(persona, voices)
            .await
            .map_err(|error| error.to_string())
    }

    fn log(&self, line: &str) {
        self.log_platform(line);
    }
}

/// `{ok: true, value}` or `{ok: false, error: <message>}`.
fn checked(result: Result<Value, String>) -> Value {
    match result {
        Ok(value) => json!({"ok": true, "value": value}),
        Err(error) => json!({"ok": false, "error": error}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::{
        cipher::AppKeyCipher,
        test_support::{FakeEngine, OPS},
    };
    use std::path::Path;

    fn build(dir: &Path, engine: &Arc<FakeEngine>, key: Option<&[u8]>) -> Arc<DesktopServices> {
        let mut options = DesktopServicesOptions::new(
            dir.to_owned(),
            dir.join("phantombot"),
            engine.call(),
            Arc::new(AppKeyCipher::new(key)),
            engine.log(),
        );
        options.installed_phantombot = || None;
        DesktopServices::new(options).unwrap()
    }

    const KEY: Option<&[u8]> = Some(&[7; 32]);

    async fn ask(services: &Arc<DesktopServices>, method: &str, args: Value) -> Value {
        let args = args.as_array().unwrap().clone();
        services.desktop(method, &args).await.unwrap()
    }

    /// Lets detached work run to its end.
    async fn settle() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    fn decision_model() -> Value {
        json!([{"enabled": true, "provider": "openrouter", "model": "m", "apiKey": "sk"}])
    }

    #[test]
    fn knows_its_own_methods_only() {
        assert!(is_desktop_method("desktop.decisionModel.get"));
        assert!(!is_desktop_method("desktop.anything"));
        assert!(DESKTOP_METHODS.iter().all(|m| m.starts_with("desktop.")));
    }

    #[tokio::test]
    async fn every_listed_method_is_answered_and_no_other() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), FakeEngine::with_ops());
        let services = build(dir.path(), &engine, KEY);
        for method in DESKTOP_METHODS {
            assert!(services.desktop(method, &[]).await.is_ok(), "{method}");
        }
        assert!(services.desktop("desktop.anything", &[]).await.is_err());
    }

    #[tokio::test]
    async fn reports_can_store_key_from_the_os_keystore() {
        for (key, can) in [(KEY, true), (None, false)] {
            let (dir, engine) = (tempfile::tempdir().unwrap(), FakeEngine::with_ops());
            let services = build(dir.path(), &engine, key);
            for method in ["desktop.decisionModel.get", "desktop.embeddings.get"] {
                assert_eq!(ask(&services, method, json!([])).await["canStoreKey"], can);
            }
        }
    }

    #[tokio::test]
    async fn validates_page_arguments() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), FakeEngine::with_ops());
        let services = build(dir.path(), &engine, KEY);
        for (method, args, answer) in [
            (
                "desktop.localTools.setOwner",
                json!([42]),
                json!({"enabled": [], "capability": null}),
            ),
            (
                "desktop.localTools.set",
                json!(["npub", "yes"]),
                json!({"enabled": false, "notify": null}),
            ),
            (
                "desktop.localTools.message",
                json!([null, {}, null]),
                json!([]),
            ),
            (
                "desktop.localPersonas.allow",
                json!(["kai", 7]),
                json!({"ok": false, "error": {
                    "code": "failed", "message": "persona and npub must be strings",
                }}),
            ),
            (
                "desktop.localPersonas.list",
                json!(["npub"]),
                json!({"ok": false, "error": {
                    "code": "not_installed", "message": "phantombot is not installed on this PC",
                }}),
            ),
            (
                "desktop.decisionModel.check",
                json!(["custom", "k"]),
                json!({"ok": false, "error": "unknown provider"}),
            ),
        ] {
            assert_eq!(ask(&services, method, args).await, answer, "{method}");
        }
    }

    #[tokio::test]
    async fn a_local_tool_call_from_a_session_runs_through_the_engine() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), FakeEngine::with_ops());
        engine.script(|method, _| {
            (method == "tools.run").then(|| Err(CallError::new("engine", "no such tool")))
        });
        let services = build(dir.path(), &engine, KEY);
        let owner = json!(["a".repeat(64)]);
        let signed_in = ask(&services, "desktop.localTools.setOwner", owner).await;
        ask(&services, "desktop.localTools.set", json!([OPS, true])).await;
        let enabled = ask(&services, "desktop.localTools.enabled", json!([])).await;
        assert_eq!(enabled, json!([OPS]));
        let call = json!({
            "t": "call", "callId": "c1", "deviceId": signed_in["capability"]["deviceId"],
            "tool": "ls", "args": {}, "expiresAt": crate::js::now_ms() + 60_000.0, "groupId": "g",
        });
        let send = |group: Value| json!([OPS, call, group]);
        let method = "desktop.localTools.message";
        for refused in [
            json!(null),
            json!({"isSession": false, "members": [OPS]}),
            json!({"isSession": true, "members": OPS}),
        ] {
            assert_eq!(ask(&services, method, send(refused)).await, json!([]));
        }
        let session = json!({"isSession": true, "members": [7, OPS]});
        let answer = ask(&services, method, send(session)).await;
        assert_eq!(
            serde_json::from_str::<Value>(answer[0]["data"].as_str().unwrap()).unwrap(),
            json!({"status": "error", "output": "no such tool"})
        );
    }

    #[tokio::test]
    async fn an_engine_call_goes_through_the_given_runner_and_returns_its_result() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), FakeEngine::with_ops());
        let services = build(dir.path(), &engine, KEY);
        let result = services
            .phantombot("info", json!({"x": 1}), |method, params| {
                let seen = json!([method, params]);
                async move { Ok(seen) }
            })
            .await;
        assert_eq!(result, Ok(json!(["info", {"x": 1}])));
        assert!(engine.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_new_persona_inherits_both_settings_before_the_call_returns() {
        let engine = FakeEngine::new(&[("aria", "openrouter")]);
        let dir = tempfile::tempdir().unwrap();
        let services = build(dir.path(), &engine, KEY);
        let gemini = json!([{"enabled": true, "provider": "gemini", "apiKey": "g"}]);
        ask(&services, "desktop.decisionModel.save", decision_model()).await;
        ask(&services, "desktop.embeddings.save", gemini).await;
        settle().await;
        engine.clear();
        let create = |ok: bool| {
            let result = ok.then_some(Value::Null);
            services.phantombot("personas.create", json!({"persona": "new"}), move |_, _| {
                std::future::ready(result.ok_or(CallError::new("exists", "taken")))
            })
        };
        assert!(create(false).await.is_err());
        assert!(engine.configures().is_empty());
        create(true).await.unwrap();
        let configures = engine.configures();
        assert_eq!(engine.configured(), ["new", "new"]);
        assert_eq!(configures[0].1["decisionModel"]["apiKey"], "sk");
        assert_eq!(configures[1].1["embeddings"]["apiKey"], "g");
    }

    /// Saves `ops`' brain as `provider`, as the page does.
    async fn save_brain(services: &Arc<DesktopServices>, engine: &Arc<FakeEngine>, provider: &str) {
        let config = json!({"brain": {"native": {"provider": provider}}});
        let params = json!({"persona": "ops", "config": config});
        let (engine, provider) = (engine.clone(), provider.to_owned());
        services
            .phantombot("persona.configure", params, move |_, _| async move {
                let mut brains = engine.brains.lock().unwrap();
                brains.insert("ops".into(), provider);
                Ok(Value::Null)
            })
            .await
            .unwrap();
        settle().await;
    }

    #[tokio::test]
    async fn a_brain_change_moves_a_contact_onto_and_off_its_server() {
        let engine = FakeEngine::new(&[("ops", "openrouter")]);
        let dir = tempfile::tempdir().unwrap();
        let services = build(dir.path(), &engine, KEY);
        ask(&services, "desktop.decisionModel.save", decision_model()).await;
        engine.clear();
        let voice_off = json!({"voice": {"tts": {"enabled": false}, "stt": {"enabled": false}}});

        save_brain(&services, &engine, "phantomops").await;
        let configs: Vec<_> = engine.configures().into_iter().map(|c| c.1).collect();
        assert_eq!(configs[0]["decisionModel"]["provider"], "phantomops");
        assert_eq!(configs.len(), 2);
        assert_eq!(configs[1], voice_off);
        assert_eq!(
            *engine.logs.lock().unwrap(),
            ["[platform-models] ops: embeddings from PhantomOps, decision model from PhantomOps"]
        );

        engine.clear();
        save_brain(&services, &engine, "openrouter").await;
        let configs: Vec<_> = engine.configures().into_iter().map(|c| c.1).collect();
        assert_eq!(configs[0], voice_off);
        assert_eq!(configs[1]["decisionModel"]["apiKey"], "sk");
        assert_eq!(configs.len(), 2);
    }

    #[tokio::test]
    async fn a_voice_file_that_cannot_be_opened_stays_local_to_voice() {
        let seal = |key: u8, text: &str| AppKeyCipher::new(Some(&[key; 32])).encrypt(text).unwrap();
        for (name, key, file) in [
            ("no OS keystore", None, seal(7, "{}")),
            ("corrupt ciphertext", KEY, vec![9; 64]),
            ("sealed with another key", KEY, seal(8, "{}")),
            ("valid ciphertext, not JSON", KEY, seal(7, "not json")),
        ] {
            let (dir, engine) = (tempfile::tempdir().unwrap(), FakeEngine::with_ops());
            let path = dir.path().join("voice-models.enc");
            std::fs::write(&path, &file).unwrap();
            let services = build(dir.path(), &engine, key);
            let answer = ask(&services, "desktop.voiceModels", json!(["get"])).await;
            assert_eq!(answer["error"]["code"], "unavailable", "{name}");
            // Every other service still answers, and the file is left alone.
            ask(&services, "desktop.decisionModel.get", json!([])).await;
            let created = services
                .phantombot("personas.create", json!({"persona": "kai"}), |_, _| async {
                    Ok(Value::Null)
                })
                .await;
            assert_eq!(created, Ok(Value::Null));
            drop(services.start_background());
            assert_eq!(std::fs::read(&path).unwrap(), file);
            // A failed open is retried on the next voice call.
            std::fs::remove_file(&path).unwrap();
            let answer = ask(&services, "desktop.voiceModels", json!(["get"])).await;
            assert_eq!(answer["ok"], true, "{name}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn background_jobs_run_on_their_timers_until_stopped() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), FakeEngine::with_ops());
        std::fs::create_dir(dir.path().join("phantombot")).unwrap();
        let services = build(dir.path(), &engine, KEY);
        let gemini = json!([{"enabled": true, "provider": "gemini", "apiKey": "g"}]);
        ask(&services, "desktop.embeddings.save", gemini).await;
        settle().await;
        engine.clear();
        let refreshes = || engine.asked("persona.memory.refresh").len();

        let background = services.start_background();
        tokio::time::sleep(Duration::from_secs(44)).await;
        assert!(engine.calls.lock().unwrap().is_empty());
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(engine.configured(), ["ops"]);
        assert!(dir.path().join("platform-models-adopted.json").exists());
        assert_eq!(refreshes(), 0);
        tokio::time::sleep(Duration::from_secs(20)).await;
        assert_eq!(refreshes(), 2);
        tokio::time::sleep(EMBEDDINGS_REFRESH).await;
        assert_eq!(refreshes(), 4);
        drop(background);
        tokio::time::sleep(EMBEDDINGS_REFRESH * 3).await;
        assert_eq!(refreshes(), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn without_an_engine_root_no_contact_is_moved() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), FakeEngine::with_ops());
        let services = build(dir.path(), &engine, KEY);
        let _background = services.start_background();
        tokio::time::sleep(ADOPT_PLATFORM_DELAY * 2).await;
        assert!(engine.calls.lock().unwrap().is_empty());
    }
}

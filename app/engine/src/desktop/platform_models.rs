//! PhantomOps contacts inherit their server's models
//! (`app/host/desktop/platformModels.ts`; phantombot #794, phantomops #371).
//!
//! A Provider contact whose provider is PhantomOps needs no Decision Model,
//! Embeddings or Voice Models setup in this app: the PhantomOps admin picked
//! those models centrally, and the contact reaches them over its own `pok_`
//! token. So:
//!
//!   - the app-wide settings never touch a PhantomOps persona
//!     ([`PlatformModels::personas`] lets each save skip it);
//!   - when a persona's brain becomes PhantomOps, its embeddings and decision
//!     model point at the server, or are turned off when the server has none;
//!   - its Voice ID list is the server's TTS voices (`voice_models.rs`);
//!   - contacts already on PhantomOps are moved once at startup
//!     ([`PlatformModels::adopt_contacts`]).

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use futures_util::{
    future::{BoxFuture, Shared},
    FutureExt,
};
use serde_json::{json, Value};

use super::{
    lock, model_sources::ModelSources, positive_integer, read_json, strings, tmp_path, CallResult,
    EngineCall,
};
use crate::js;

pub const PHANTOMOPS_PROVIDER: &str = "phantomops";
/// How long a read the user waits on waits for a first answer.
pub const FIRST_ANSWER_WAIT: Duration = Duration::from_millis(1_500);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tts {
    pub model: String,
    pub voices: Vec<String>,
}

/// What `persona.platformModels` answers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Models {
    pub available: bool,
    pub detail: String,
    pub embeddings: Option<String>,
    /// The embeddings vector width; sent with the slot so the engine stores a
    /// usable embedder.
    pub embeddings_dims: Option<u64>,
    pub decision: Option<String>,
    pub tts: Option<Tts>,
    pub stt: Option<String>,
    /// Set on the stand-in for a server that has not answered in time.
    pub pending: bool,
}

impl Models {
    fn unavailable(detail: impl Into<String>) -> Self {
        Self {
            detail: detail.into(),
            ..Self::default()
        }
    }

    /// The server's TTS voices.
    pub fn voices(&self) -> &[String] {
        self.tts.as_ref().map_or(&[], |tts| &tts.voices)
    }

    /// Voice is offered when the server has BOTH directions and its TTS model
    /// lists voices.
    pub fn voice_ready(&self) -> bool {
        self.available && self.stt.is_some() && !self.voices().is_empty()
    }
}

/// Normalises an engine answer; an older engine (no method) is unavailable.
pub fn as_models(result: CallResult) -> Models {
    let value = match result {
        Ok(value) => value,
        Err(error) => return Models::unavailable(error.message),
    };
    if value["status"] != "available" {
        return Models::unavailable(value["detail"].as_str().unwrap_or("unavailable"));
    }
    let text = |value: &Value| value.as_str().filter(|s| !s.is_empty()).map(str::to_owned);
    let embeddings = text(&value["embeddings"]);
    Models {
        available: true,
        embeddings_dims: embeddings
            .as_ref()
            .and_then(|_| positive_integer(&value["embeddingsDims"])),
        embeddings,
        decision: text(&value["decision"]),
        tts: text(&value["tts"]["model"]).map(|model| Tts {
            model,
            voices: strings(&value["tts"]["voices"])
                .into_iter()
                .filter(|voice| !voice.is_empty())
                .collect(),
        }),
        stt: text(&value["stt"]),
        ..Models::default()
    }
}

type Answer = Shared<BoxFuture<'static, Models>>;

#[derive(Default)]
struct Cache {
    /// The last answer per persona, so reads never wait on the server.
    known: HashMap<String, Models>,
    inflight: HashMap<String, (u64, Answer)>,
    next: u64,
}

/// The engine's PhantomOps view, shared by every settings service.
#[derive(Clone)]
pub struct PlatformModels {
    pub(super) call: EngineCall,
    cache: Arc<Mutex<Cache>>,
    /// Which phantoms keep their own models; every settings service asks it.
    pub(super) sources: Arc<ModelSources>,
}

impl PlatformModels {
    pub fn new(call: EngineCall) -> Self {
        Self {
            call,
            cache: Arc::default(),
            sources: Arc::default(),
        }
    }

    pub fn with_sources(self, sources: ModelSources) -> Self {
        Self {
            sources: Arc::new(sources),
            ..self
        }
    }

    /// The brain provider of a persona, lowercased (`""` when unknown).
    pub async fn brain_provider(&self, persona: &str) -> String {
        match (self.call)("persona.brain", json!({"persona": persona})).await {
            Ok(brain) => provider_name(&brain["provider"]),
            Err(_) => String::new(),
        }
    }

    /// Whether this app's engine can inherit PhantomOps models at all. On an
    /// older engine nothing is treated as a PhantomOps contact, so every
    /// app-wide save works as before.
    pub async fn supported(&self) -> bool {
        (self.call)("platformModels.supported", json!({})).await == Ok(Value::Bool(true))
    }

    pub async fn is_platform_persona(&self, persona: &str) -> bool {
        self.brain_provider(persona).await == PHANTOMOPS_PROVIDER && self.supported().await
    }

    /// The PhantomOps personas among `names` (none on an older engine).
    pub async fn personas(&self, names: &[String]) -> HashSet<String> {
        let mut found = HashSet::new();
        if names.is_empty() || !self.supported().await {
            return found;
        }
        for persona in names {
            if self.brain_provider(persona).await == PHANTOMOPS_PROVIDER {
                found.insert(persona.clone());
            }
        }
        found
    }

    /// Drops one persona's cached answer.
    pub fn forget(&self, persona: &str) {
        let mut cache = lock(&self.cache);
        cache.known.remove(persona);
        cache.inflight.remove(persona);
    }

    /// Asks the server now (shared with an ask already in flight) and
    /// remembers the answer, whether or not the caller waits for it.
    pub fn ask(&self, persona: &str) -> Answer {
        let mut cache = lock(&self.cache);
        if let Some((_, answer)) = cache.inflight.get(persona) {
            return answer.clone();
        }
        cache.next += 1;
        let id = cache.next;
        let (platform, name) = (self.clone(), persona.to_owned());
        let task = tokio::spawn(async move {
            let models = as_models(
                (platform.call)("persona.platformModels", json!({"persona": name})).await,
            );
            let mut cache = lock(&platform.cache);
            // A forgotten ask answers its own caller and nobody else.
            if cache.inflight.get(&name).is_some_and(|(at, _)| *at == id) {
                cache.inflight.remove(&name);
                if models.available || !cache.known.contains_key(&name) {
                    cache.known.insert(name, models.clone());
                }
            }
            models
        });
        let answer = async move {
            task.await
                .unwrap_or_else(|error| Models::unavailable(error.to_string()))
        }
        .boxed()
        .shared();
        cache
            .inflight
            .insert(persona.to_owned(), (id, answer.clone()));
        answer
    }

    /// For reads the user waits on: the last known answer at once, refreshed
    /// in the background. With none yet, waits at most [`FIRST_ANSWER_WAIT`],
    /// then says `pending` and lets the refresh land for next time.
    pub async fn last(&self, persona: &str) -> Models {
        let last = lock(&self.cache).known.get(persona).cloned();
        let fresh = self.ask(persona);
        if let Some(last) = last {
            return last;
        }
        tokio::time::timeout(FIRST_ANSWER_WAIT, fresh)
            .await
            .unwrap_or_else(|_| Models {
                pending: true,
                ..Models::unavailable("PhantomOps is slow to answer")
            })
    }

    /// Points a PhantomOps persona's embeddings and decision model at its
    /// server. A slot the server does not offer is turned off, so no app-wide
    /// setting is left on the persona. An unreachable server changes nothing.
    /// Returns what it did, for the log.
    pub async fn inherit(&self, persona: &str) -> String {
        let models = self.ask(persona).await;
        self.inherit_from(persona, &models)
            .await
            .unwrap_or_else(|line| line)
    }

    /// `Ok` when the persona now follows its server; either way the log line.
    async fn inherit_from(&self, persona: &str, models: &Models) -> Result<String, String> {
        let refused = |why: &str| format!("not inherited ({why})");
        if !models.available {
            return Err(refused(&models.detail));
        }
        let embeddings = match &models.embeddings {
            Some(model) => {
                let mut slot = json!({"provider": PHANTOMOPS_PROVIDER, "model": model});
                if let Some(dims) = models.embeddings_dims {
                    slot["dims"] = dims.into();
                }
                slot
            }
            None => json!({"provider": "none"}),
        };
        let decision = match models.decision {
            Some(_) => json!({"provider": PHANTOMOPS_PROVIDER, "judge": true, "router": true}),
            None => json!({"judge": false, "router": false}),
        };
        let config = json!({"embeddings": embeddings, "decisionModel": decision});
        (self.call)(
            "persona.configure",
            json!({"persona": persona, "config": config}),
        )
        .await
        .map_err(|error| refused(&error.message))?;
        let state = |on: bool| if on { "from PhantomOps" } else { "off" };
        Ok(format!(
            "embeddings {}, decision model {}",
            state(models.embeddings.is_some()),
            state(models.decision.is_some())
        ))
    }

    /// Contacts that were on PhantomOps before this app could inherit still
    /// carry the app-wide models. On startup each one not yet moved is moved
    /// once, as a brain save onto PhantomOps would. An unreachable server
    /// leaves it for the next startup.
    pub async fn adopt_contacts(&self, store: &mut AdoptedFile, followers: &dyn AdoptFollowers) {
        if !self.supported().await {
            return;
        }
        let list = (self.call)("personas.list", json!({})).await;
        for persona in strings(&list.unwrap_or_default()) {
            if store.has(&persona) || self.brain_provider(&persona).await != PHANTOMOPS_PROVIDER {
                continue;
            }
            let models = self.ask(&persona).await;
            let line = match self.inherit_from(&persona, &models).await {
                Ok(line) => line,
                Err(line) => {
                    followers.log(&format!("{persona}: {line}"));
                    continue;
                }
            };
            followers.log(&format!("{persona}: {line}"));
            let voices = if models.voice_ready() {
                models.voices()
            } else {
                &[]
            };
            let moved = match followers.adopt_voice(&persona, voices).await {
                Ok(()) => store.add(&persona).map_err(|error| error.to_string()),
                Err(error) => Err(error),
            };
            if let Err(error) = moved {
                followers.log(&format!("{persona}: {error}"));
            }
        }
    }

    /// After a successful brain save: a PhantomOps brain (re)inherits its
    /// server's models (a new token can mean a new answer). A move between
    /// PhantomOps and another provider drops the Voice ID, and a move AWAY
    /// gives the app-wide settings back (the engine turned the borrowed slots
    /// off).
    pub async fn follow_brain_change(
        &self,
        persona: &str,
        before: &str,
        after: &str,
        followers: &dyn BrainFollowers,
    ) {
        let was_platform = before == PHANTOMOPS_PROVIDER;
        let is_platform = after == PHANTOMOPS_PROVIDER;
        // An older engine inherits nothing, so nothing is reset either.
        if (!was_platform && !is_platform) || !self.supported().await {
            return;
        }
        if is_platform {
            // Its server decides from now on.
            if let Err(error) = self.sources.forget(persona) {
                followers.log(&format!("{persona}: {error}"));
            }
            let line = self.inherit(persona).await;
            followers.log(&format!("{persona}: {line}"));
        } else {
            self.forget(persona);
        }
        if was_platform != is_platform {
            followers.reset_voice(persona).await;
            if !is_platform {
                followers.reapply_app_wide(persona).await;
            }
        }
    }
}

/// A provider field as it is compared: trimmed and lowercased.
pub(super) fn provider_name(value: &Value) -> String {
    js::trim(value.as_str().unwrap_or("")).to_lowercase()
}

#[async_trait]
pub trait AdoptFollowers: Send + Sync {
    /// Keeps the contact's Voice ID if the server offers it, else drops it and
    /// turns voice off. `voices` is empty when the server has no voice.
    async fn adopt_voice(&self, persona: &str, voices: &[String]) -> Result<(), String>;
    fn log(&self, line: &str);
}

#[async_trait]
pub trait BrainFollowers: Send + Sync {
    /// Gives the persona the app-wide Decision Model and Embeddings again.
    async fn reapply_app_wide(&self, persona: &str);
    /// Drops the persona's Voice ID and turns its voice off.
    async fn reset_voice(&self, persona: &str);
    fn log(&self, line: &str);
}

/// Which personas the startup pass has already moved, as a JSON list in one
/// file (a missing or broken file = none yet).
pub struct AdoptedFile {
    file: PathBuf,
    names: Vec<String>,
}

impl AdoptedFile {
    pub fn open(file: PathBuf) -> Self {
        let raw = read_json(&file).unwrap_or_default();
        Self {
            names: strings(&raw["personas"]),
            file,
        }
    }

    pub fn has(&self, persona: &str) -> bool {
        self.names.iter().any(|name| name == persona)
    }

    pub fn add(&mut self, persona: &str) -> std::io::Result<()> {
        if !self.has(persona) {
            self.names.push(persona.to_owned());
        }
        let tmp = tmp_path(&self.file);
        std::fs::write(&tmp, json!({"personas": self.names}).to_string())?;
        std::fs::rename(tmp, &self.file)
    }
}

/// The persona and brain provider a `persona.configure` call sets.
pub fn brain_target(method: &str, params: &Value) -> Option<(String, String)> {
    if !matches!(method, "persona.configure" | "persona.settingsSave") {
        return None;
    }
    let persona = params["persona"].as_str()?;
    let provider = provider_name(&params["config"]["brain"]["native"]["provider"]);
    (!provider.is_empty()).then(|| (persona.to_owned(), provider))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::{
        test_support::{FakeEngine, OPS},
        voice_models::VoiceModels,
    };
    use std::path::Path;

    /// Records what a brain change or the startup pass asked for.
    #[derive(Default)]
    struct Followers {
        done: Mutex<Vec<String>>,
        lines: Mutex<Vec<String>>,
        voice: Option<VoiceModels>,
    }

    #[async_trait]
    impl BrainFollowers for Followers {
        async fn reapply_app_wide(&self, persona: &str) {
            lock(&self.done).push(format!("reapply {persona}"));
        }
        async fn reset_voice(&self, persona: &str) {
            lock(&self.done).push(format!("reset {persona}"));
        }
        fn log(&self, line: &str) {
            lock(&self.lines).push(line.to_owned());
        }
    }

    #[async_trait]
    impl AdoptFollowers for Followers {
        async fn adopt_voice(&self, persona: &str, voices: &[String]) -> Result<(), String> {
            let voice = self.voice.as_ref().unwrap();
            voice
                .adopt_platform_voice(persona, voices)
                .await
                .map_err(|error| error.to_string())
        }
        fn log(&self, line: &str) {
            lock(&self.lines).push(line.to_owned());
        }
    }

    fn inherited() -> Value {
        json!({
            "embeddings": {"provider": "phantomops", "model": "openai/te3", "dims": 1536},
            "decisionModel": {"provider": "phantomops", "judge": true, "router": true},
        })
    }

    fn unreachable_server() -> Value {
        json!({"status": "unavailable", "detail": "PhantomOps unavailable: HTTP 502"})
    }

    /// `(what followed, how many configures)` for a brain change of `ops`.
    async fn change(engine: &Arc<FakeEngine>, before: &str, after: &str) -> (Vec<String>, usize) {
        let followers = Followers::default();
        engine.clear();
        engine
            .platform_models()
            .follow_brain_change("ops", before, after, &followers)
            .await;
        (
            followers.done.into_inner().unwrap(),
            engine.configures().len(),
        )
    }

    #[test]
    fn reads_the_brain_provider_a_configure_sets() {
        let params = |config: Value| json!({"persona": "x", "config": config});
        let brain =
            params(json!({"brain": {"native": {"provider": " PhantomOps ", "model": "m"}}}));
        assert_eq!(
            brain_target("persona.configure", &brain),
            Some(("x".into(), "phantomops".into()))
        );
        assert_eq!(brain_target("personas.create", &brain), None);
        let voice = params(json!({"voice": {}}));
        assert_eq!(brain_target("persona.configure", &voice), None);
    }

    #[tokio::test]
    async fn a_move_onto_phantomops_inherits_the_server_models_and_drops_the_old_voice() {
        let engine = FakeEngine::with_ops();
        let (done, configures) = change(&engine, "openrouter", "phantomops").await;
        assert_eq!((done, configures), (vec!["reset ops".to_owned()], 1));
        assert_eq!(engine.last_config(), inherited());
    }

    #[tokio::test]
    async fn other_brain_changes_do_only_what_they_must() {
        let engine = FakeEngine::with_ops();
        // A new token on PhantomOps re-inherits without touching the voice.
        assert_eq!(
            change(&engine, "phantomops", "phantomops").await,
            (vec![], 1)
        );
        // A move away gives the app-wide settings back.
        assert_eq!(
            change(&engine, "phantomops", "openrouter").await,
            (vec!["reset ops".into(), "reapply ops".into()], 0)
        );
        assert_eq!(
            change(&engine, "openrouter", "anthropic").await,
            (vec![], 0)
        );
        // An engine that cannot inherit leaves models and voice alone.
        *engine.supported.lock().unwrap() = false;
        assert_eq!(
            change(&engine, "openrouter", "phantomops").await,
            (vec![], 0)
        );
        assert_eq!(
            change(&engine, "phantomops", "openrouter").await,
            (vec![], 0)
        );
    }

    #[tokio::test]
    async fn a_slot_the_server_lacks_is_turned_off() {
        let engine = FakeEngine::with_ops();
        *engine.platform.lock().unwrap() = json!({"status": "available", "embeddingsDims": 5});
        assert_eq!(
            engine.platform_models().inherit("ops").await,
            "embeddings off, decision model off"
        );
        assert_eq!(
            engine.last_config(),
            json!({"embeddings": {"provider": "none"}, "decisionModel": {"judge": false, "router": false}})
        );
    }

    #[tokio::test]
    async fn an_unreachable_server_changes_nothing() {
        let engine = FakeEngine::with_ops();
        *engine.platform.lock().unwrap() = unreachable_server();
        assert_eq!(
            engine.platform_models().inherit("ops").await,
            "not inherited (PhantomOps unavailable: HTTP 502)"
        );
        assert!(engine.configures().is_empty());
    }

    #[tokio::test]
    async fn asks_in_flight_are_shared_and_a_failed_refresh_keeps_the_last_good_answer() {
        let engine = FakeEngine::with_ops();
        let models = engine.platform_models();
        let (one, two) = tokio::join!(models.ask("ops"), models.ask("ops"));
        assert_eq!(one, two);
        assert_eq!(engine.asked("persona.platformModels").len(), 1);
        *engine.platform.lock().unwrap() = unreachable_server();
        assert!(!models.ask("ops").await.available);
        assert!(models.last("ops").await.available);
        models.forget("ops");
        assert!(!models.last("ops").await.available);
    }

    /// The startup pass over a voice store an older build left behind.
    async fn adopt(engine: &Arc<FakeEngine>, dir: &Path, picks: Value) -> Followers {
        let file = dir.join("voice.enc");
        if !file.exists() {
            let stored = json!({"defaults": {}, "voices": picks}).to_string();
            let sealed = crate::desktop::test_support::cipher().encrypt(&stored);
            std::fs::write(&file, sealed.unwrap()).unwrap();
        }
        let followers = Followers {
            voice: Some(engine.voice(dir)),
            ..Followers::default()
        };
        engine.clear();
        engine
            .platform_models()
            .adopt_contacts(&mut AdoptedFile::open(dir.join("adopted.json")), &followers)
            .await;
        followers
    }

    async fn ops_voice(followers: &Followers) -> Value {
        let voice = followers.voice.as_ref().unwrap();
        voice.contact(&json!(OPS), false).await.unwrap()["voice"].clone()
    }

    fn voice_off() -> Value {
        json!({"voice": {"tts": {"enabled": false}, "stt": {"enabled": false}}})
    }

    #[tokio::test]
    async fn startup_moves_a_phantomops_contact_onto_its_server_models_once() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), FakeEngine::with_ops());
        let followers = adopt(&engine, dir.path(), json!({})).await;
        assert_eq!(engine.configures(), [("ops".into(), inherited())]);
        assert_eq!(
            *lock(&followers.lines),
            ["ops: embeddings from PhantomOps, decision model from PhantomOps"]
        );
        // The file the TypeScript host reads and writes.
        let adopted = std::fs::read_to_string(dir.path().join("adopted.json")).unwrap();
        assert_eq!(adopted, r#"{"personas":["ops"]}"#);
        adopt(&engine, dir.path(), json!({})).await;
        assert!(engine.configures().is_empty());
    }

    #[tokio::test]
    async fn startup_drops_a_voice_the_server_lacks_and_keeps_one_it_offers() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), FakeEngine::with_ops());
        let picks = json!({"ops": "alloy", "plain": "alloy"});
        let followers = adopt(&engine, dir.path(), picks).await;
        assert_eq!(engine.last_config(), voice_off());
        assert_eq!(engine.configured(), ["ops", "ops"]);
        assert_eq!(ops_voice(&followers).await, "");

        let (dir, engine) = (tempfile::tempdir().unwrap(), FakeEngine::with_ops());
        let followers = adopt(&engine, dir.path(), json!({"ops": "echo"})).await;
        assert_eq!(
            engine.last_config(),
            json!({"voice": {
                "tts": {"enabled": true, "provider": "phantomops", "voice": "echo"},
                "stt": {"enabled": true, "provider": "phantomops"},
            }})
        );
        assert_eq!(ops_voice(&followers).await, "echo");
    }

    #[tokio::test]
    async fn startup_tries_again_next_time_when_the_move_did_not_happen() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), FakeEngine::with_ops());
        let available = engine.platform.lock().unwrap().clone();
        *engine.platform.lock().unwrap() = unreachable_server();
        adopt(&engine, dir.path(), json!({"ops": "alloy"})).await;
        assert!(engine.configures().is_empty());

        *engine.supported.lock().unwrap() = false;
        *engine.platform.lock().unwrap() = available;
        adopt(&engine, dir.path(), json!({})).await;
        assert!(engine.configures().is_empty());

        // The models went in but the voice did not: not moved yet.
        *engine.supported.lock().unwrap() = true;
        engine.script(|method, params| {
            (method == "persona.configure" && params["config"].get("voice").is_some())
                .then(|| Err(crate::desktop::CallError::new("engine", "busy")))
        });
        let followers = adopt(&engine, dir.path(), json!({})).await;
        assert_eq!(lock(&followers.lines).last().unwrap(), "ops: busy");

        engine.unscript();
        adopt(&engine, dir.path(), json!({})).await;
        assert_eq!(engine.configures().len(), 2);
    }

    #[test]
    fn a_broken_adopted_file_counts_as_none_yet() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("adopted.json");
        std::fs::write(&file, "{not json").unwrap();
        let mut store = AdoptedFile::open(file.clone());
        assert!(!store.has("ops"));
        store.add("ops").unwrap();
        assert!(AdoptedFile::open(file).has("ops"));
    }
}

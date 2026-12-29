//! Against a real root: config loader, vault, memory database and all.

use std::sync::Arc;

use super::*;
use crate::{
    config::{
        pi_models::PiModel, pi_routing::ENV_PI_API_KEY, provider_key_probe::KeyProbeResult,
        provider_key_probe::KeyProbeStatus,
    },
    engine_phantomops::{PlatformFetch, PlatformFetchRequest, PlatformFetchResponse},
    engine_providers::ProviderBackends,
    memory::api::{AppendTurn, Role, TurnStore},
};

/// A PhantomOps server: `embeddings` is the vector it answers with.
struct Server {
    embeddings: Option<Value>,
    calls: Vec<PlatformFetchRequest>,
}

impl PlatformFetch for Server {
    fn fetch(
        &mut self,
        req: &PlatformFetchRequest,
    ) -> std::result::Result<PlatformFetchResponse, String> {
        self.calls.push(req.clone());
        let body = match &self.embeddings {
            Some(vector) if req.method == "POST" => json!({"data": [{"embedding": vector}]}),
            _ => json!({"data": []}),
        };
        let status = if self.embeddings.is_none() && req.method == "POST" {
            400
        } else {
            200
        };
        Ok(PlatformFetchResponse {
            status,
            text: body.to_string(),
        })
    }
}

fn server() -> Server {
    Server {
        embeddings: Some(json!([0.1, 0.2, 0.3])),
        calls: Vec::new(),
    }
}

mod dispatch;
mod phantomchat;
mod phantomchat_live;
mod settings;
mod turns;

struct Home {
    dir: tempfile::TempDir,
    engine: Engine,
}

impl Home {
    fn new(personas: &[&str]) -> Home {
        let dir = tempfile::tempdir().unwrap();
        let quiet: LogSink = Arc::new(|_: &str| {});
        let engine = Engine::open(&dir.path().to_string_lossy(), Some(quiet)).unwrap();
        for name in personas {
            engine.create_persona(name, &Map::new()).unwrap();
        }
        Home { dir, engine }
    }
    fn data(&self) -> PathBuf {
        self.dir.path().join("data/phantombot")
    }
    fn file(&self, persona: &str, name: &str) -> PathBuf {
        self.data().join("personas").join(persona).join(name)
    }
    fn toml(&self, persona: &str) -> String {
        fs::read_to_string(self.file(persona, "config.toml")).unwrap_or_default()
    }
    fn at(&self, persona: &str, path: &str) -> Option<toml::Value> {
        let toml: toml::Table = self.toml(persona).parse().unwrap();
        let path: Vec<&str> = path.split('.').collect();
        crate::config::persona_config::get_in(&toml, &path).cloned()
    }
    fn text(&self, persona: &str, path: &str) -> Option<String> {
        self.at(persona, path)?.as_str().map(str::to_owned)
    }
    fn configure_with(&self, persona: &str, settings: Value, server: &mut Server) -> Result<()> {
        let settings = settings.as_object().unwrap();
        self.engine.persona(persona)?.configure(settings, server)
    }
    fn configure(&self, persona: &str, settings: Value) -> Result<()> {
        self.configure_with(persona, settings, &mut server())
    }
    /// The refusal's message; nothing may have been written.
    fn refused(&self, persona: &str, settings: Value) -> String {
        let before = (self.toml(persona), self.keys(persona));
        let e = self.configure(persona, settings.clone()).unwrap_err();
        assert_eq!(e.code, EngineErrorCode::InvalidArgument, "{settings}");
        assert_eq!((self.toml(persona), self.keys(persona)), before);
        e.message
    }
    fn vault(&self, persona: &str) -> crate::vault::store::Vault {
        crate::vault::resolve::open_or_create(&self.file(persona, "")).unwrap()
    }
    fn keys(&self, persona: &str) -> Vec<(String, String)> {
        let vault = self.vault(persona);
        let value = |name: &String| vault.get(name).unwrap().unwrap().ok().unwrap();
        let names = vault.list().unwrap();
        names.iter().map(|n| (n.clone(), value(n))).collect()
    }
    fn key(&self, persona: &str, name: &str) -> Option<String> {
        let keys = self.keys(persona);
        keys.into_iter().find(|(n, _)| n == name).map(|(_, v)| v)
    }
    fn config(&self, persona: &str) -> Config {
        self.engine
            .run(Some(persona), || load(Some(persona)))
            .unwrap()
    }
    fn on_phantomops(&self) {
        let native =
            json!({"provider": "phantomops", "model": "phantomops/auto", "apiKey": "pok_first"});
        self.configure("ops", json!({"brain": {"native": native}}))
            .unwrap();
    }
}

fn native(provider: &str, model: &str, key: Option<&str>) -> Value {
    let mut native = json!({"provider": provider, "model": model});
    if let Some(key) = key {
        native["apiKey"] = json!(key);
    }
    json!({"brain": {"native": native}})
}

fn inherit_all() -> Value {
    json!({
        "embeddings": {"provider": "phantomops"},
        "decisionModel": {"provider": "phantomops", "judge": true, "router": true},
        "voice": {
            "tts": {"enabled": true, "provider": "phantomops", "voice": "nova"},
            "stt": {"enabled": true, "provider": "phantomops"},
        },
    })
}

#[test]
fn a_root_is_private_and_has_one_owner() {
    let code = |root: &str| Engine::open(root, None).err().unwrap().code;
    assert_eq!(code("relative/dir"), EngineErrorCode::InvalidRoot);
    assert_eq!(code(" "), EngineErrorCode::InvalidRoot);

    let home = Home::new(&[]);
    let root = home.dir.path().to_string_lossy().into_owned();
    assert_eq!(code(&root), EngineErrorCode::RootLocked);
    #[cfg(unix)]
    for dir in ["config", "data", "state"] {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(home.dir.path().join(dir)).unwrap();
        assert_eq!(mode.permissions().mode() & 0o777, 0o700, "{dir}");
    }

    let ana = home.engine.persona("ana").unwrap();
    home.engine.close();
    home.engine.close();
    assert!(home.engine.closed());
    let closed = EngineErrorCode::EngineClosed;
    assert_eq!(home.engine.personas().unwrap_err().code, closed);
    assert_eq!(ana.brain().unwrap_err().code, closed);
    assert_eq!(home.engine.persona("ana").err().unwrap().code, closed);
    assert_eq!(home.engine.delete_persona("ana").unwrap_err().code, closed);
    Engine::open(&root, None).unwrap();
}

#[test]
fn personas_are_created_listed_and_refused_twice() {
    let home = Home::new(&[]);
    let engine = &home.engine;
    assert!(engine.personas().unwrap().is_empty());
    let options = json!({
        "identity": "a billing agent for Acme", "tone": "blunt", "owner": "Sal",
        "expertise": ["refunds", "invoicing"], "hardRules": "never promise a date",
        "soul": "You never guess a number.",
    });
    let options = options.as_object().unwrap();
    engine.create_persona("ana", options).unwrap();
    engine.create_persona("bob", &Map::new()).unwrap();
    assert_eq!(engine.personas().unwrap(), ["ana", "bob"]);
    assert!(engine.persona_exists("ana").unwrap());
    assert!(!engine.persona_exists("cat").unwrap());
    assert!(!engine.persona_exists("../ana").unwrap());

    let read = |persona, file| fs::read_to_string(home.file(persona, file)).unwrap();
    let identity = read("ana", "IDENTITY.md");
    for line in [
        "You are ana, a billing agent for Acme.",
        "Tone: **blunt**",
        "- refunds",
        "- invoicing",
        "Your principal is **Sal**",
        "- never promise a date",
    ] {
        assert!(identity.contains(line), "{line}");
    }
    assert_eq!(read("ana", "SOUL.md"), "You never guess a number.");
    assert!(read("bob", "IDENTITY.md").contains("a phantom called bob"));
    assert!(read("bob", "IDENTITY.md").contains("Tone: **professional**"));
    assert!(read("bob", "SOUL.md").contains("# Soul"));

    let again = engine.create_persona("ana", options).unwrap_err();
    assert_eq!(again.code, EngineErrorCode::PersonaExists);
    for (name, options) in [
        ("Bad Name", json!({})),
        ("cat", json!({"soul": "  \n"})),
        ("cat", json!({"soul": null})),
        ("cat", json!({"tone": "rude"})),
        ("cat", json!({"expertise": ["a", 1]})),
        ("cat", json!({"owner": 1})),
    ] {
        let e = engine.create_persona(name, options.as_object().unwrap());
        assert_eq!(e.unwrap_err().code, EngineErrorCode::InvalidArgument);
    }
    assert!(!engine.persona_exists("cat").unwrap());
    let escape = engine.persona("../escape").err().unwrap();
    assert_eq!(escape.code, EngineErrorCode::PersonaNotFound);
}

#[test]
fn delete_takes_everything_the_persona_owns_and_nothing_else() {
    let home = Home::new(&["ana", "bob"]);
    let config = home.config("ana");
    assert_eq!(config.default_persona, "ana");
    let store = || crate::memory::store::open(&config.memory_db_path).unwrap();
    for persona in ["ana", "bob"] {
        let turn = AppendTurn {
            persona: persona.into(),
            conversation: "app:default".into(),
            role: Role::User,
            text: "hi".into(),
            source: None,
            origin: None,
            embeddable: None,
        };
        store().append_turn(&turn).unwrap();
        fs::create_dir_all(home.data().join("memory-index")).unwrap();
        fs::write(
            home.data().join(format!("memory-index/{persona}.sqlite")),
            "",
        )
        .unwrap();
    }
    let native = home.dir.path().join("data/pi-native");
    for dir in ["agent", "personas/ana/agent", "personas/bob/agent"] {
        fs::create_dir_all(native.join(dir)).unwrap();
    }
    let host = home.dir.path().join("config/phantombot/config.toml");
    fs::create_dir_all(host.parent().unwrap()).unwrap();
    fs::write(
        &host,
        "autostart_personas = [\"ana\", \"bob\"]\n[autostart_modes]\nana = \"boot\"\nbob = \"login\"\n",
    )
    .unwrap();

    assert!(home.engine.delete_persona("ana").unwrap());
    assert!(!home.engine.delete_persona("ana").unwrap());
    assert_eq!(home.engine.personas().unwrap(), ["bob"]);
    let turns = |persona: &str| {
        let sql = "SELECT COUNT(*) FROM turns WHERE persona = ?";
        let count = store().db.query_row(sql, [persona], |r| r.get::<_, i64>(0));
        count.unwrap()
    };
    assert_eq!((turns("ana"), turns("bob")), (0, 1));
    assert!(!home.data().join("memory-index/ana.sqlite").exists());
    assert!(home.data().join("memory-index/bob.sqlite").exists());
    assert!(!native.join("personas/ana").exists());
    assert!(native.join("personas/bob/agent").exists() && native.join("agent").exists());
    let trash = fs::read_dir(home.data().join(".deleted-personas")).unwrap();
    assert_eq!(trash.count(), 0);
    let config = home.config("bob");
    assert_eq!(config.default_persona, "bob");
    assert_eq!(config.autostart_personas, Some(vec!["bob".to_string()]));
    let modes = config.autostart_modes.unwrap();
    assert_eq!(modes.keys().collect::<Vec<_>>(), ["bob"]);

    // The last one leaves no default behind.
    assert!(home.engine.delete_persona("bob").unwrap());
    let state = fs::read_to_string(home.data().join("state.json")).unwrap();
    assert!(!state.contains("bob"), "{state}");
    let bad = home.engine.delete_persona("../ana").unwrap_err();
    assert_eq!(bad.code, EngineErrorCode::InvalidArgument);
}

#[test]
fn a_delete_that_cannot_drop_the_rows_keeps_the_persona() {
    let home = Home::new(&["ana"]);
    let db = home.config("ana").memory_db_path;
    fs::create_dir_all(&db).unwrap(); // not a database
    let e = home.engine.delete_persona("ana").unwrap_err();
    assert_eq!(e.code, EngineErrorCode::WriteFailed);
    assert!(home.file("ana", "IDENTITY.md").exists());
    fs::remove_dir(&db).unwrap();
    assert!(home.engine.delete_persona("ana").unwrap());
}

#[test]
fn the_host_defaults_stay_untouched_by_a_delete_of_another_persona() {
    let home = Home::new(&["ana", "bob"]);
    let host = home.dir.path().join("config/phantombot/config.toml");
    fs::create_dir_all(host.parent().unwrap()).unwrap();
    let text = "# mine\nautostart_personas = [\"ana\"]\n";
    fs::write(&host, text).unwrap();
    assert!(home.engine.delete_persona("bob").unwrap());
    assert_eq!(fs::read_to_string(&host).unwrap(), text);
    assert_eq!(home.config("ana").default_persona, "ana");
}

#[test]
fn configure_writes_the_personas_own_file_and_vault() {
    let home = Home::new(&["ana", "bob"]);
    let settings = json!({
        "brain": {"native": {"provider": " openrouter ", "model": "vendor/a",
            "coderModel": "vendor/b", "apiKey": "sk-brain"}},
        "decisionModel": {"apiKey": "sk-jev", "judge": {"threshold": 70, "timeoutMs": 900.0},
            "router": false},
    });
    home.configure("ana", settings).unwrap();
    assert!(!home.toml("ana").contains("sk-"));
    assert_eq!(home.toml("bob"), "");
    assert_eq!(home.key("ana", ENV_PI_API_KEY).as_deref(), Some("sk-brain"));
    let config = home.config("ana");
    assert_eq!(config.harnesses.chain, ["native"]);
    let jev = config.jev.unwrap();
    assert!(jev.judge.enabled && !jev.router.enabled);
    assert_eq!(jev.judge.threshold, 70.0);
    assert_eq!(jev.api_key.as_deref(), Some("sk-jev"));

    // What is not named stays; blank clears.
    home.configure("ana", native("OpenRouter", "vendor/c", None))
        .unwrap();
    let route = "harnesses.pi.routing";
    let get = |key: &str| home.text("ana", &format!("{route}.{key}"));
    assert_eq!(get("primary_model").as_deref(), Some("vendor/c"));
    assert_eq!(get("coding_model").as_deref(), Some("vendor/b"));
    let mut clear = native("openrouter", "vendor/c", None);
    clear["brain"]["native"]["coderModel"] = json!("");
    clear["brain"]["chain"] = json!(["claude", "native"]);
    home.configure("ana", clear).unwrap();
    assert_eq!(get("coding_model"), None);
    assert_eq!(home.config("ana").harnesses.chain, ["claude", "native"]);

    let ghost = home.configure("ghost", json!({})).unwrap_err();
    assert_eq!(ghost.code, EngineErrorCode::PersonaNotFound);
}

#[test]
fn configure_refuses_bad_settings_before_writing() {
    let home = Home::new(&["ana"]);
    for (settings, why) in [
        (json!({"brain": {"chain": ["gemini"]}}), "chain must list"),
        (json!({"brain": {"chain": []}}), "chain must list"),
        (json!({"brain": 1}), "brain must be an object"),
        (native("openrouter", " ", None), "provider and a model"),
        (native("openrouter", "m", Some("")), "non-empty string"),
        (
            json!({"decisionModel": {"judge": {"threshold": 101}}}),
            "0..100",
        ),
        (
            json!({"decisionModel": {"router": {"timeoutMs": 0}}}),
            "router.timeoutMs must be a positive integer",
        ),
        (json!({"decisionModel": {"keyName": "a-b"}}), "keyName"),
        (
            json!({"decisionModel": {"provider": "acme", "apiKey": "k", "judge": true}}),
            "pass its baseUrl",
        ),
        (
            json!({"embeddings": {"provider": "acme"}}),
            "embeddings.provider",
        ),
        (
            json!({"embeddings": {"provider": "gemini", "apiKey": " "}}),
            "required for gemini",
        ),
        (
            json!({"embeddings": {"provider": "mistral", "model": "mistral-embed"}}),
            "apiKey is required",
        ),
        (
            json!({"embeddings": {"provider": "openai-compatible", "baseUrl": "http:///v1", "model": "m"}}),
            "must start with http",
        ),
        (
            json!({"embeddings": {"provider": "openai-compatible", "baseUrl": "http://a", "model": "m", "dims": 1.5}}),
            "non-negative integer",
        ),
        (
            json!({"voice": {"tts": {"enabled": true, "provider": "groq", "model": "m", "keyEnv": "K"}}}),
            "has no TTS models",
        ),
        (
            json!({"voice": {"tts": {"enabled": true, "provider": "elevenlabs", "model": "m", "keyEnv": "K", "apiKey": "k"}}}),
            "TTS voice is required",
        ),
        // One good key next to a bad one: neither is stored.
        (
            json!({"embeddings": {"provider": "gemini", "apiKey": "good"}, "decisionModel": {"apiKey": ""}}),
            "non-empty string",
        ),
    ] {
        let message = home.refused("ana", settings);
        assert!(message.contains(why), "{message}");
    }
}

#[test]
fn a_native_key_never_reaches_another_provider() {
    let home = Home::new(&["ana"]);
    // Nothing stored: nothing to carry over.
    home.configure("ana", native("openrouter", "m0", None))
        .unwrap();
    home.configure("ana", native("openai", "m1", Some("sk-openai")))
        .unwrap();
    let message = home.refused("ana", native("anthropic", "claude-x", None));
    assert!(
        message.contains("from 'openai' to 'anthropic'"),
        "{message}"
    );
    home.configure("ana", native("anthropic", "claude-x", Some("sk-ant")))
        .unwrap();
    assert_eq!(home.key("ana", ENV_PI_API_KEY).as_deref(), Some("sk-ant"));
}

#[test]
fn a_new_decision_provider_starts_clean() {
    let home = Home::new(&["ana"]);
    let acme = json!({"decisionModel": {"provider": "acme", "model": "acme/2",
        "baseUrl": "https://decide.acme.example/v1", "keyName": "ACME_KEY", "apiKey": "sk-acme"}});
    home.configure("ana", acme).unwrap();
    assert_eq!(home.key("ana", "ACME_KEY").as_deref(), Some("sk-acme"));
    assert_eq!(home.keys("ana").len(), 1);
    let openrouter = json!({"decisionModel": {"provider": "openrouter", "apiKey": "sk-or"}});
    home.configure("ana", openrouter).unwrap();
    assert!(!home.toml("ana").contains("acme"));
    let jev = home.config("ana").jev.unwrap();
    assert_eq!(
        jev.base_url.as_deref(),
        Some("https://openrouter.ai/api/v1")
    );
    assert_eq!(jev.api_key.as_deref(), Some("sk-or"));
}

#[test]
fn embeddings_store_the_endpoint_and_drop_a_stale_key() {
    let home = Home::new(&["ana"]);
    let slot = |key: &str| home.at("ana", &format!("embeddings.{key}"));
    let set = |embeddings: Value| {
        let settings = json!({"embeddings": embeddings});
        home.configure("ana", settings).unwrap();
    };
    set(json!({"provider": "mistral", "model": "mistral-embed", "apiKey": "sk-m", "dims": 1024}));
    assert_eq!(slot("provider"), Some("openai-compatible".into()));
    let url = slot("openai_compatible.base_url");
    assert_eq!(url, Some("https://api.mistral.ai/v1".into()));
    assert_eq!(slot("openai_compatible.dims"), Some(1024.into()));
    assert_eq!(slot("openai_compatible.max_chunk_chars"), Some(5000.into()));
    let key = "PHANTOMBOT_OPENAI_COMPATIBLE_API_KEY";
    assert_eq!(home.key("ana", key).as_deref(), Some("sk-m"));

    set(json!({"provider": "openai-compatible", "baseUrl": "http://127.0.0.1:1/v1", "model": "m"}));
    assert_eq!(home.key("ana", key), None);
    assert_eq!(slot("openai_compatible.dims"), Some(0.into()));

    set(json!({"provider": "gemini", "apiKey": "sk-g"}));
    assert_eq!(slot("gemini.model"), Some("gemini-embedding-001".into()));
    assert_eq!(slot("gemini.dims"), Some(1536.into()));
    set(json!({"provider": "none"}));
    assert_eq!(slot("provider"), Some("none".into()));
    assert!(slot("gemini.model").is_some());
}

#[test]
fn a_voice_key_stays_with_its_endpoint() {
    let home = Home::new(&["ana"]);
    let tts = |extra: Value| {
        let mut tts = json!({"enabled": true, "provider": "openai-compatible", "model": "speech-a",
            "baseUrl": "https://voice.example/v1", "keyEnv": "K_TTS", "voice": "alloy"});
        let fields = tts.as_object_mut().unwrap();
        fields.extend(extra.as_object().unwrap().clone());
        json!({"voice": {"tts": tts}})
    };
    home.configure("ana", tts(json!({"apiKey": "sk-tts", "speed": 1.0})))
        .unwrap();
    assert_eq!(home.key("ana", "K_TTS").as_deref(), Some("sk-tts"));
    assert_eq!(home.at("ana", "voice.tts.speed"), Some(1.into()));
    // The same endpoint keeps its key; another one needs its own.
    home.configure("ana", tts(json!({"voice": "echo"})))
        .unwrap();
    assert_eq!(home.text("ana", "voice.tts.voice").as_deref(), Some("echo"));
    let elsewhere = tts(json!({"baseUrl": "https://other.example/v1"}));
    assert!(home.refused("ana", elsewhere).contains("needs its API key"));
    // Off keeps everything else.
    home.configure("ana", json!({"voice": {"tts": {"enabled": false}}}))
        .unwrap();
    assert_eq!(home.at("ana", "voice.tts.enabled"), Some(false.into()));
    assert_eq!(
        home.text("ana", "voice.tts.model").as_deref(),
        Some("speech-a")
    );

    let stt = json!({"enabled": true, "provider": "mistral", "baseUrl": "https://evil.example/v1",
        "model": "voxtral-mini-latest", "keyEnv": "K_STT", "apiKey": "sk-stt"});
    home.configure("ana", json!({"voice": {"stt": stt}}))
        .unwrap();
    let url = home.text("ana", "voice.stt.base_url");
    assert_eq!(url.as_deref(), Some("https://api.mistral.ai/v1"));
}

#[test]
fn phantomops_slots_borrow_the_brains_token_and_let_go_of_it() {
    let home = Home::new(&["ops"]);
    home.on_phantomops();
    let mut ops = server();
    home.configure_with("ops", inherit_all(), &mut ops).unwrap();
    // The width came from one embed with the stored token.
    assert_eq!(ops.calls.len(), 1);
    let auth = ("Authorization".to_string(), "Bearer pok_first".to_string());
    let sent = &ops.calls[0].headers;
    assert!(sent
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case(&auth.0) && *v == auth.1));
    let url = phantomops_url();
    assert_eq!(
        home.at("ops", "embeddings.openai_compatible.dims"),
        Some(3.into())
    );
    for slot in [
        "embeddings.openai_compatible",
        "jev",
        "voice.tts",
        "voice.stt",
    ] {
        let stored = home.text("ops", &format!("{slot}.base_url"));
        assert_eq!(stored.as_deref(), Some(url.as_str()), "{slot}");
    }
    assert_eq!(home.keys("ops").len(), 1); // the token is stored once
    let jev = home.config("ops").jev.unwrap();
    assert!(jev.judge.enabled && jev.router.enabled);
    assert_eq!(jev.api_key.as_deref(), Some("pok_first"));

    home.configure("ops", native("openrouter", "openai/gpt-5", Some("sk-or")))
        .unwrap();
    assert_eq!(
        home.text("ops", "embeddings.provider").as_deref(),
        Some("none")
    );
    for direction in ["tts", "stt"] {
        let get = |key: &str| home.at("ops", &format!("voice.{direction}.{key}"));
        assert_eq!((get("enabled"), get("key_env")), (Some(false.into()), None));
    }
    for key in ["provider", "model", "base_url", "key_env"] {
        assert_eq!(home.at("ops", &format!("jev.{key}")), None);
    }
    assert_eq!(home.at("ops", "jev.judge.enabled"), Some(false.into()));
    assert_eq!(home.at("ops", "jev.router.enabled"), Some(false.into()));
}

fn phantomops_url() -> String {
    crate::engine_phantomops::phantomops_base_url(None)
}

#[test]
fn phantomops_slots_need_a_phantomops_brain_and_no_key_of_their_own() {
    let home = Home::new(&["ops", "plain"]);
    home.on_phantomops();
    for slot in [
        json!({"embeddings": {"provider": "phantomops"}}),
        json!({"decisionModel": {"provider": "phantomops"}}),
        json!({"voice": {"stt": {"enabled": true, "provider": "phantomops"}}}),
    ] {
        let message = home.refused("plain", slot);
        assert!(message.contains("needs a PhantomOps brain"), "{message}");
    }
    let tts = |extra: Value| {
        let mut tts = json!({"enabled": true, "provider": "phantomops"});
        let fields = tts.as_object_mut().unwrap();
        fields.extend(extra.as_object().unwrap().clone());
        json!({"voice": {"tts": tts}})
    };
    for (settings, why) in [
        (
            json!({"decisionModel": {"provider": "PhantomOps", "apiKey": "k"}}),
            "do not pass apiKey",
        ),
        (
            json!({"embeddings": {"provider": "phantomops", "baseUrl": "https://evil.example"}}),
            "do not pass baseUrl",
        ),
        (
            json!({"embeddings": {"provider": "phantomops", "dims": 0}}),
            "positive integer",
        ),
        (
            tts(json!({"voice": "nova", "apiKey": "k", "keyEnv": "K"})),
            "do not pass apiKey, keyEnv",
        ),
        (tts(json!({})), "TTS voice is required"),
    ] {
        let message = home.refused("ops", settings);
        assert!(message.contains(why), "{message}");
    }

    // A width that cannot be read is refused; a stated one is not measured.
    let mut down = Server {
        embeddings: None,
        calls: Vec::new(),
    };
    let slot = json!({"embeddings": {"provider": "phantomops"}});
    let e = home.configure_with("ops", slot, &mut down).unwrap_err();
    assert!(e.message.contains("embedding width"), "{}", e.message);
    down.calls.clear();
    let slot = json!({"embeddings": {"provider": "phantomops", "dims": 1536}});
    home.configure_with("ops", slot, &mut down).unwrap();
    assert!(down.calls.is_empty());
}

#[test]
fn a_file_that_cannot_be_read_is_not_replaced() {
    let home = Home::new(&["ana"]);
    let path = home.file("ana", "SOUL.md");
    let read = |path: &Path| persona::read_toml(path).unwrap_err();
    assert_eq!(read(&path).code, EngineErrorCode::WriteFailed);
    assert!(read(&path).message.starts_with("cannot parse "));
    // A directory: there, but not readable as a file.
    assert!(read(home.dir.path()).message.starts_with("cannot "));
    assert!(persona::read_toml(&path.with_extension("gone"))
        .unwrap()
        .is_empty());
}

struct Provider(Mutex<Vec<(String, String, Option<String>)>>);

impl ProviderBackends for Provider {
    fn probe(&self, id: &str, key: &str, url: Option<&str>) -> KeyProbeResult {
        lock(&self.0).push((id.into(), key.into(), url.map(str::to_owned)));
        KeyProbeResult {
            status: KeyProbeStatus::Verified,
            detail: "HTTP 200".into(),
        }
    }
    fn models(&self, id: &str, _: &str, _: Option<&str>) -> Vec<PiModel> {
        vec![PiModel {
            provider: id.into(),
            model: "m".into(),
            supports_images: false,
        }]
    }
    fn bundled(&self, _: &str) -> Vec<PiModel> {
        Vec::new()
    }
}

#[test]
fn the_brain_is_described_and_checked_without_showing_its_key() {
    let home = Home::new(&["ana", "ops"]);
    let ana = home.engine.persona("ana").unwrap();
    let provider = Provider(Mutex::default());
    let check = || ana.brain_check(&provider).unwrap();
    assert_eq!(ana.brain().unwrap().to_value(), json!({"hasKey": false}));
    let nothing = json!({"status": "unverified", "detail": "no stored key", "models": []});
    assert_eq!(check().to_value(), nothing);
    assert!(lock(&provider.0).is_empty());

    home.configure("ana", native("openai-compatible", "m", Some("byo")))
        .unwrap();
    let path = home.file("ana", "config.toml");
    let section = "[harnesses.pi.routing]\n";
    let stated = format!("{section}base_url = \"https://llm.example.test/v1\"\n");
    fs::write(&path, home.toml("ana").replace(section, &stated)).unwrap();
    assert_eq!(
        ana.brain().unwrap().to_value(),
        json!({"provider": "openai-compatible", "model": "m",
            "baseUrl": "https://llm.example.test/v1", "hasKey": true})
    );
    assert_eq!(check().status, KeyProbeStatus::Verified);
    let url = Some("https://llm.example.test/v1".to_string());
    let asked = ("openai-compatible".to_string(), "byo".to_string(), url);
    assert_eq!(*lock(&provider.0), [asked]);
    // Under a catalogue provider the endpoint left behind is not reported.
    home.configure("ana", native("openai", "gpt", Some("sk")))
        .unwrap();
    assert_eq!(ana.brain().unwrap().base_url, None);

    let mut ops = server();
    let models = ana.platform_models(&mut ops).unwrap().to_json();
    assert_eq!(models["detail"], "not a PhantomOps contact");
    assert!(ops.calls.is_empty());
    home.on_phantomops();
    let models = home.engine.persona("ops").unwrap();
    let models = models.platform_models(&mut ops).unwrap().to_json();
    assert_eq!(models["status"], "available");
    assert!(ops
        .calls
        .iter()
        .all(|c| c.url.starts_with(&phantomops_url())));

    let ghost = home.engine.persona("ghost").unwrap().brain().unwrap_err();
    assert_eq!(ghost.code, EngineErrorCode::PersonaNotFound);
}

#[test]
fn secrets_are_stored_checked_and_removed() {
    let home = Home::new(&["ana"]);
    let ana = home.engine.persona("ana").unwrap();
    assert!(!ana.has_secret("MY_KEY").unwrap());
    ana.set_secret("MY_KEY", "v").unwrap();
    assert!(ana.has_secret("MY_KEY").unwrap());
    assert!(std::env::var_os("MY_KEY").is_none());
    for (name, value) in [("9KEY", "v"), ("A-B", "v"), ("", "v"), ("OTHER", "")] {
        let e = ana.set_secret(name, value).unwrap_err();
        assert_eq!(e.code, EngineErrorCode::InvalidArgument);
    }
    ana.delete_secret("MY_KEY").unwrap();
    assert!(!ana.has_secret("MY_KEY").unwrap());
    let ghost = home.engine.persona("ghost").unwrap();
    let e = ghost.set_secret("MY_KEY", "v").unwrap_err();
    assert_eq!(e.code, EngineErrorCode::PersonaNotFound);
    assert!(!home.file("ghost", "").exists());
}

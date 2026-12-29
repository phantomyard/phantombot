//! A phantom's models as a whole: what a save keeps, tests and refuses.

use super::*;
use crate::{
    engine::{persona::Files, settings::Probes},
    engine_decision_models::DecisionModelBackends,
    engine_embeddings::EmbeddingsBackends,
    voice::{VoiceHttp, VoiceHttpReply},
};

/// Providers that accept every key but `bad`, and list `m1` and `m2`. Every
/// key they are sent is noted.
#[derive(Default)]
struct World {
    keys: Mutex<Vec<String>>,
}

impl World {
    fn probe(&self, key: &str) -> KeyProbeResult {
        lock(&self.keys).push(key.to_owned());
        KeyProbeResult {
            status: match key {
                "bad" => KeyProbeStatus::Invalid,
                _ => KeyProbeStatus::Verified,
            },
            detail: "HTTP".into(),
        }
    }
}

impl ProviderBackends for World {
    fn probe(&self, _: &str, key: &str, _: Option<&str>) -> KeyProbeResult {
        self.probe(key)
    }
    fn models(&self, id: &str, _: &str, _: Option<&str>) -> Vec<PiModel> {
        let model = |name: &str| PiModel {
            provider: id.into(),
            model: name.into(),
            supports_images: false,
        };
        vec![model("m1"), model("m2")]
    }
    fn bundled(&self, _: &str) -> Vec<PiModel> {
        Vec::new()
    }
}

impl DecisionModelBackends for World {
    fn probe(&self, _: &str, key: &str) -> KeyProbeResult {
        self.probe(key)
    }
    fn models(&self, _: &str, _: &str) -> Vec<String> {
        vec!["jev".into()]
    }
}

impl EmbeddingsBackends for World {
    fn gemini(&self, key: &str, _: &str, _: u64) -> std::result::Result<u64, String> {
        lock(&self.keys).push(key.to_owned());
        Ok(1536)
    }
    fn openai(
        &self,
        _: &str,
        _: &str,
        key: Option<&str>,
        _: u64,
    ) -> std::result::Result<u64, String> {
        lock(&self.keys).push(key.unwrap_or("").to_owned());
        Ok(768)
    }
    fn models(&self, _: &str, _: &str, _: u64) -> std::result::Result<Vec<String>, String> {
        Ok(vec!["bge".into()])
    }
}

struct NoVoice;

impl VoiceHttp for NoVoice {
    fn get(&mut self, _: &str, _: &[(&str, &str)]) -> VoiceHttpReply {
        VoiceHttpReply::Failed {
            message: "offline".into(),
        }
    }
    fn post(&mut self, _: &str, _: &[(&str, &str)], _: &str) -> VoiceHttpReply {
        VoiceHttpReply::Failed {
            message: "offline".into(),
        }
    }
}

fn with<T>(world: &World, f: impl FnOnce(&mut Probes<'_>) -> T) -> T {
    f(&mut Probes {
        brain: world,
        decision: world,
        embeddings: world,
        voice: &mut NoVoice,
        has_cli: &|_, id| id == "claude",
    })
}

impl Home {
    fn save(&self, world: &World, settings: Value) -> Result<()> {
        let persona = self.engine.persona("ana")?;
        let settings = settings.as_object().unwrap();
        with(world, |probes| {
            persona.settings_save(settings, probes, &mut server())
        })
    }
    fn settings(&self) -> Value {
        self.engine.persona("ana").unwrap().settings().unwrap()
    }
    /// This host's own config.toml, which every persona reads through.
    fn host(&self, text: &str) {
        let path = self.dir.path().join("config/phantombot/config.toml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
}

fn brain(chain: &[&str], provider: &str, model: &str, key: Option<&str>) -> Value {
    let mut settings = native(provider, model, key);
    settings["brain"]["chain"] = json!(chain);
    settings
}

#[test]
fn a_save_keeps_the_fallbacks_and_the_keys_it_does_not_name() {
    let (home, world) = (Home::new(&["ana"]), World::default());
    let both = ["claude", "native"];
    home.save(&world, brain(&both, "openrouter", "m1", Some("sk-1")))
        .unwrap();
    home.save(&world, brain(&both, "openrouter", "m2", None))
        .unwrap();
    let read = home.settings();
    assert_eq!(read["chain"], json!(both));
    assert_eq!(
        read["native"],
        json!({"provider": "openrouter", "model": "m2", "baseUrl": null, "hasKey": true})
    );
    assert_eq!(*lock(&world.keys), ["sk-1", "sk-1"]);
    assert_eq!(home.key("ana", ENV_PI_API_KEY).as_deref(), Some("sk-1"));

    // Only the order: the route and its key stay.
    let order = json!({"brain": {"chain": ["native", "claude"]}});
    home.save(&world, order).unwrap();
    assert_eq!(home.settings()["native"]["model"], "m2");
    assert_eq!(home.settings()["chain"], json!(["native", "claude"]));
}

#[test]
fn nothing_is_written_when_a_test_fails() {
    let (home, world) = (Home::new(&["ana"]), World::default());
    home.save(&world, brain(&["native"], "openrouter", "m1", Some("sk-1")))
        .unwrap();
    let before = (home.toml("ana"), home.keys("ana"));
    let on = |slot: Value| json!({ "decisionModel": slot });
    for (settings, why) in [
        (
            brain(&["native"], "openrouter", "m1", Some("bad")),
            "rejected this token",
        ),
        (
            brain(&["native"], "openrouter", "m9", None),
            "does not offer the model 'm9'",
        ),
        // The stored key is another provider's.
        (
            brain(&["native"], "anthropic", "m1", None),
            "Enter the anthropic token",
        ),
        (
            brain(&["codex", "native"], "openrouter", "m1", None),
            "codex is not installed",
        ),
        (
            on(json!({"provider": "typesafe", "model": "jev", "judge": true})),
            "no key to check",
        ),
        (
            on(json!({"provider": "typesafe", "model": "jev", "apiKey": "bad", "judge": true})),
            "the test failed",
        ),
        (
            json!({"embeddings": {"provider": "mistral", "apiKey": "k"}}),
            "choose a model",
        ),
        (
            json!({"voice": {"tts": {"enabled": true, "provider": "openai", "model": "t",
                "voice": "nova", "apiKey": "k"}}}),
            "Text to speech",
        ),
    ] {
        let e = home.save(&world, settings).unwrap_err();
        assert!(e.message.contains(why), "{}", e.message);
        assert_eq!((home.toml("ana"), home.keys("ana")), before);
    }
}

#[test]
fn a_slot_keeps_its_key_only_for_its_own_endpoint() {
    let (home, world) = (Home::new(&["ana"]), World::default());
    let slot = |provider: &str, key: Option<&str>| {
        let mut slot = json!({"provider": provider, "model": "bge"});
        if let Some(key) = key {
            slot["apiKey"] = json!(key);
        }
        json!({ "embeddings": slot })
    };
    home.save(&world, slot("mistral", Some("k-mistral")))
        .unwrap();
    home.save(&world, slot("mistral", None)).unwrap();
    let read = home.settings();
    assert_eq!(read["embeddings"]["model"], "bge");
    assert_eq!(read["embeddings"]["hasKey"], true);
    assert_eq!(
        home.at("ana", "embeddings.openai_compatible.dims"),
        Some(768.into())
    );

    lock(&world.keys).clear();
    assert!(home.save(&world, slot("openrouter", None)).is_err());
    // A preset's endpoint typed by hand is the same endpoint.
    let own = json!({"slot": "embeddings", "provider": "openai-compatible",
        "baseUrl": "https://api.mistral.ai/v1/", "model": "bge"});
    let elsewhere = json!({"slot": "embeddings", "provider": "openai-compatible",
        "baseUrl": "https://elsewhere.test/v1", "model": "bge"});
    let persona = home.engine.persona("ana").unwrap();
    for (slot, key) in [(own, "k-mistral"), (elsewhere, "")] {
        lock(&world.keys).clear();
        let slot = slot.as_object().unwrap();
        let answer = with(&world, |probes| persona.settings_check(slot, probes)).unwrap();
        assert_eq!(answer["ok"], true);
        assert_eq!(*lock(&world.keys), [key]);
        assert!(!answer.to_string().contains("k-mistral"));
    }
}

/// A headless phantom reads its models from the host's file. Changing them for
/// one phantom must leave that file and the other phantoms alone.
#[test]
fn what_the_host_file_says_is_read_kept_and_never_rewritten() {
    let (home, world) = (Home::new(&["ana", "bob"]), World::default());
    let host = "[harnesses]\nchain = [\"claude\", \"native\"]\n\
        [harnesses.claude]\nmodel = \"opus\"\n\
        [harnesses.pi.routing]\nprovider = \"openrouter\"\nprimary_model = \"m1\"\n\
        coding_model = \"code\"\n\
        [jev]\nprovider = \"openrouter\"\nmodel = \"jev\"\n[jev.judge]\nenabled = true\nthreshold = 70\n";
    home.host(host);
    home.engine
        .persona("ana")
        .unwrap()
        .set_secret(ENV_PI_API_KEY, "sk-1")
        .unwrap();
    let read = home.settings();
    assert_eq!(read["chain"], json!(["claude", "native"]));
    assert_eq!(read["native"]["model"], "m1");
    assert_eq!(read["decisionModel"]["enabled"], true);

    // The host's provider owns the stored key, though ana's file is empty.
    let e = home
        .configure("ana", native("anthropic", "m1", None))
        .unwrap_err();
    assert!(
        e.message.contains("belongs to 'openrouter'"),
        "{}",
        e.message
    );

    let mut change = brain(&["claude", "native"], "openrouter", "m2", None);
    change["brain"]["native"]["coderModel"] = json!("");
    home.save(&world, change).unwrap();
    let path = home.dir.path().join("config/phantombot/config.toml");
    assert_eq!(fs::read_to_string(path).unwrap(), host);
    assert_eq!(home.toml("bob"), "");
    // Only what differs is written; the dropped coding model reads as unset.
    let own: toml::Table = home.toml("ana").parse().unwrap();
    let expected: toml::Table =
        "[harnesses.pi.routing]\nprimary_model = \"m2\"\ncoding_model = \"\"\n"
            .parse()
            .unwrap();
    assert_eq!(own, expected);
    let config = home.config("ana");
    assert_eq!(config.harnesses.chain, ["claude", "native"]);
    assert_eq!(config.jev.unwrap().judge.threshold, 70.0);

    // Off for ana stays on for bob.
    let off = json!({"decisionModel": {"judge": false, "router": false}});
    home.save(&world, off).unwrap();
    assert_eq!(home.settings()["decisionModel"]["enabled"], false);
    assert!(home.config("bob").jev.unwrap().judge.enabled);
}

/// The hidden command works on the files alone, without opening an engine.
#[test]
fn the_same_rules_hold_without_an_engine() {
    let (home, world) = (Home::new(&["ana"]), World::default());
    let settings = brain(&["native"], "openrouter", "m1", Some("sk-1"));
    home.engine
        .run(None, || {
            let files = Files { name: "ana" };
            files.write_settings(settings.as_object().unwrap(), &mut server())
        })
        .unwrap();
    assert_eq!(home.settings()["native"]["model"], "m1");
    assert_eq!(world.keys.into_inner().unwrap().len(), 0);
}

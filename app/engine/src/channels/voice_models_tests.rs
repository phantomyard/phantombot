//! `tests/engine-voice.test.ts` ("remote model-only control …") and the
//! voice-control half of `tests/channels-phantomchat-channel.test.ts`.

use std::{cell::RefCell, sync::Mutex};

use nostr::nips::nip19::ToBech32;

use super::*;
use crate::{
    channels::phantomchat::crypto::unwrap_nip17,
    engine_scope::{run_in_engine_scope, EngineScope},
};

const URL: &str = "https://audio.example/v1";
const PERSONA: &str = "voice";

type Calls = Arc<Mutex<Vec<String>>>;

/// The provider the TypeScript test serves: two speech models with one voice
/// each, one transcription model.
struct Provider {
    calls: Calls,
    /// The speech endpoint refuses every voice.
    reject_voice: bool,
}

impl VoiceHttp for Provider {
    fn get(&mut self, url: &str, headers: &[(&str, &str)]) -> VoiceHttpReply {
        self.calls.lock().unwrap().push(url.to_owned());
        let json = if url.starts_with("https://api.elevenlabs.io/") {
            json!({"voices": [{"voice_id": "daniel"}, {"voice_id": "rachel"}]})
        } else {
            json!({"data": [
                {"id": "speech-a", "architecture": {"output_modalities": ["speech"]}, "supported_voices": ["alloy"]},
                {"id": "speech-b", "architecture": {"output_modalities": ["speech"]}, "supported_voices": ["echo"]},
                {"id": "speech-c", "architecture": {"output_modalities": ["speech"]}},
                {"id": "transcribe-a", "architecture": {"output_modalities": ["transcription"]}},
                {"id": "chat-model", "architecture": {"output_modalities": ["text"]}},
            ]})
        };
        let denied = headers.iter().any(|(_, v)| v.ends_with("invalid"));
        VoiceHttpReply::Response {
            status: if denied { 401 } else { 200 },
            json: Some(json),
        }
    }
    fn post(&mut self, url: &str, _: &[(&str, &str)], body: &str) -> VoiceHttpReply {
        self.calls.lock().unwrap().push(format!("{url} {body}"));
        VoiceHttpReply::Response {
            status: if self.reject_voice { 400 } else { 200 },
            json: Some(json!({"error": {"message": "unknown voice"}})),
        }
    }
}

struct Host {
    root: tempfile::TempDir,
    key: Mutex<Option<&'static str>>,
    calls: Calls,
    reject_voice: bool,
    /// Runs inside `load`, for the shutdown race.
    on_load: Mutex<Option<Box<dyn FnMut() + Send>>>,
}

impl Host {
    fn new(toml: &str) -> Self {
        let host = Self {
            root: tempfile::tempdir().unwrap(),
            key: Mutex::new(Some("test-key")),
            calls: Calls::default(),
            reject_voice: false,
            on_load: Mutex::new(None),
        };
        let path = host.path();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, toml).unwrap();
        host
    }
    fn path(&self) -> std::path::PathBuf {
        let data = self.root.path().join("data/phantombot/personas");
        persona_config_path(&data, PERSONA)
    }
    fn file(&self) -> String {
        std::fs::read_to_string(self.path()).unwrap()
    }
}

impl VoiceModelsHost for Host {
    fn load(&self) -> Result<Config, String> {
        if let Some(hook) = self.on_load.lock().unwrap().as_mut() {
            hook();
        }
        let dir = |name: &str| self.root.path().join(name).to_string_lossy().into_owned();
        let scope = EngineScope {
            config_home: dir("cfg"),
            data_home: dir("data"),
            state_home: dir("state"),
            log_sink: None,
            persona: None,
        };
        run_in_engine_scope(scope, || crate::config::load(Some(PERSONA))).map_err(|e| e.to_string())
    }
    fn secret(&self, _: &Config, name: &str) -> Option<String> {
        assert!(
            name.starts_with("VOICE_") || name == ELEVENLABS_KEY_ENV,
            "{name}"
        );
        self.key.lock().unwrap().map(str::to_owned)
    }
    fn http(&self, _: Instant) -> Box<dyn VoiceHttp> {
        Box::new(Provider {
            calls: self.calls.clone(),
            reject_voice: self.reject_voice,
        })
    }
}

fn split_config() -> String {
    format!(
        "[voice.tts]\nenabled = true\nprovider = \"openai-compatible\"\nbase_url = \"{URL}\"\nkey_env = \"VOICE_TTS_KEY\"\nmodel = \"speech-a\"\nvoice = \"alloy\"\n\
         [voice.stt]\nenabled = true\nprovider = \"openai-compatible\"\nbase_url = \"{URL}\"\nkey_env = \"VOICE_STT_KEY\"\nmodel = \"transcribe-a\"\n"
    )
}

struct App<'a> {
    owner: Keys,
    handler: VoiceModels,
    replies: mpsc::UnboundedReceiver<Event>,
    voice: &'a RefCell<Value>,
}

impl App<'_> {
    fn rumor(&self, from: &Keys, content: &str, age: u64) -> Rumor {
        let now = crate::js::now_ms() as u64 - age * 1000;
        create_rumor(from, content, vec![], now).unwrap()
    }
    fn send(&self, method: &str, models: Value) {
        let body = json!({"type": "phantomchat-voice-models", "id": "request-1", "method": method, "models": models});
        self.handler
            .handle(&self.rumor(&self.owner, &body.to_string(), 0));
    }
    async fn reply(&mut self) -> Value {
        let event = self.replies.recv().await.unwrap();
        let rumor = unwrap_nip17(&event, &self.owner).unwrap();
        assert!(is_voice_models_rumor(&rumor.tags));
        assert!(!rumor.content.contains("test-key"));
        let reply: Value = serde_json::from_str(&rumor.content).unwrap();
        assert_eq!(reply["id"], "request-1");
        reply
    }
    async fn ask(&mut self, method: &str, models: Value) -> Value {
        self.send(method, models);
        self.reply().await
    }
}

/// Run `body` as the app next to the worker; returns once the worker ended.
fn with_app(host: Arc<Host>, body: impl AsyncFnOnce(App<'_>)) {
    let owner = Keys::generate();
    let npub = owner.public_key().to_bech32().unwrap();
    let voice = RefCell::new(Value::Null);
    let (sent, replies) = mpsc::unbounded_channel();
    let (handler, worker) = voice_models(
        PERSONA.into(),
        &[npub],
        Keys::generate(),
        host,
        |v| *voice.borrow_mut() = v,
        async |event| sent.send(event).unwrap_or_default(),
    );
    let app = App {
        owner,
        handler,
        replies,
        voice: &voice,
    };
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(async { tokio::join!(worker, body(app)) });
}

fn tts(model: &str) -> Value {
    json!({"enabled": true, "provider": "openai-compatible", "baseUrl": URL, "model": model})
}

#[test]
fn both_tags_mark_a_voice_control_rumor() {
    let tags = |list: &[[&str; 2]]| -> Vec<Vec<String>> {
        list.iter().map(|t| t.map(str::to_owned).to_vec()).collect()
    };
    assert!(is_voice_models_rumor(&tags(&[
        ["phantomchat-voice-models", "1"],
        ["control", "true"]
    ])));
    assert!(!is_voice_models_rumor(&tags(&[["control", "true"]])));
    assert!(!is_voice_models_rumor(&tags(&[[
        "phantomchat-voice-models",
        "1"
    ]])));
}

#[test]
fn remote_control_persists_disables_restores_and_never_returns_keys() {
    let host = Arc::new(Host::new(&split_config()));
    with_app(host.clone(), async |mut app| {
        let got = app.ask("get", Value::Null).await;
        assert_eq!(got["ok"], true);
        assert_eq!(got["value"]["tts"]["voices"], json!(["alloy"]));
        assert_eq!(
            got["value"]["stt"],
            json!({"available": true, "enabled": true, "provider": "openai-compatible", "baseUrl": URL,
                "model": "transcribe-a", "models": [{"id": "transcribe-a", "voices": []}], "voices": []})
        );

        // The old voice is not offered by the new model: its own is taken.
        let set = app.ask("set", json!({"tts": tts("speech-b")})).await;
        assert_eq!(set["value"]["tts"]["model"], "speech-b");
        assert_eq!(app.voice.borrow()["tts"]["model"], "speech-b");
        assert_eq!(app.voice.borrow()["tts"]["voice"], "echo");
        assert_eq!(app.voice.borrow()["tts"]["keyEnv"], "VOICE_TTS_KEY");
        assert_eq!(app.voice.borrow()["stt"]["model"], "transcribe-a");

        let off = json!({"tts": {"enabled": false}, "stt": {"enabled": false}});
        assert_eq!(app.ask("set", off).await["ok"], true);
        assert_eq!(app.voice.borrow()["tts"]["enabled"], false);
        assert_eq!(app.voice.borrow()["tts"]["model"], "speech-b");
        let got = app.ask("get", Value::Null).await;
        assert_eq!(got["value"]["tts"]["available"], true);
        assert_eq!(got["value"]["tts"]["enabled"], false);

        assert_eq!(
            app.ask("set", json!({"tts": tts("speech-a")})).await["ok"],
            true
        );
        assert_eq!(app.voice.borrow()["tts"]["enabled"], true);
    });
    assert!(!host.file().contains("test-key"));
}

#[test]
fn incompatible_settings_are_refused_and_change_nothing() {
    let host = Arc::new(Host::new(&split_config()));
    let before = host.file();
    with_app(host.clone(), async |mut app| {
        let with = |key: &str, value: Value| {
            let mut t = tts("speech-a");
            t[key] = value;
            json!({"tts": t})
        };
        for models in [
            with("baseUrl", json!("https://wrong.example/v1")),
            with("provider", json!("elevenlabs")),
            with("model", json!("no-such-model")),
            with("model", Value::Null),
            with("enabled", json!("yes")),
            json!({}),
        ] {
            let reply = app.ask("set", models.clone()).await;
            assert_eq!(reply["ok"], false, "{models}");
            assert_eq!(reply["error"], FAILED);
        }
        *host.key.lock().unwrap() = Some("invalid");
        assert_eq!(
            app.ask("set", json!({"tts": tts("speech-a")})).await["ok"],
            false
        );
        *host.key.lock().unwrap() = None;
        assert_eq!(
            app.ask("set", json!({"tts": tts("speech-a")})).await["ok"],
            false
        );
        let got = app.ask("get", Value::Null).await;
        assert_eq!(got["value"]["tts"], json!({"available": false}));
        assert_eq!(*app.voice.borrow(), Value::Null);
    });
    assert_eq!(host.file(), before);
}

#[test]
fn a_voice_the_catalogue_does_not_list_is_proved_first() {
    for reject_voice in [false, true] {
        let mut host = Host::new(&split_config());
        host.reject_voice = reject_voice;
        let host = Arc::new(host);
        with_app(host.clone(), async |mut app| {
            // speech-c publishes no voices, so the menu is the fallback list.
            let reply = app.ask("set", json!({"tts": tts("speech-c")})).await;
            assert_eq!(reply["ok"], !reject_voice);
        });
        let calls = host.calls.lock().unwrap();
        let proof = calls.iter().find(|c| c.contains("/audio/speech")).unwrap();
        assert!(
            proof.contains(r#""model":"speech-c","voice":"alloy""#),
            "{proof}"
        );
    }
}

#[test]
fn switching_off_the_one_provider_block_keeps_its_choices() {
    let host = Arc::new(Host::new(
        "[voice]\nprovider = \"elevenlabs\"\n[voice.elevenlabs]\nvoice_id = \"rachel\"\n",
    ));
    with_app(host, async |mut app| {
        let off = json!({"tts": {"enabled": false}});
        assert_eq!(app.ask("set", off).await["ok"], true);
        assert_eq!(
            app.voice.borrow()["tts"],
            json!({"enabled": false, "provider": "elevenlabs", "keyEnv": ELEVENLABS_KEY_ENV,
                "model": "eleven_turbo_v2_5", "voice": "rachel"})
        );
        // The other direction still runs on the one-provider block.
        let got = app.ask("get", Value::Null).await;
        assert_eq!(got["value"]["tts"]["voices"], json!(["daniel", "rachel"]));
        assert_eq!(got["value"]["stt"]["model"], "scribe_v1");
        assert_eq!(got["value"]["stt"]["enabled"], true);
    });
}

#[test]
fn strangers_stale_malformed_and_oversized_requests_are_dropped() {
    let host = Arc::new(Host::new(&split_config()));
    with_app(host.clone(), async |mut app| {
        let body = |id: &str, method: &str| {
            json!({"type": "phantomchat-voice-models", "id": id, "method": method}).to_string()
        };
        let ok = body("request-1", "get");
        app.handler.handle(&app.rumor(&Keys::generate(), &ok, 0));
        for (content, age) in [
            (ok.clone(), 120),
            ("malformed".into(), 0),
            (body("not/an/id", "get"), 0),
            (body("request-1", "delete"), 0),
            (ok.replace("voice-models", "other"), 0),
            (format!("{ok}{}", " ".repeat(MAX_CONTENT)), 0),
        ] {
            app.handler.handle(&app.rumor(&app.owner, &content, age));
        }
        assert_eq!(app.handler.state.pending.load(Ordering::SeqCst), 0);
        // Only four requests wait at a time.
        for _ in 0..6 {
            app.send("get", Value::Null);
        }
        assert_eq!(
            app.handler.state.pending.load(Ordering::SeqCst),
            MAX_PENDING
        );
        for _ in 0..MAX_PENDING {
            assert_eq!(app.reply().await["ok"], true);
        }
        drop(app.handler);
        assert!(app.replies.try_recv().is_err());
    });
}

#[test]
fn closing_skips_the_queue_and_never_writes_after() {
    let host = Arc::new(Host::new(&split_config()));
    let before = host.file();
    let loads = Arc::new(AtomicUsize::new(0));
    with_app(host.clone(), async |mut app| {
        let (state, count) = (app.handler.state.clone(), loads.clone());
        *host.on_load.lock().unwrap() = Some(Box::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
            state.closed.store(true, Ordering::SeqCst);
        }));
        app.send("set", json!({"tts": tts("speech-b")}));
        app.send("set", json!({"tts": tts("speech-b")}));
        // The first is in progress when the channel closes, the second waits.
        while loads.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        drop(app.handler);
        assert!(app.replies.try_recv().is_err());
    });
    assert_eq!(loads.load(Ordering::SeqCst), 1);
    assert_eq!(host.file(), before);
}

#[test]
fn an_endpoint_with_credentials_or_a_query_is_refused() {
    for bad in [
        "ftp://a/v1",
        "https://u:p@a/v1",
        "https://a/v1?k=1",
        "https://a/v1#x",
        "nope",
    ] {
        assert!(validate_voice_endpoint(bad).is_err(), "{bad}");
    }
    assert!(validate_voice_endpoint("http://127.0.0.1:8080/v1").is_ok());
}

#[test]
fn a_spent_deadline_ends_the_request() {
    let mut http = DeadlineVoiceHttp(Instant::now());
    let reply = http.get("http://127.0.0.1:9/models", &[]);
    assert!(matches!(reply, VoiceHttpReply::Failed { .. }));
}

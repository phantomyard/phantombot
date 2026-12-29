//! A scripted engine and a readable cipher for the desktop tests.

use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex},
};

use futures_util::FutureExt;
use nostr::{nips::nip19::ToBech32, PublicKey};
use serde_json::{json, Value};
use tokio::sync::watch;

use super::{
    platform_models::PlatformModels, voice_models::VoiceModels, CallError, CallResult, EngineCall,
    KeyCipher, Log,
};

/// The contact behind persona `ops`.
pub const OPS: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
/// The contact behind persona `alpha`.
pub const ALPHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// Reversible, so a test can prove a file never holds the plain text.
pub struct FakeCipher {
    pub available: bool,
}

impl KeyCipher for FakeCipher {
    fn available(&self) -> bool {
        self.available
    }
    fn encrypt(&self, plain: &str) -> Result<Vec<u8>, String> {
        let reversed: String = plain.chars().rev().collect();
        Ok(format!("enc:{reversed}").into_bytes())
    }
    fn decrypt(&self, encrypted: &[u8]) -> Result<String, String> {
        let text = std::str::from_utf8(encrypted).map_err(|e| e.to_string())?;
        let reversed = text.strip_prefix("enc:").ok_or("bad")?;
        Ok(reversed.chars().rev().collect())
    }
}

pub fn cipher() -> Arc<dyn KeyCipher> {
    Arc::new(FakeCipher { available: true })
}

pub fn no_keystore() -> Arc<dyn KeyCipher> {
    Arc::new(FakeCipher { available: false })
}

type Script = Box<dyn Fn(&str, &Value) -> Option<CallResult> + Send + Sync>;

/// An engine that answers from its fields and records every call.
pub struct FakeEngine {
    /// persona -> brain provider.
    pub brains: Mutex<BTreeMap<String, String>>,
    /// Whether the engine has PhantomOps platform models.
    pub supported: Mutex<bool>,
    /// What `persona.platformModels` answers for a PhantomOps persona.
    pub platform: Mutex<Value>,
    pub calls: Mutex<Vec<(String, Value)>>,
    pub logs: Mutex<Vec<String>>,
    /// Asked before the fields; `None` falls through to them.
    script: Mutex<Option<Script>>,
    /// `persona.platformModels` waits while this is true (a slow server).
    gate: watch::Sender<bool>,
}

impl FakeEngine {
    pub fn new(brains: &[(&str, &str)]) -> Arc<Self> {
        Arc::new(Self {
            brains: Mutex::new(
                brains
                    .iter()
                    .map(|(persona, brain)| (persona.to_string(), brain.to_string()))
                    .collect(),
            ),
            supported: Mutex::new(true),
            platform: Mutex::new(json!({
                "status": "available", "detail": "", "embeddings": "openai/te3",
                "embeddingsDims": 1536, "decision": "typesafe/jev-1.13",
                "tts": {"model": "openai/tts", "voices": ["nova", "echo"]}, "stt": "openai/whisper",
            })),
            calls: Mutex::default(),
            logs: Mutex::default(),
            script: Mutex::new(None),
            gate: watch::Sender::new(false),
        })
    }

    /// `ops` on PhantomOps, `plain` on another provider.
    pub fn with_ops() -> Arc<Self> {
        Self::new(&[("ops", "phantomops"), ("plain", "openrouter")])
    }

    pub fn script(
        &self,
        script: impl Fn(&str, &Value) -> Option<CallResult> + Send + Sync + 'static,
    ) {
        *self.script.lock().unwrap() = Some(Box::new(script));
    }

    /// Refuses `method`, for `persona` or for everyone.
    pub fn refuse(
        &self,
        method: &'static str,
        persona: Option<&'static str>,
        message: &'static str,
    ) {
        self.script(move |asked, params| {
            let hit = asked == method && persona.is_none_or(|persona| params["persona"] == persona);
            hit.then(|| Err(CallError::new("engine", message)))
        });
    }

    pub fn unscript(&self) {
        *self.script.lock().unwrap() = None;
    }

    pub fn hold_server(&self) {
        self.gate.send_replace(true);
    }

    pub fn release_server(&self) {
        self.gate.send_replace(false);
    }

    pub fn call(self: &Arc<Self>) -> EngineCall {
        let engine = self.clone();
        Arc::new(move |method, params| {
            let engine = engine.clone();
            let method = method.to_owned();
            async move {
                engine
                    .calls
                    .lock()
                    .unwrap()
                    .push((method.clone(), params.clone()));
                if method == "persona.platformModels" {
                    let mut gate = engine.gate.subscribe();
                    gate.wait_for(|held| !held).await.unwrap();
                }
                tokio::task::yield_now().await;
                let scripted = match &*engine.script.lock().unwrap() {
                    Some(script) => script(&method, &params),
                    None => None,
                };
                scripted.unwrap_or_else(|| engine.answer(&method, &params))
            }
            .boxed()
        })
    }

    fn answer(&self, method: &str, params: &Value) -> CallResult {
        let brains = self.brains.lock().unwrap();
        let persona = params["persona"].as_str().unwrap_or("");
        let supported = *self.supported.lock().unwrap();
        let tts = params["modality"] == "tts";
        Ok(match method {
            "personas.list" => json!(brains.keys().collect::<Vec<_>>()),
            "persona.brain" => json!({"provider": brains.get(persona), "hasKey": true}),
            "platformModels.supported" => supported.into(),
            "persona.platformModels" if !supported => {
                return Err(CallError::new("not_supported", "Update the engine"))
            }
            "persona.platformModels" if brains.get(persona).is_some_and(|b| b == "phantomops") => {
                self.platform.lock().unwrap().clone()
            }
            "persona.platformModels" => {
                json!({"status": "unavailable", "detail": "not a PhantomOps contact"})
            }
            "persona.phantomchat.info" => json!({"npub": match persona {
                "ops" => Some(npub(OPS)),
                "alpha" => Some(npub(ALPHA)),
                _ => None,
            }}),
            "persona.phantomchat.status" => json!({"state": "running"}),
            "voiceModels.providers" => json!([
                {"id": "openai", "label": "OpenAI", "modalities": ["tts", "stt"]},
                {"id": "groq", "label": "Groq", "modalities": ["stt"]},
            ]),
            "voiceModels.check" => json!({
                "ok": params["apiKey"] != "bad",
                "models": if tts {
                    json!([{"id": "tts-a", "voices": ["alloy"]}, {"id": "tts-b", "voices": ["echo"]}])
                } else {
                    json!([{"id": "stt-a", "voices": []}])
                },
                "voices": match (tts, params["model"] == "tts-b") {
                    (true, true) => json!(["echo"]),
                    (true, false) => json!(["alloy"]),
                    _ => json!([]),
                },
            }),
            "decisionModels.check" => json!({
                "status": "verified", "detail": "ok", "models": ["typesafe/jev-1.13", "liquid/d1"],
            }),
            "embeddings.check" => json!({
                "status": "verified", "detail": "embedded (768 dims)", "models": ["bge-m3"], "dims": 768,
            }),
            "persona.settings" => json!({"chain": ["native"]}),
            "persona.settingsCheck" => json!({"ok": true, "models": ["m"]}),
            "persona.configure" | "persona.settingsSave" | "persona.memory.refresh" => Value::Null,
            other => {
                return Err(CallError::new(
                    "invalid_argument",
                    format!("unexpected {other}"),
                ))
            }
        })
    }

    /// The params of every call to `method`, in order.
    pub fn asked(&self, method: &str) -> Vec<Value> {
        let calls = self.calls.lock().unwrap();
        calls
            .iter()
            .filter(|(name, _)| name == method)
            .map(|(_, params)| params.clone())
            .collect()
    }

    /// `(persona, config)` of every `persona.configure`, in order.
    pub fn configures(&self) -> Vec<(String, Value)> {
        self.asked("persona.configure")
            .into_iter()
            .map(|p| {
                (
                    p["persona"].as_str().unwrap().to_owned(),
                    p["config"].clone(),
                )
            })
            .collect()
    }

    pub fn configured(&self) -> Vec<String> {
        self.configures()
            .into_iter()
            .map(|(name, _)| name)
            .collect()
    }

    pub fn last_config(&self) -> Value {
        self.configures().pop().expect("nothing configured").1
    }

    pub fn clear(&self) {
        self.calls.lock().unwrap().clear();
    }

    pub fn log(self: &Arc<Self>) -> Log {
        let engine = self.clone();
        Arc::new(move |line| engine.logs.lock().unwrap().push(line.to_owned()))
    }

    pub fn platform_models(self: &Arc<Self>) -> PlatformModels {
        PlatformModels::new(self.call())
    }

    pub fn voice(self: &Arc<Self>, dir: &Path) -> VoiceModels {
        VoiceModels::open(dir.join("voice.enc"), cipher(), self.platform_models()).unwrap()
    }
}

pub fn npub(pubkey: &str) -> String {
    PublicKey::from_hex(pubkey).unwrap().to_bech32().unwrap()
}

pub fn read(file: &Path) -> String {
    std::fs::read_to_string(file).unwrap()
}

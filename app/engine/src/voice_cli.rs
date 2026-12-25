//! `phantombot voice` (`src/cli/voice.ts`, R7): configure one persona's
//! speech-to-text / text-to-speech provider — ElevenLabs, an OpenAI-compatible
//! endpoint, or none.
//!
//! The walkthrough is `tui::voice_flow` (R8), the flow the TS terminal path
//! drives through `runStandaloneFlow`; this module is its CLI head: the
//! provider question, the questions through [`Prompter`]
//! ([`crate::cli_prompt`]), the live probes ([`crate::voice`]) and the WRITE
//! path ([`apply_voice_config`]): `[voice]` in the PERSONA'S config.toml, then
//! the key in that persona's encrypted vault — never a plaintext `.env`.
//!
//! Recorded divergences:
//! - the questions are plain lines, not screens/clack boxes; the TS non-TTY
//!   clack branch asks for the same settings, so both TS branches collapse
//!   onto the one flow here;
//! - a list the TUI makes filterable (`q.search`) is a numbered list;
//! - the Rust vault only opens an EXISTING vault
//!   ([`crate::vault::store::Vault::open_existing`]), where TS creates a missing
//!   one: for a persona without a vault the save fails and says so.

use std::io::Write;

use serde_json::Value;

use crate::cli_prompt::{ChoosePrompt, ConfirmPrompt, PromptOption, Prompter, ValuePrompt};
use crate::cli_restart::maybe_prompt_restart;
use crate::config::persona_config::{persona_config_path, set_in, update_config_toml};
use crate::config::Config;
use crate::decision_model_cli::{set_persona_secret, SetSecretResult};
use crate::embedding_cli::{find_stored_openai_compatible, persona_vault_secret};
use crate::services::lifecycle::ServiceControl;
use crate::tui::voice_flow::{
    configure_voice, ChooseInput, ConfirmInput, KeyValidation, StoredCredential, ValueInput,
    VoiceFlowDeps, VoiceFlowResult, VoiceQuestions,
};
use crate::voice::{
    env_key_for_provider, fetch_open_ai_audio_models, fetch_open_ai_voice_options,
    validate_elevenlabs_key, validate_open_ai_compatible_key, validate_open_ai_voice,
    AzureEdgeVoice, ElevenLabsKeyCheck, ElevenLabsVoice, OpenAIAudioModality,
    OpenAIAudioModelOption, OpenAICompatibleVoice, OpenAIVoiceCheck, OpenAiKeyCheck, VoiceConfig,
    VoiceHttp, VoiceProvider, ELEVENLABS_KEY_ENV, OPENAI_BASE_URL,
};

pub type WriteSecretFn<'a> = dyn FnMut(&Config, &str, &str, &str) -> SetSecretResult + 'a;

/// `config.voice` (the loaded, camelCase JSON block) as the flow's typed
/// shape, so nothing already answered is asked again. The independent
/// `tts`/`stt` directions are not read: the wizard never prefills from them
/// and a save replaces them.
pub fn voice_config_from(voice: &Value) -> VoiceConfig {
    let text = |o: &Value, key: &str| {
        o.get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let number = |o: &Value, key: &str| o.get(key).and_then(Value::as_f64).unwrap_or_default();
    let block = |key: &str| voice.get(key).filter(|o| o.is_object());
    VoiceConfig {
        key_env: None,
        tts: None,
        stt: None,
        provider: voice
            .get("provider")
            .and_then(Value::as_str)
            .and_then(VoiceProvider::parse)
            .unwrap_or(VoiceProvider::None),
        elevenlabs: block("elevenlabs").map(|e| ElevenLabsVoice {
            voice_id: text(e, "voiceId"),
            model_id: text(e, "modelId"),
            stability: number(e, "stability"),
            similarity_boost: number(e, "similarityBoost"),
            style: number(e, "style"),
        }),
        openai_compatible: block("openaiCompatible").map(|o| OpenAICompatibleVoice {
            base_url: text(o, "baseUrl"),
            key_env: text(o, "keyEnv"),
            stt_model: text(o, "sttModel"),
            tts_model: text(o, "ttsModel"),
            voice: text(o, "voice"),
            speed: number(o, "speed"),
        }),
        azure_edge: block("azure_edge").map(|a| AzureEdgeVoice {
            voice: text(a, "voice"),
            rate: text(a, "rate"),
            pitch: text(a, "pitch"),
        }),
        stt_timeout_ms: voice.get("sttTimeoutMs").and_then(Value::as_f64),
    }
}

/// A JS number the way the TS config writer prints it: `1`, not `1.0`.
pub(crate) fn num(n: f64) -> toml::Value {
    if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 {
        toml::Value::Integer(n as i64)
    } else {
        toml::Value::Float(n)
    }
}

fn string(s: &str) -> toml::Value {
    toml::Value::String(s.to_string())
}

/// `applyVoiceConfig`: `[voice]` into the persona's config.toml, then the key
/// (when one was given) into that persona's vault. A vault refusal is an
/// `Err`, not swallowed: the config now names a provider whose key did not
/// persist, which otherwise reads as "voice configured" until the first turn
/// goes mute.
pub fn apply_voice_config(
    config: &Config,
    persona: &str,
    voice: &VoiceConfig,
    api_key: Option<&str>,
    write_secret: &mut WriteSecretFn<'_>,
) -> Result<(), String> {
    if voice.provider == VoiceProvider::AzureEdge {
        return Err(
            "Azure Edge TTS was removed — choose ElevenLabs or OpenAI Compatible".to_string(),
        );
    }
    let path = persona_config_path(&config.personas_dir, persona);
    update_config_toml(&path, |toml| {
        set_in(
            toml,
            &["voice", "provider"],
            string(voice.provider.as_str()),
        );
        if let Some(toml::Value::Table(block)) = toml.get_mut("voice") {
            // Retired wire shapes stay readable for migration, but a
            // successful save must not carry them forward.
            block.remove("openai");
            block.remove("azure_edge");
            // A deliberate save replaces app-managed independent directions.
            block.insert("tts".to_string(), toml::Value::Boolean(false));
            block.insert("stt".to_string(), toml::Value::Boolean(false));
        }
        match (voice.provider, &voice.elevenlabs, &voice.openai_compatible) {
            (VoiceProvider::ElevenLabs, Some(e), _) => {
                let mut set = |key: &str, v| set_in(toml, &["voice", "elevenlabs", key], v);
                set("voice_id", string(&e.voice_id));
                set("model_id", string(&e.model_id));
                set("stability", num(e.stability));
                set("similarity_boost", num(e.similarity_boost));
                set("style", num(e.style));
            }
            (VoiceProvider::OpenAiCompatible, _, Some(o)) => {
                let mut set = |key: &str, v| set_in(toml, &["voice", "openai_compatible", key], v);
                set("base_url", string(&o.base_url));
                set("key_env", string(&o.key_env));
                set("stt_model", string(&o.stt_model));
                set("tts_model", string(&o.tts_model));
                set("voice", string(&o.voice));
                set("speed", num(o.speed));
            }
            _ => {}
        }
    })
    .map_err(|e| e.to_string())?;

    let Some(api_key) = api_key.filter(|k| !k.is_empty()) else {
        return Ok(());
    };
    let name = match (voice.provider, &voice.openai_compatible) {
        (VoiceProvider::OpenAiCompatible, Some(o)) => o.key_env.clone(),
        (provider, _) => match env_key_for_provider(provider) {
            Some(name) => name.to_string(),
            None => return Ok(()),
        },
    };
    let r = write_secret(config, &name, api_key, persona);
    if r.ok {
        return Ok(());
    }
    Err(format!(
        "voice: could not store {name} in the {} vault: {}",
        r.persona
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| persona.to_string()),
        r.error.unwrap_or_else(|| "unknown error".to_string())
    ))
}

/// `findStoredVoiceCredential`: a matching credential in this persona only;
/// the value is never printed.
pub fn find_stored_voice_credential(
    config: &Config,
    persona: &str,
    provider: VoiceProvider,
    base_url: Option<&str>,
) -> Option<StoredCredential> {
    match provider {
        VoiceProvider::ElevenLabs => {
            persona_vault_secret(&config.personas_dir.join(persona), ELEVENLABS_KEY_ENV).map(
                |value| StoredCredential {
                    name: ELEVENLABS_KEY_ENV.to_string(),
                    value,
                    needs_write: false,
                },
            )
        }
        VoiceProvider::OpenAiCompatible => {
            let base_url = base_url.filter(|b| !b.is_empty())?;
            find_stored_openai_compatible(config, persona, base_url).map(|c| StoredCredential {
                name: c.name,
                value: c.value,
                needs_write: c.needs_write,
            })
        }
        _ => None,
    }
}

/// The flow's questions answered through a [`Prompter`].
struct PrompterQuestions<'a> {
    prompter: &'a mut dyn Prompter,
}

impl VoiceQuestions for PrompterQuestions<'_> {
    fn choose(&mut self, input: ChooseInput) -> Option<String> {
        self.prompter.choose(&ChoosePrompt {
            title: input.title,
            description: input.description,
            initial: input.initial,
            options: input
                .options
                .into_iter()
                .map(|o| PromptOption {
                    value: o.value,
                    label: o.label,
                    hint: o.hint,
                })
                .collect(),
        })
    }

    fn value(&mut self, input: ValueInput) -> Option<String> {
        self.prompter.value(&ValuePrompt {
            title: input.title,
            hint: input.hint,
            masked: input.masked,
            initial: input.initial,
            allow_empty: input.allow_empty,
        })
    }

    fn confirm(&mut self, input: ConfirmInput) -> Option<bool> {
        let c = input.consequence;
        let detail = [c.summary, c.detail]
            .into_iter()
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        self.prompter.confirm(&ConfirmPrompt {
            title: input.title,
            detail: Some(detail).filter(|d| !d.is_empty()),
            initial: Some(!input.danger),
        })
    }
}

/// The data/IO half of the flow over the persona's config, vault and the live
/// endpoint probes. Shared with the TUI's Voice row, so the screen and the
/// CLI make the same live checks before anything is written.
pub struct LiveVoiceFlowDeps<'a> {
    config: &'a Config,
    persona: &'a str,
    existing: &'a VoiceConfig,
    http: &'a mut dyn VoiceHttp,
}

impl<'a> LiveVoiceFlowDeps<'a> {
    pub fn new(
        config: &'a Config,
        persona: &'a str,
        existing: &'a VoiceConfig,
        http: &'a mut dyn VoiceHttp,
    ) -> Self {
        LiveVoiceFlowDeps {
            config,
            persona,
            existing,
            http,
        }
    }
}

impl VoiceFlowDeps for LiveVoiceFlowDeps<'_> {
    fn existing(&self) -> Option<&VoiceConfig> {
        Some(self.existing)
    }
    fn find_credential(
        &mut self,
        provider: VoiceProvider,
        base_url: Option<&str>,
    ) -> Option<StoredCredential> {
        find_stored_voice_credential(self.config, self.persona, provider, base_url)
    }
    fn validate_key(
        &mut self,
        provider: VoiceProvider,
        key: &str,
        base_url: Option<&str>,
    ) -> KeyValidation {
        match provider {
            VoiceProvider::ElevenLabs => match validate_elevenlabs_key(key, self.http) {
                ElevenLabsKeyCheck::Valid { .. } => KeyValidation::Ok,
                ElevenLabsKeyCheck::Invalid { error } => KeyValidation::Err { error },
            },
            VoiceProvider::OpenAiCompatible => {
                let base_url = base_url.unwrap_or(OPENAI_BASE_URL);
                match validate_open_ai_compatible_key(key, base_url, self.http) {
                    OpenAiKeyCheck::Valid { .. } => KeyValidation::Ok,
                    OpenAiKeyCheck::Invalid { error } => KeyValidation::Err { error },
                }
            }
            _ => KeyValidation::Ok,
        }
    }
    fn probe_models(
        &mut self,
        key: &str,
        base_url: &str,
        modality: OpenAIAudioModality,
    ) -> Vec<OpenAIAudioModelOption> {
        fetch_open_ai_audio_models(key, base_url, modality, self.http)
    }
    fn probe_voices(&mut self, key: &str, base_url: &str, model: &str) -> Vec<String> {
        fetch_open_ai_voice_options(key, model, base_url, self.http)
    }
    fn check_voice(
        &mut self,
        key: &str,
        base_url: &str,
        model: &str,
        voice: &str,
    ) -> OpenAIVoiceCheck {
        validate_open_ai_voice(key, model, voice, base_url, self.http)
    }
}

/// The provider question: the current provider is marked and preselected.
fn provider_question(persona: &str, current: VoiceProvider) -> ChoosePrompt {
    let option = |provider: VoiceProvider, label: &str, hint: &str| PromptOption {
        value: provider.as_str().to_string(),
        label: label.to_string(),
        hint: Some(if provider == current {
            format!("current · {hint}")
        } else {
            hint.to_string()
        }),
    };
    ChoosePrompt {
        title: format!("Voice for {persona}"),
        description: Some("how this phantom speaks and hears voice notes".to_string()),
        initial: Some(current.as_str().to_string()),
        options: vec![
            option(
                VoiceProvider::ElevenLabs,
                "ElevenLabs",
                "premium · paid (API key required)",
            ),
            option(
                VoiceProvider::OpenAiCompatible,
                "OpenAI Compatible",
                "paid (API key required)",
            ),
            option(VoiceProvider::None, "None (disabled)", "text only"),
        ],
    }
}

/// The result line: `init` keeps its own closing line for the end.
fn close(prompter: &mut dyn Prompter, embedded: bool, message: &str) {
    if embedded {
        prompter.note("Voice", message);
    } else {
        prompter.outro(message);
    }
}

pub struct RunVoiceInput<'a> {
    pub persona: Option<&'a str>,
    /// Injected config (tests); `None` → `load_for_persona`.
    pub config: Option<&'a Config>,
    pub prompter: &'a mut dyn Prompter,
    pub err: &'a mut dyn Write,
    pub http: &'a mut dyn VoiceHttp,
    pub write_secret: &'a mut WriteSecretFn<'a>,
    pub service: &'a mut dyn ServiceControl,
    /// Inside `phantombot init`: no opening or closing line of its own, and no
    /// restart question (`init` installs the service afterwards).
    pub embedded: bool,
}

/// `runVoice` (src/cli/voice.ts). Exit codes: 0 for a saved, unchanged,
/// rejected or cancelled run (the TS standalone flow returns its message, not
/// a failure); 1 when the config cannot be loaded or the save fails; 2 for a
/// persona that does not exist, before anything is asked or written.
pub fn run_voice(input: RunVoiceInput<'_>) -> i32 {
    let RunVoiceInput {
        persona: explicit,
        config: injected,
        prompter,
        err,
        http,
        write_secret,
        service,
        embedded,
    } = input;
    let loaded;
    let (config, persona) = match injected {
        Some(c) => (c, crate::ask::resolve_persona(explicit, c)),
        None => {
            loaded = match crate::config::load_for_persona(explicit.unwrap_or("")) {
                Ok(c) => c,
                Err(e) => {
                    let _ = writeln!(err, "voice: {e}");
                    return 1;
                }
            };
            let persona = loaded
                .persona_layer
                .clone()
                .unwrap_or_else(|| loaded.default_persona.clone());
            (&loaded, persona)
        }
    };
    // A typo must not CREATE a persona directory holding a provider and a
    // credential nothing ever runs (phantombot#439).
    let dir = config.personas_dir.join(&persona);
    if !dir.exists() {
        let _ = writeln!(err, "no persona '{persona}' at {}", dir.display());
        return 2;
    }

    if !embedded {
        prompter.intro("Configure TTS / STT");
    }
    let existing = voice_config_from(&config.voice);
    let result = prompter
        .choose(&provider_question(&persona, existing.provider))
        .and_then(|p| VoiceProvider::parse(&p))
        .and_then(|provider| {
            configure_voice(
                &persona,
                provider,
                &mut PrompterQuestions {
                    prompter: &mut *prompter,
                },
                &mut LiveVoiceFlowDeps::new(config, &persona, &existing, http),
            )
        });
    let message = match result {
        None => "voice unchanged".to_string(),
        Some(VoiceFlowResult::Rejected { rejected }) => format!("voice unchanged — {rejected}"),
        Some(VoiceFlowResult::Configured {
            voice,
            api_key,
            summary,
        }) => {
            if let Err(e) =
                apply_voice_config(config, &persona, &voice, api_key.as_deref(), write_secret)
            {
                close(prompter, embedded, &e);
                let _ = writeln!(err, "{e}");
                return 1;
            }
            if !embedded {
                maybe_prompt_restart(service, prompter);
            }
            format!("voice saved: {summary}")
        }
    };
    close(prompter, embedded, &message);
    0
}

/// Production `writeSecret`: the persona's encrypted vault.
pub fn live_write_secret(
    config: &Config,
    name: &str,
    value: &str,
    persona: &str,
) -> SetSecretResult {
    set_persona_secret(config, name, value, Some(persona))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli_restart::testing::FakeService;
    use crate::embedding_cli::tests::cfg;
    use crate::voice::{VoiceHttpReply, SPEECH_PROBE_VOICE};
    use serde_json::json;
    use std::collections::VecDeque;
    use std::path::Path;

    /// Scripted answers in question order; `None` is "backed out".
    #[derive(Default)]
    struct FakePrompter {
        answers: VecDeque<Option<String>>,
        chosen: Vec<ChoosePrompt>,
        confirms: Vec<String>,
        outros: Vec<String>,
    }

    impl FakePrompter {
        fn new(answers: &[&str]) -> Self {
            FakePrompter {
                answers: answers.iter().map(|a| Some(a.to_string())).collect(),
                ..Default::default()
            }
        }
        /// The values offered by the voice menu (the last list asked).
        fn voice_menu(&self) -> Vec<&str> {
            let last = self.chosen.last().unwrap();
            assert!(last.title.starts_with("Voice — "), "{}", last.title);
            last.options.iter().map(|o| o.value.as_str()).collect()
        }
    }

    impl Prompter for FakePrompter {
        fn intro(&mut self, _t: &str) {}
        fn outro(&mut self, m: &str) {
            self.outros.push(m.to_string());
        }
        fn note(&mut self, _t: &str, _b: &str) {}
        fn choose(&mut self, i: &ChoosePrompt) -> Option<String> {
            self.chosen.push(i.clone());
            self.answers.pop_front().flatten()
        }
        fn value(&mut self, _i: &ValuePrompt) -> Option<String> {
            self.answers.pop_front().flatten()
        }
        fn confirm(&mut self, i: &ConfirmPrompt) -> Option<bool> {
            self.confirms.push(i.title.clone());
            self.answers.pop_front().flatten().map(|a| a == "yes")
        }
    }

    /// The fake endpoint of `tests/cli-voice-voice-check.test.ts`.
    #[derive(Default)]
    struct FakeHttp {
        accepted: Vec<&'static str>,
        catalog_voices: Vec<&'static str>,
        inconclusive: Option<u16>,
        bad_key: bool,
        speech_calls: Vec<String>,
    }

    fn reply(status: u16, json: Value) -> VoiceHttpReply {
        VoiceHttpReply::Response {
            status,
            json: Some(json),
        }
    }

    impl VoiceHttp for FakeHttp {
        fn get(&mut self, url: &str, _h: &[(&str, &str)]) -> VoiceHttpReply {
            if self.bad_key {
                return reply(401, json!({}));
            }
            if url.ends_with("output_modalities=transcription") {
                return reply(
                    200,
                    json!({"data": [{"id": "whisper-1",
                        "architecture": {"output_modalities": ["transcription"]}}]}),
                );
            }
            if url.ends_with("output_modalities=speech") {
                return reply(
                    200,
                    json!({"data": [{"id": "tts-1", "supported_voices": self.catalog_voices,
                        "architecture": {"output_modalities": ["speech"]}}]}),
                );
            }
            reply(200, json!({"data": [{"id": "tts-1"}], "voices": [{}]}))
        }
        fn post(&mut self, _u: &str, _h: &[(&str, &str)], body: &str) -> VoiceHttpReply {
            let body: Value = serde_json::from_str(body).unwrap();
            let voice = body["voice"].as_str().unwrap().to_string();
            self.speech_calls.push(voice.clone());
            if let Some(status) = self.inconclusive {
                return VoiceHttpReply::Response { status, json: None };
            }
            if self.accepted.contains(&voice.as_str()) {
                return VoiceHttpReply::Response {
                    status: 200,
                    json: None,
                };
            }
            let list: Vec<String> = self.accepted.iter().map(|v| format!("'{v}'")).collect();
            reply(
                400,
                json!({"error": {"message": format!(
                    "Invalid value: '{voice}'. Supported values are: {}.", list.join(", "))}}),
            )
        }
    }

    struct Ran {
        code: i32,
        err: String,
        writes: Vec<(String, String)>,
        service: FakeService,
    }

    fn run_for(
        persona: &str,
        c: &Config,
        p: &mut FakePrompter,
        http: &mut FakeHttp,
        vault_ok: bool,
    ) -> Ran {
        let mut err = Vec::new();
        let mut writes = Vec::new();
        let mut service = FakeService {
            active: true,
            ..Default::default()
        };
        let code = {
            let mut write = |_: &Config, n: &str, v: &str, p: &str| {
                writes.push((n.to_string(), v.to_string()));
                SetSecretResult {
                    ok: vault_ok,
                    persona: Some(p.to_string()),
                    error: (!vault_ok).then(|| "locked".to_string()),
                }
            };
            run_voice(RunVoiceInput {
                persona: Some(persona),
                config: Some(c),
                prompter: p,
                err: &mut err,
                http,
                write_secret: &mut write,
                service: &mut service,
                embedded: false,
            })
        };
        Ran {
            code,
            err: String::from_utf8(err).unwrap(),
            writes,
            service,
        }
    }

    fn run(c: &Config, p: &mut FakePrompter, http: &mut FakeHttp) -> Ran {
        run_for("nova", c, p, http, true)
    }

    fn config(dir: &Path, voice: Value) -> Config {
        let mut c = cfg(dir, json!({"provider": "none"}));
        c.voice = voice;
        c
    }

    fn saved(dir: &Path) -> String {
        std::fs::read_to_string(persona_config_path(dir, "nova")).unwrap()
    }

    fn openai_answers(voice: &str) -> FakePrompter {
        FakePrompter::new(&[
            "openai-compatible",
            "https://api.openai.com/v1",
            "sk-test",
            "whisper-1",
            "tts-1",
            voice,
        ])
    }

    #[test]
    fn elevenlabs_writes_the_block_the_key_and_offers_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let c = config(dir.path(), json!({"provider": "none"}));
        let mut p = FakePrompter::new(&["elevenlabs", "sk_live", "voice_123", "yes"]);
        let r = run(&c, &mut p, &mut FakeHttp::default());
        assert_eq!(r.code, 0, "{}", r.err);
        assert_eq!(
            r.writes,
            vec![(ELEVENLABS_KEY_ENV.to_string(), "sk_live".to_string())]
        );
        let t: toml::Table = saved(dir.path()).parse().unwrap();
        let e = &t["voice"]["elevenlabs"];
        assert_eq!(t["voice"]["provider"].as_str(), Some("elevenlabs"));
        assert_eq!(e["voice_id"].as_str(), Some("voice_123"));
        // `1`, as the TS writer prints it, not `1.0`.
        assert_eq!(e["stability"].as_integer(), Some(1));
        assert_eq!(e["similarity_boost"].as_float(), Some(0.7));
        assert_eq!(t["voice"]["tts"].as_bool(), Some(false));
        assert_eq!(t["voice"]["stt"].as_bool(), Some(false));
        assert!(!saved(dir.path()).contains("sk_live"));
        assert_eq!(p.outros, vec!["voice saved: elevenlabs · voice_123"]);
        assert_eq!(p.confirms, vec![crate::cli_restart::RESTART_QUESTION]);
        assert_eq!(r.service.calls, vec!["rerender", "restart"]);
    }

    #[test]
    fn a_rejected_key_writes_nothing_and_never_touches_the_service() {
        let dir = tempfile::tempdir().unwrap();
        let c = config(dir.path(), json!({"provider": "none"}));
        let mut http = FakeHttp {
            bad_key: true,
            ..Default::default()
        };
        let mut p = FakePrompter::new(&["elevenlabs", "bad"]);
        let r = run(&c, &mut p, &mut http);
        assert_eq!(r.code, 0);
        assert_eq!(
            p.outros,
            vec!["voice unchanged — 401 Unauthorized — wrong key"]
        );
        assert!(r.writes.is_empty() && r.service.calls.is_empty());
        assert!(!persona_config_path(dir.path(), "nova").exists());
    }

    #[test]
    fn cancelling_the_provider_question_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let c = config(dir.path(), json!({"provider": "elevenlabs"}));
        let mut p = FakePrompter::default();
        assert_eq!(run(&c, &mut p, &mut FakeHttp::default()).code, 0);
        assert_eq!(p.outros, vec!["voice unchanged"]);
        assert!(!persona_config_path(dir.path(), "nova").exists());
        // The persona's own provider is preselected and marked.
        let q = &p.chosen[0];
        assert_eq!(q.title, "Voice for nova");
        assert_eq!(q.initial.as_deref(), Some("elevenlabs"));
        assert_eq!(
            q.options[0].hint.as_deref(),
            Some("current · premium · paid (API key required)")
        );
        assert_eq!(q.options[2].hint.as_deref(), Some("text only"));
    }

    #[test]
    fn none_flips_the_provider_and_keeps_the_saved_block() {
        let dir = tempfile::tempdir().unwrap();
        let c = config(dir.path(), json!({"provider": "elevenlabs"}));
        std::fs::write(
            persona_config_path(dir.path(), "nova"),
            "[voice]\nprovider = \"elevenlabs\"\n[voice.elevenlabs]\nvoice_id = \"x\"\n",
        )
        .unwrap();
        let mut p = FakePrompter::new(&["none", "no"]);
        let r = run(&c, &mut p, &mut FakeHttp::default());
        assert_eq!(r.code, 0);
        assert_eq!(p.outros, vec!["voice saved: voice off"]);
        assert!(r.writes.is_empty());
        assert_eq!(r.service.calls, vec!["rerender"]);
        let t: toml::Table = saved(dir.path()).parse().unwrap();
        assert_eq!(t["voice"]["provider"].as_str(), Some("none"));
        assert_eq!(t["voice"]["elevenlabs"]["voice_id"].as_str(), Some("x"));
    }

    #[test]
    fn a_vault_refusal_fails_the_run_and_names_the_vault() {
        let dir = tempfile::tempdir().unwrap();
        let c = config(dir.path(), json!({"provider": "none"}));
        let mut p = FakePrompter::new(&["elevenlabs", "k", "v"]);
        let r = run_for("nova", &c, &mut p, &mut FakeHttp::default(), false);
        assert_eq!(r.code, 1);
        assert_eq!(
            r.err.trim(),
            "voice: could not store PHANTOMBOT_ELEVENLABS_API_KEY in the nova vault: locked"
        );
        assert!(r.service.calls.is_empty());
    }

    #[test]
    fn an_unknown_persona_is_refused_before_anything_is_asked_or_created() {
        let dir = tempfile::tempdir().unwrap();
        let c = config(dir.path(), json!({"provider": "none"}));
        let mut p = FakePrompter::new(&["none"]);
        let r = run_for("novaa", &c, &mut p, &mut FakeHttp::default(), true);
        assert_eq!(r.code, 2);
        assert!(r.err.starts_with("no persona 'novaa' at "), "{}", r.err);
        assert!(p.chosen.is_empty() && r.service.calls.is_empty());
        assert!(!dir.path().join("novaa").exists());
    }

    #[test]
    fn azure_edge_is_refused_with_migration_guidance() {
        let dir = tempfile::tempdir().unwrap();
        let c = config(dir.path(), json!({"provider": "none"}));
        let azure = voice_config_from(&json!({"provider": "azure_edge",
            "azure_edge": {"voice": "en-US-JennyNeural", "rate": "+0%", "pitch": "+0Hz"}}));
        let e = apply_voice_config(&c, "nova", &azure, None, &mut |_, _, _, _| unreachable!())
            .unwrap_err();
        assert!(e.contains("was removed"));
        assert!(!persona_config_path(dir.path(), "nova").exists());
    }

    #[test]
    fn openai_compatible_drops_the_legacy_block_and_uses_the_endpoint_key_name() {
        let dir = tempfile::tempdir().unwrap();
        let c = config(dir.path(), json!({"provider": "none"}));
        std::fs::write(
            persona_config_path(dir.path(), "nova"),
            "[voice]\nprovider = \"openai\"\n[voice.openai]\nmodel = \"tts-1\"\n",
        )
        .unwrap();
        let mut http = FakeHttp {
            accepted: vec!["echo", "nova"],
            ..Default::default()
        };
        let mut p = openai_answers("nova");
        let r = run(&c, &mut p, &mut http);
        assert_eq!(r.code, 0, "{}", r.err);
        // The endpoint enumerated its voices: one free probe, no synthesis.
        assert_eq!(p.voice_menu(), vec!["echo", "nova", "__other__"]);
        assert_eq!(http.speech_calls, vec![SPEECH_PROBE_VOICE]);
        assert_eq!(
            r.writes,
            vec![(
                "PHANTOMBOT_OPENAI_API_KEY".to_string(),
                "sk-test".to_string()
            )]
        );
        let t: toml::Table = saved(dir.path()).parse().unwrap();
        assert!(t["voice"].get("openai").is_none());
        let o = &t["voice"]["openai_compatible"];
        assert_eq!(o["base_url"].as_str(), Some("https://api.openai.com/v1"));
        assert_eq!(o["key_env"].as_str(), Some("PHANTOMBOT_OPENAI_API_KEY"));
        assert_eq!(o["stt_model"].as_str(), Some("whisper-1"));
        assert_eq!(o["tts_model"].as_str(), Some("tts-1"));
        assert_eq!(o["voice"].as_str(), Some("nova"));
        assert_eq!(o["speed"].as_integer(), Some(1));
    }

    #[test]
    fn catalogue_voices_need_no_synthesis_probe() {
        let dir = tempfile::tempdir().unwrap();
        let c = config(dir.path(), json!({"provider": "none"}));
        let mut http = FakeHttp {
            catalog_voices: vec!["eve", "ara", "rex", "sal", "leo"],
            ..Default::default()
        };
        let mut p = openai_answers("leo");
        assert_eq!(run(&c, &mut p, &mut http).code, 0);
        assert_eq!(
            p.voice_menu(),
            vec!["ara", "eve", "leo", "rex", "sal", "__other__"]
        );
        assert!(http.speech_calls.is_empty());
        assert!(saved(dir.path()).contains("voice = \"leo\""));
    }

    #[test]
    fn a_voice_the_endpoint_rejects_is_never_saved() {
        let dir = tempfile::tempdir().unwrap();
        let c = config(dir.path(), json!({"provider": "none"}));
        let mut http = FakeHttp {
            accepted: vec!["echo", "nova"],
            ..Default::default()
        };
        let mut p = openai_answers("aura-asteria");
        let r = run(&c, &mut p, &mut http);
        assert_eq!(http.speech_calls, vec![SPEECH_PROBE_VOICE, "aura-asteria"]);
        assert!(
            p.outros[0].starts_with("voice unchanged — voice aura-asteria rejected: "),
            "{}",
            p.outros[0]
        );
        assert!(r.writes.is_empty());
        assert!(!persona_config_path(dir.path(), "nova").exists());
    }

    #[test]
    fn an_unprovable_voice_is_tested_and_an_inconclusive_answer_still_saves() {
        // Never enumerates; then quota; then a transient server error.
        for (accepted, inconclusive) in [
            (vec![SPEECH_PROBE_VOICE, "alloy"], None),
            (vec![], Some(429)),
            (vec![], Some(502)),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let c = config(dir.path(), json!({"provider": "none"}));
            let mut http = FakeHttp {
                accepted,
                inconclusive,
                ..Default::default()
            };
            let mut p = openai_answers("alloy");
            assert_eq!(run(&c, &mut p, &mut http).code, 0);
            assert!(p.voice_menu().contains(&"alloy"));
            assert!(!p.voice_menu().contains(&"ballad"), "tts-1 rejects it");
            assert_eq!(http.speech_calls, vec![SPEECH_PROBE_VOICE, "alloy"]);
            assert!(saved(dir.path()).contains("voice = \"alloy\""));
        }
    }

    #[test]
    fn declining_a_stored_routing_key_writes_the_voice_only_slot() {
        let dir = tempfile::tempdir().unwrap();
        // The embeddings key of the SAME endpoint stands in for a stored one.
        let mut c = config(dir.path(), json!({"provider": "none"}));
        c.embeddings = json!({"provider": "openai-compatible",
            "openaiCompatible": {"baseUrl": "https://openrouter.ai/api/v1", "apiKey": "routing"}});
        let mut http = FakeHttp {
            catalog_voices: vec!["alloy"],
            ..Default::default()
        };
        let mut p = FakePrompter::new(&[
            "openai-compatible",
            "https://openrouter.ai/api/v1/",
            "no",
            "voice-only-key",
            "whisper-1",
            "tts-1",
            "alloy",
        ]);
        let r = run(&c, &mut p, &mut http);
        assert_eq!(r.code, 0, "{}", r.err);
        assert_eq!(p.confirms[0], "Use stored key for OpenRouter?");
        assert_eq!(
            r.writes,
            vec![(
                "PHANTOMBOT_VOICE_OPENAI_COMPATIBLE_API_KEY".to_string(),
                "voice-only-key".to_string()
            )]
        );
    }

    #[test]
    fn a_matching_key_is_found_only_in_the_current_personas_vault() {
        let dir = tempfile::tempdir().unwrap();
        let c = config(dir.path(), json!({"provider": "none"}));
        for (persona, stored) in [("nova", true), ("lena", false)] {
            let home = dir.path().join(persona);
            std::fs::create_dir_all(&home).unwrap();
            let key = [9u8; 32];
            std::fs::write(
                home.join(crate::vault::identity::IDENTITY_FILE),
                format!(r#"{{"nsec":"{}"}}"#, "09".repeat(32)),
            )
            .unwrap();
            std::fs::write(crate::vault::store::vault_path(&home), b"").unwrap();
            let vault = crate::vault::store::Vault::open_existing(&home, &key).unwrap();
            if stored {
                vault.set("OPENROUTER_API_KEY", "or-secret").unwrap();
            }
        }
        let find = |persona: &str| {
            find_stored_voice_credential(
                &c,
                persona,
                VoiceProvider::OpenAiCompatible,
                Some("https://openrouter.ai/api/v1/"),
            )
        };
        assert_eq!(
            find("nova"),
            Some(StoredCredential {
                name: "OPENROUTER_API_KEY".to_string(),
                value: "or-secret".to_string(),
                needs_write: false,
            })
        );
        assert_eq!(find("lena"), None);
    }

    #[test]
    fn voice_config_reads_the_loaded_camel_case_block() {
        let v = voice_config_from(
            &json!({"provider": "openai-compatible", "sttTimeoutMs": 1000.0,
            "openaiCompatible": {"baseUrl": "http://h/v1", "keyEnv": "K", "sttModel": "s",
                "ttsModel": "t", "voice": "nova", "speed": 1.25}}),
        );
        assert_eq!(v.provider, VoiceProvider::OpenAiCompatible);
        assert_eq!(v.stt_timeout_ms, Some(1000.0));
        let o = v.openai_compatible.unwrap();
        assert_eq!((o.key_env.as_str(), o.speed), ("K", 1.25));
        assert_eq!(
            voice_config_from(&Value::Null).provider,
            VoiceProvider::None
        );
    }
}

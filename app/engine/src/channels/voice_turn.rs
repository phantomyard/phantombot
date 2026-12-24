//! Voice in and the text-or-voice decision of a chat turn (the voice parts of
//! `processChatMessage` in `src/channels/core/engine.ts`, which PhantomChat's
//! server repeats).

use std::sync::mpsc::channel;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use super::prompts::voice_unavailable_message;
use crate::audio::{self, AudioHttp, SecretLookup, TranscribeError};
use crate::config::Config;
use crate::engine_scope::inherit_scope;
use crate::log;
use crate::reply_mode::{Overrides, ReplyMode};
use crate::voice::DEFAULT_STT_TIMEOUT_MS;

const UNCLEAR_NOTICE: &str = "🎙️ I couldn’t make out that voice note — the audio may be unclear or too quiet. Please try again, or type your message.";
const BROKEN_NOTICE: &str = "⚠️ Something went wrong processing that voice note. Please try again in a moment, or type your message.";

/// The shared voice-step time budget, `voice.sttTimeoutMs` (default
/// [`DEFAULT_STT_TIMEOUT_MS`]): a request that hangs would otherwise stall
/// every later message in this chat.
pub fn stt_timeout_ms(config: &Config) -> f64 {
    config
        .voice
        .get("sttTimeoutMs")
        .and_then(Value::as_f64)
        .unwrap_or(DEFAULT_STT_TIMEOUT_MS as f64)
}

/// The transcript of an incoming voice note, or the notice to answer it with.
///
/// `download` returns the audio and its MIME type. It and the transcription
/// share one time budget, `voice.sttTimeoutMs`: a request that hangs would
/// otherwise stall every later message in this chat (#135). It is not
/// cancelled, only no longer waited for.
pub fn transcribe_voice_note(
    channel_name: &str,
    config: &Config,
    persona: &str,
    download: impl FnOnce() -> Result<(Vec<u8>, String), String> + Send + 'static,
    http: Arc<dyn AudioHttp + Send + Sync>,
    secret: SecretLookup<'_>,
) -> Result<String, String> {
    let log_failure = |what: &str, error: String| {
        log::error(
            &format!("{channel_name}: {what}"),
            &[
                ("error", Value::String(error)),
                ("persona", Value::String(persona.into())),
            ],
        );
    };
    let support = audio::stt_support(config, secret);
    if !support.is_ok() {
        return Err(voice_unavailable_message(&support));
    }
    // Read here, not on the thread below: the vault follows this thread's scope.
    let key = audio::stt_api_key(config, secret);
    let budget_ms = stt_timeout_ms(config);
    let (tx, rx) = channel();
    let config = config.clone();
    std::thread::spawn(inherit_scope(move || {
        let transcript = download()
            .map_err(TranscribeError::Threw)
            .and_then(|(data, mime)| {
                audio::transcribe(&config, data, &mime, &*http, &|_, _| key.clone())
            });
        let _ = tx.send(transcript);
    }));
    let transcript = rx
        .recv_timeout(Duration::from_millis(budget_ms.max(1.0) as u64))
        .unwrap_or_else(|_| {
            Err(TranscribeError::Threw(format!(
                "STT step exceeded {budget_ms}ms budget"
            )))
        });
    match transcript {
        Ok(text) => {
            log::info(
                &format!("{channel_name}: STT ok"),
                &[
                    ("persona", Value::String(persona.into())),
                    ("transcriptChars", text.encode_utf16().count().into()),
                ],
            );
            Ok(text)
        }
        Err(TranscribeError::Failed(error)) => {
            log_failure("STT failed", error);
            Err(UNCLEAR_NOTICE.into())
        }
        Err(TranscribeError::Threw(error)) => {
            log_failure("voice pipeline error", error);
            Err(BROKEN_NOTICE.into())
        }
    }
}

/// Whether a turn answers in text or in voice. By default it mirrors the
/// message; `phantombot reply-mode` overrides that for the conversation. A
/// voice reply needs a working TTS provider.
pub struct ReplyModality {
    input_is_voice: bool,
    tts_available: bool,
}

impl ReplyModality {
    /// `tts_available` is `tts_support(..).is_ok()`, read once per turn.
    pub fn new(input_is_voice: bool, tts_available: bool) -> Self {
        Self {
            input_is_voice,
            tts_available,
        }
    }

    fn voice(&self, mode: Option<ReplyMode>) -> bool {
        let wanted = mode.map_or(self.input_is_voice, |m| m == ReplyMode::Voice);
        wanted && self.tts_available
    }

    /// Before the turn: reply by voice? Restarts the override's idle clock.
    pub fn begin(&self, overrides: &Overrides) -> Result<bool, String> {
        Ok(self.voice(overrides.touch()?))
    }

    /// After the turn. Stores the mode the model asked for in its reply, then
    /// reads the override again, so `phantombot reply-mode` run during the turn
    /// applies to this answer. Once text has gone out (`text_sent`) the rest is
    /// text too: one answer never mixes the two.
    pub fn settle(
        &self,
        overrides: &Overrides,
        requested: Option<Option<ReplyMode>>,
        text_sent: bool,
    ) -> Result<bool, String> {
        if let Some(mode) = requested {
            overrides.set(mode)?;
        }
        Ok(self.voice(overrides.get()?) && !text_sent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{AudioForm, AudioHttpResponse};
    use serde_json::json;

    struct Stt(Result<(u16, &'static str), &'static str>);

    impl AudioHttp for Stt {
        fn post_form(
            &self,
            _: &str,
            headers: &[(&str, String)],
            form: &AudioForm,
            _: Duration,
        ) -> Result<AudioHttpResponse, String> {
            assert_eq!(headers[0].1, "secret");
            assert_eq!((&*form.audio, &*form.mime), (&b"OGG"[..], "audio/ogg"));
            let (status, body) = self.0?;
            Ok(AudioHttpResponse {
                status,
                content_type: None,
                body: body.into(),
            })
        }
        fn post_json(
            &self,
            _: &str,
            _: &[(&str, String)],
            _: &Value,
            _: Duration,
        ) -> Result<AudioHttpResponse, String> {
            unreachable!("speech in posts a form")
        }
    }

    fn hear(
        answer: Result<(u16, &'static str), &'static str>,
        timeout_ms: u64,
        download: impl FnOnce() -> Result<(Vec<u8>, String), String> + Send + 'static,
    ) -> Result<String, String> {
        let mut config = crate::notify::tests::bare_config();
        config.voice = json!({
            "provider": "elevenlabs", "elevenlabs": {}, "sttTimeoutMs": timeout_ms
        });
        let secret = |_: &Config, _: &str| Some("secret".to_string());
        transcribe_voice_note(
            "test",
            &config,
            "kai",
            download,
            Arc::new(Stt(answer)),
            &secret,
        )
    }

    fn ogg() -> Result<(Vec<u8>, String), String> {
        Ok((b"OGG".to_vec(), "audio/ogg".into()))
    }

    #[test]
    fn a_voice_note_becomes_its_transcript() {
        let heard = hear(Ok((200, r#"{"text":"deploy now"}"#)), 60_000, ogg);
        assert_eq!(heard, Ok("deploy now".into()));
    }

    #[test]
    fn a_failed_voice_note_gets_the_notice_that_fits() {
        assert_eq!(
            hear(Ok((400, "too short")), 60_000, ogg),
            Err(UNCLEAR_NOTICE.into())
        );
        let gone = || Err("404".to_string());
        assert_eq!(
            hear(Ok((200, "{}")), 60_000, gone),
            Err(BROKEN_NOTICE.into())
        );
        assert_eq!(
            hear(Ok((200, "<html>")), 60_000, ogg),
            Err(BROKEN_NOTICE.into())
        );
    }

    #[test]
    fn a_hung_download_does_not_hold_up_the_chat() {
        let (_hold, never) = channel::<()>();
        let hung = move || {
            let _ = never.recv();
            ogg()
        };
        assert_eq!(
            hear(Ok((200, r#"{"text":"late"}"#)), 20, hung),
            Err(BROKEN_NOTICE.into())
        );
    }

    #[test]
    fn without_speech_to_text_the_notice_says_how_to_fix_it() {
        let mut config = crate::notify::tests::bare_config();
        config.voice = json!({ "provider": "none" });
        let download = || unreachable!("nothing to transcribe with");
        let http = Arc::new(Stt(Err("unused")));
        let heard = transcribe_voice_note("test", &config, "kai", download, http, &|_, _| None);
        assert!(heard.unwrap_err().contains("run `phantombot voice`"));
    }

    #[test]
    fn a_reply_mirrors_the_message_unless_overridden() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let chat = Overrides::at(path, "kai", "telegram:1", 1_766_000_000_000.0);
        let modality = ReplyModality::new;
        assert_eq!(modality(true, true).begin(&chat), Ok(true));
        assert_eq!(modality(false, true).begin(&chat), Ok(false));
        assert_eq!(modality(true, false).begin(&chat), Ok(false));

        // The model asked for voice: this answer and the next ones.
        let ask = Some(Some(ReplyMode::Voice));
        assert_eq!(modality(false, true).settle(&chat, ask, false), Ok(true));
        assert_eq!(modality(false, true).begin(&chat), Ok(true));
        assert_eq!(modality(false, true).settle(&chat, None, true), Ok(false));

        // And then to go back to mirroring.
        assert_eq!(
            modality(false, true).settle(&chat, Some(None), false),
            Ok(false)
        );
        assert_eq!(modality(true, true).begin(&chat), Ok(true));
    }
}

//! One Telegram message, from the raw update to the delivered reply
//! (`processChatMessage` in `src/channels/core/engine.ts`). Runs on the
//! daemon's blocking worker.

use std::sync::Arc;

use serde_json::{json, Value};

use super::daemon_interrupt::ActiveTurns;
use super::daemon_turn::{DaemonTurn, DaemonTurnRunner};
use super::indicator::{ThreadTimers, Timers};
use super::live_reply::{FinalReply, LiveReply, LiveReplyOptions};
use super::prompts::{capture_nudge_for_turn, CHAT_REPLY_INSTRUCTION, VOICE_REPLY_INSTRUCTION};
use super::reactions::ChannelReaction;
use super::streaming::StreamingSettings;
use super::telegram_admission::{is_group, Admitted};
use super::telegram_bot::{TelegramBot, TelegramChat};
use super::telegram_parse::{
    format_attachment_user_text, format_reply_to_context, inbox_dir, strip_bot_mention,
    TelegramAttachment, TelegramMessage, TELEGRAM_BOT_DOWNLOAD_CAP_BYTES,
};
use super::turn_reply::{ChannelReply, ReplyChannel};
use super::voice_turn::{transcribe_voice_note, ReplyModality};
use crate::audio::{self, AudioHttp, ReqwestAudioHttp};
use crate::config::Config;
use crate::reply_mode::Overrides;
use crate::turn::chattiness::resolve_narration_enabled;
use crate::turn::harness::{AbortSignal, HarnessChunk};
use crate::turn::orchestrator::ReplyAudience;
use crate::{js, log};

/// The conversation key: turns, history, overrides and `/stop` all use it.
pub(super) fn conversation_key(chat: &str) -> String {
    format!("telegram:{chat}")
}

pub(super) struct TelegramTurns {
    pub runner: Arc<DaemonTurnRunner>,
    pub bot: Arc<TelegramBot>,
    pub active: Arc<ActiveTurns>,
    pub bot_username: Option<String>,
    pub audio: Arc<dyn AudioHttp + Send + Sync>,
    pub secret: fn(&Config, &str) -> Option<String>,
    pub timers: Arc<dyn Timers>,
}

impl TelegramTurns {
    pub fn new(
        runner: Arc<DaemonTurnRunner>,
        bot: Arc<TelegramBot>,
        active: Arc<ActiveTurns>,
        bot_username: Option<String>,
    ) -> Self {
        Self {
            runner,
            bot,
            active,
            bot_username,
            audio: Arc::new(ReqwestAudioHttp),
            secret: audio::persona_secret,
            timers: Arc::new(ThreadTimers),
        }
    }

    /// Runs the message's turn and sends the reply.
    pub fn answer(&self, admitted: Admitted, signal: &AbortSignal) -> Result<(), String> {
        let Admitted {
            mut message,
            trusted,
            context,
        } = admitted;
        let chat = message.conversation_id.clone();
        let conversation = conversation_key(&chat);
        let config = self.runner.config();
        let persona = self.runner.persona();
        let input_is_voice = message.voice.is_some();
        let group = is_group(&message);

        if let Err(notice) = self.fetch(&mut message, signal) {
            return self.bot.send_text(signal, &chat, &notice);
        }
        self.active.set_interruptible(&conversation, true);

        let secret = |config: &Config, name: &str| (self.secret)(config, name);
        let overrides = Overrides::new(persona, &conversation);
        let modality =
            ReplyModality::new(input_is_voice, audio::tts_support(&config, &secret).is_ok());
        let voice = modality.begin(&overrides)?;
        let narration =
            resolve_narration_enabled(persona, &conversation, config.chattiness.unwrap_or(true))
                .map_err(|e| e.to_string())?;
        let text = with_context(&message, context);
        let mut prompt = vec![CHAT_REPLY_INSTRUCTION.to_owned()];
        if voice {
            prompt.push(VOICE_REPLY_INSTRUCTION.to_owned());
        }
        if let Ok(memory) = crate::memory::store::open(&config.memory_db_path) {
            prompt.extend(capture_nudge_for_turn(&memory, persona, &conversation));
        }

        let live = LiveReply::start(
            Arc::new(TelegramChat {
                bot: self.bot.clone(),
                id: chat.clone(),
                signal: signal.clone(),
            }),
            LiveReplyOptions {
                streaming: StreamingSettings::from_config(config.telegram_streaming.as_ref()),
                narration,
                voice,
                woken_by_phantom: false,
                steady_indicator: false,
                activity: false,
                empty_reply: (!group).then_some("(no reply)"),
            },
            self.timers.clone(),
        );
        let outcome = self.runner.run(
            DaemonTurn {
                channel: ReplyChannel::Telegram,
                conversation: &conversation,
                text: &text,
                detail: None,
                audience: if group {
                    ReplyAudience::Shared
                } else {
                    ReplyAudience::Private
                },
                trusted,
                by_principal: trusted && !group,
                tool_narration: !voice,
                prompt_suffix: prompt.join("\n\n"),
            },
            signal,
            &|chunk| {
                if let HarnessChunk::Progress { note, .. } | HarnessChunk::Replay(note) = chunk {
                    self.active.note_progress(&conversation, note);
                }
                live.on_chunk(chunk);
            },
        )?;
        live.end_turn();
        self.active.set_interruptible(&conversation, false);
        let reply = match &outcome.reply {
            ChannelReply::Silent => return Ok(()),
            ChannelReply::Completed(text) => FinalReply::Completed(text),
            ChannelReply::Recovered(text) => FinalReply::Recovered(text),
        };
        let voice = modality.settle(&overrides, live.requested_mode(), live.text_sent())?;
        let speak = |text: &str| audio::synthesize(&config, text, &*self.audio, &secret);
        let delivered = live.deliver(reply, voice.then_some(&speak));
        log::info(
            "telegram: complete",
            &[
                ("chatId", json!(chat)),
                ("replyChars", json!(delivered.text.encode_utf16().count())),
                ("voiceNotes", json!(delivered.voice_notes)),
            ],
        );
        // Off the reply path: extraction never delays an answer.
        if let Some(job) = outcome.after_delivery {
            let _ = job.spawn();
        }
        Ok(())
    }

    /// Turns the message into text: a voice note into its transcript, a file
    /// into the path it was saved at. `Err` is what to answer instead.
    fn fetch(&self, message: &mut TelegramMessage, signal: &AbortSignal) -> Result<(), String> {
        if is_group(message) && self.bot_username.is_some() {
            let us = self.bot_username.as_deref();
            message.text = strip_bot_mention(&message.text, us);
            message.caption = message
                .caption
                .take()
                .map(|caption| strip_bot_mention(&caption, us));
        }
        if let Some(voice) = &message.voice {
            let (bot, signal, file) = (self.bot.clone(), signal.clone(), voice.file_id.clone());
            let config = self.runner.config();
            message.text = transcribe_voice_note(
                "telegram",
                &config,
                self.runner.persona(),
                move || bot.download(&signal, &file),
                self.audio.clone(),
                &|config, name| (self.secret)(config, name),
            )?;
        }
        if let Some(attachment) = &message.attachment {
            message.text = self.save_attachment(message, attachment, signal);
        }
        Ok(())
    }

    /// Saves the file to the chat's inbox and says where. What to do with it is
    /// up to the harness.
    fn save_attachment(
        &self,
        message: &TelegramMessage,
        attachment: &TelegramAttachment,
        signal: &AbortSignal,
    ) -> String {
        let describe = |saved: Option<&str>, oversize, error: Option<&str>| {
            format_attachment_user_text(
                message.caption.as_deref(),
                attachment,
                saved,
                oversize,
                error,
            )
        };
        let size = attachment.file_size.as_ref().and_then(Value::as_f64);
        if let Some(size) = size.filter(|size| *size > TELEGRAM_BOT_DOWNLOAD_CAP_BYTES as f64) {
            return describe(None, Some(size as u64), None);
        }
        let save = || -> Result<String, String> {
            let dir = inbox_dir(&message.conversation_id);
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let path = dir.join(format!(
                "{}-{}",
                message.update_id.0,
                file_name(&js::to_string(Some(&attachment.file_name)))
            ));
            let (data, _) = self.bot.download(signal, &attachment.file_id)?;
            std::fs::write(&path, data).map_err(|e| e.to_string())?;
            Ok(path.to_string_lossy().into_owned())
        };
        match save() {
            Ok(path) => describe(Some(&path), None, None),
            Err(error) => {
                log::error(
                    "telegram: attachment download failed",
                    &[
                        ("chatId", json!(message.conversation_id)),
                        ("error", json!(error)),
                    ],
                );
                describe(None, None, Some(&error))
            }
        }
    }

    /// Tells the model about a reaction. It stays silent unless that calls for
    /// an answer.
    pub fn react(&self, reaction: &ChannelReaction, signal: &AbortSignal) -> Result<(), String> {
        let chat = &reaction.conversation_id;
        let target = self.bot.sent_text(chat, &reaction.target_message_id);
        let answer = self.runner.run_reaction(
            reaction,
            target.as_deref(),
            &conversation_key(chat),
            signal,
        )?;
        answer.map_or(Ok(()), |text| self.bot.send_text(signal, chat, &text))
    }
}

/// The last part of a sender's file name, so `../../x` cannot leave the inbox.
fn file_name(name: &str) -> &str {
    let separator = |c| c == '/' || (cfg!(windows) && matches!(c, '\\' | ':'));
    let name = name.trim_end_matches(separator);
    name.rsplit(separator).next().unwrap_or(name)
}

/// The model reads the room first, then the message being replied to, then the
/// words themselves.
fn with_context(message: &TelegramMessage, group: Option<String>) -> String {
    [
        group.unwrap_or_default(),
        message
            .reply_to
            .as_ref()
            .map(format_reply_to_context)
            .unwrap_or_default(),
        message.text.clone(),
    ]
    .into_iter()
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::super::indicator::tests::FakeTimers;
    use super::*;
    use crate::audio::{AudioForm, AudioHttpResponse};
    use crate::engine_scope::{run_in_engine_scope, EngineScope};
    use crate::reply_mode::ReplyMode;
    use crate::telegram_send::{TelegramBody, TelegramHttp, TelegramResponse};
    use crate::turn::harness::{ChunkStream, Harness, HarnessError, HarnessRequest};
    use crate::turn::tool_note::ToolCallDetail;
    use std::sync::Mutex;
    use std::time::Duration;

    /// Telegram: remembers every call and numbers the messages it accepts.
    #[derive(Default)]
    struct Telegram {
        calls: Mutex<Vec<(String, TelegramBody)>>,
        file_status: u16,
        /// Checked on every message as it goes out.
        active: Mutex<Option<Arc<ActiveTurns>>>,
    }

    impl Telegram {
        fn calls(&self, method: &str) -> Vec<Value> {
            let calls = self.calls.lock().unwrap();
            calls
                .iter()
                .filter(|(url, _)| url.ends_with(method))
                .map(|(_, body)| match body {
                    TelegramBody::Json(body) => body.clone(),
                    TelegramBody::Multipart { file, .. } => json!(String::from_utf8_lossy(file)),
                })
                .collect()
        }
        fn texts(&self) -> Vec<String> {
            let texts = self.calls("/sendMessage");
            texts
                .iter()
                .map(|body| body["text"].as_str().unwrap().trim().to_owned())
                .collect()
        }
    }

    impl TelegramHttp for Telegram {
        fn post(
            &self,
            url: &str,
            body: &TelegramBody,
            _: Duration,
        ) -> Result<TelegramResponse, String> {
            if let Some(active) = &*self.active.lock().unwrap() {
                if url.ends_with("/sendMessage") {
                    active.begin_message("telegram:42");
                }
            }
            let mut calls = self.calls.lock().unwrap();
            calls.push((url.into(), body.clone()));
            Ok(TelegramResponse {
                status: 200,
                content_type: None,
                body: json!({ "result": { "message_id": calls.len() } })
                    .to_string()
                    .into(),
            })
        }
        fn get(&self, url: &str, _: Duration) -> Result<TelegramResponse, String> {
            Ok(if url.contains("/getFile?") {
                TelegramResponse {
                    status: 200,
                    content_type: None,
                    body: r#"{"ok":true,"result":{"file_path":"voice/a.oga"}}"#.into(),
                }
            } else {
                TelegramResponse {
                    status: self.file_status,
                    content_type: Some("audio/ogg".into()),
                    body: b"FILE".to_vec(),
                }
            })
        }
    }

    /// Hears "what time is it" and speaks by echoing the text.
    struct Audio;

    impl AudioHttp for Audio {
        fn post_form(
            &self,
            _: &str,
            _: &[(&str, String)],
            form: &AudioForm,
            _: Duration,
        ) -> Result<AudioHttpResponse, String> {
            assert_eq!(form.audio, b"FILE");
            Ok(AudioHttpResponse {
                status: 200,
                content_type: None,
                body: br#"{"text":"what time is it"}"#.to_vec(),
            })
        }
        fn post_json(
            &self,
            _: &str,
            _: &[(&str, String)],
            body: &Value,
            _: Duration,
        ) -> Result<AudioHttpResponse, String> {
            Ok(AudioHttpResponse {
                status: 200,
                content_type: Some("audio/mpeg".into()),
                body: body["input"].as_str().unwrap().into(),
            })
        }
    }

    type Script = dyn Fn(usize, &HarnessRequest) -> Vec<HarnessChunk> + Send + Sync;

    /// Plays a script, given the number of the call.
    struct Model {
        script: Box<Script>,
        requests: Mutex<Vec<HarnessRequest>>,
    }

    impl Harness for Model {
        fn id(&self) -> &str {
            "mock"
        }
        fn available(&self) -> bool {
            true
        }
        fn invoke(&self, request: HarnessRequest) -> ChunkStream {
            let mut requests = self.requests.lock().unwrap();
            requests.push(request.clone());
            Box::new((self.script)(requests.len(), &request).into_iter())
        }
    }

    fn text(text: &str) -> HarnessChunk {
        HarnessChunk::Text(text.into())
    }

    fn tool() -> HarnessChunk {
        HarnessChunk::Progress {
            note: "bash: ls".into(),
            tool: Some(ToolCallDetail::default()),
        }
    }

    fn done(text: &str, meta: Value) -> HarnessChunk {
        HarnessChunk::Done {
            final_text: text.into(),
            final_segment: None,
            meta: meta.as_object().unwrap().clone(),
        }
    }

    fn says(reply: &'static str) -> impl Fn(usize, &HarnessRequest) -> Vec<HarnessChunk> {
        move |_, _| vec![text(reply), done(reply, json!({}))]
    }

    struct Bench {
        turns: TelegramTurns,
        telegram: Arc<Telegram>,
        model: Arc<Model>,
    }

    impl Bench {
        fn answer(&self, message: Value) {
            self.answer_in(message, None);
        }
        fn answer_in(&self, message: Value, context: Option<&str>) {
            let mut message = message;
            message["from"] = json!({ "id": 42 });
            if message.get("chat").is_none() {
                message["chat"] = json!({ "id": 42, "type": "private" });
            }
            let update = [json!({ "update_id": 7, "message": message })];
            let message = super::super::telegram_parse::parse_get_updates_result(&update, 0.0)
                .updates
                .remove(0);
            let admitted = Admitted {
                message,
                trusted: true,
                context: context.map(str::to_owned),
            };
            let (token, signal) = self.turns.active.start_turn("telegram:42");
            self.turns.answer(admitted, &signal).unwrap();
            self.turns.active.finish_turn("telegram:42", token);
        }
        fn asked(&self) -> Vec<String> {
            let requests = self.model.requests.lock().unwrap();
            requests.iter().map(|r| r.user_message.clone()).collect()
        }
        fn prompt(&self) -> String {
            self.model.requests.lock().unwrap()[0].system_prompt.clone()
        }
    }

    /// One persona in its own home, with a voice provider.
    fn bench(
        script: impl Fn(usize, &HarnessRequest) -> Vec<HarnessChunk> + Send + Sync + 'static,
        telegram: Telegram,
        test: impl FnOnce(Bench),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let home = |name: &str| dir.path().join(name).display().to_string();
        let scope = EngineScope {
            config_home: home("config"),
            data_home: home("data"),
            state_home: home("state"),
            log_sink: None,
            persona: None,
        };
        run_in_engine_scope(scope, || {
            let mut config = crate::config::load(None).unwrap();
            config.voice = json!({
                "provider": "openai-compatible",
                "openaiCompatible": {
                    "baseUrl": "https://voice.test/v1", "keyEnv": "VOICE_KEY",
                    "sttModel": "s", "ttsModel": "t", "voice": "v",
                },
            });
            config.telegram_streaming = Some(json!({
                "narrationFlushMs": 0, "bubbleMaxSentences": 1,
                "bubbleMaxChars": 700, "bubbleDelayMs": 0,
            }));
            let persona_dir = config.personas_dir.join("kai");
            std::fs::create_dir_all(&persona_dir).unwrap();
            std::fs::write(persona_dir.join("SOUL.md"), "soul").unwrap();
            let model = Arc::new(Model {
                script: Box::new(script),
                requests: Mutex::default(),
            });
            let runner = DaemonTurnRunner::for_tests(config, "kai");
            runner.replace_harnesses(vec![model.clone()]);
            let telegram = Arc::new(telegram);
            let mut turns = TelegramTurns::new(
                Arc::new(runner),
                Arc::new(TelegramBot::new("TOKEN", telegram.clone())),
                Arc::new(ActiveTurns::new()),
                Some("kai_bot".into()),
            );
            turns.audio = Arc::new(Audio);
            turns.secret = |_, _| Some("key".into());
            turns.timers = Arc::new(FakeTimers::default());
            test(Bench {
                turns,
                telegram,
                model,
            });
        });
    }

    fn up() -> Telegram {
        Telegram {
            file_status: 200,
            ..Telegram::default()
        }
    }

    fn voice() -> Value {
        json!({ "voice": { "file_id": "v", "duration": 1, "mime_type": "audio/ogg" } })
    }

    #[test]
    fn a_text_turn_types_then_streams_one_bubble_per_sentence() {
        let script = |_, _: &HarnessRequest| {
            vec![
                text("Hello there. How are"),
                text(" you?"),
                done("Hello there. How are you?", json!({})),
            ]
        };
        bench(script, up(), |b| {
            b.answer(json!({ "text": "hi" }));
            assert_eq!(b.telegram.texts(), ["Hello there.", "How are you?"]);
            assert!(b.prompt().contains(CHAT_REPLY_INSTRUCTION));
            assert!(!b.prompt().contains(VOICE_REPLY_INSTRUCTION));
        });
    }

    #[test]
    fn the_model_reads_the_group_then_the_quote_then_the_message() {
        bench(says("ok"), up(), |b| {
            let message = json!({
                "chat": { "id": 42, "type": "group" },
                "text": "@kai_bot deploy now",
                "reply_to_message": { "message_id": 3, "text": "ready?", "from": { "is_bot": true } },
            });
            b.answer_in(message, Some("[Recent]"));
            let asked = &b.asked()[0];
            assert!(asked.starts_with("[Recent]\n\n["), "{asked}");
            assert!(asked.contains("ready?"), "{asked}");
            assert!(asked.ends_with("\n\ndeploy now"), "{asked}");
        });
    }

    #[test]
    fn an_empty_reply_is_named_in_a_dm_and_silent_in_a_group() {
        let script = |_, _: &HarnessRequest| vec![done("", json!({}))];
        bench(script, up(), |b| {
            b.answer(json!({ "text": "hi" }));
            assert_eq!(b.telegram.texts(), ["(no reply)"]);
            b.answer(json!({ "text": "hi", "chat": { "id": 42, "type": "group" } }));
            assert_eq!(b.telegram.texts().len(), 1);
        });
    }

    #[test]
    fn a_voice_note_is_answered_by_voice_with_the_answer_only() {
        let script = |_, _: &HarnessRequest| {
            vec![
                text("Let me check. "),
                tool(),
                text("It is noon."),
                done("Let me check. It is noon.", json!({})),
            ]
        };
        bench(script, up(), |b| {
            b.answer(voice());
            assert_eq!(b.asked(), ["what time is it"]);
            assert_eq!(b.telegram.calls("/sendVoice"), ["It is noon."]);
            assert!(b.telegram.texts().is_empty());
            assert!(b.prompt().contains(VOICE_REPLY_INSTRUCTION));
        });
    }

    #[test]
    fn a_voice_note_nobody_can_transcribe_is_explained_without_a_turn() {
        bench(says("ok"), up(), |mut b| {
            b.turns.secret = |_, _| None;
            b.answer(voice());
            assert!(b.telegram.texts()[0].contains("voice key not loaded"));
            assert!(b.asked().is_empty());
        });
    }

    #[test]
    fn the_reply_mode_the_model_asked_for_applies_to_this_answer_and_the_next() {
        let script = |call, _: &HarnessRequest| {
            let meta = if call == 1 {
                json!({ "replyMode": "voice" })
            } else {
                json!({})
            };
            vec![done("Spoken.", meta)]
        };
        bench(script, up(), |b| {
            b.answer(json!({ "text": "say it" }));
            b.answer(json!({ "text": "again" }));
            assert_eq!(b.telegram.calls("/sendVoice"), ["Spoken.", "Spoken."]);
            assert!(b.telegram.texts().is_empty());
            let overrides = Overrides::new("kai", "telegram:42");
            assert_eq!(overrides.get().unwrap(), Some(ReplyMode::Voice));
        });
    }

    #[test]
    fn a_failed_turn_gets_a_human_reply_never_the_diagnostic() {
        let script = |call, _: &HarnessRequest| {
            if call == 1 {
                vec![HarnessChunk::Error(HarnessError {
                    error: "idle timeout".into(),
                    ..Default::default()
                })]
            } else {
                vec![text("Try again?"), done("Try again?", json!({}))]
            }
        };
        bench(script, up(), |b| {
            b.answer(json!({ "text": "hi" }));
            assert_eq!(b.telegram.texts(), ["Try again?"]);
        });
    }

    #[test]
    fn a_message_sent_while_the_reply_goes_out_does_not_cut_it_off() {
        let script = |_, _: &HarnessRequest| vec![done("One. Two. Three.", json!({}))];
        bench(script, up(), |b| {
            *b.telegram.active.lock().unwrap() = Some(b.turns.active.clone());
            b.answer(json!({ "text": "count" }));
            assert_eq!(b.telegram.texts(), ["One.", "Two.", "Three."]);
        });
    }

    fn document(name: &str, size: u64) -> Value {
        json!({
            "caption": "read this",
            "document": { "file_id": "d", "file_name": name, "file_size": size },
        })
    }

    #[test]
    fn a_file_is_saved_inside_the_inbox_and_the_model_gets_its_path() {
        bench(says("ok"), up(), |b| {
            b.answer(document("../../etc/passwd", 4));
            let path = inbox_dir("42").join("7-passwd");
            assert_eq!(std::fs::read(&path).unwrap(), b"FILE");
            let line = format!("read this\n\n[attached: {}]", path.display());
            assert_eq!(b.asked(), [line]);
        });
    }

    #[test]
    fn a_file_that_cannot_be_fetched_is_named_to_the_model() {
        bench(says("ok"), Telegram::default(), |b| {
            b.answer(document("a.pdf", 21 * 1024 * 1024));
            b.answer(document("b.pdf", 4));
            let asked = b.asked();
            assert!(asked[0].contains("too large to fetch: a.pdf"), "{asked:?}");
            assert!(
                asked[1].contains("couldn't download: b.pdf (HTTP 0)"),
                "{asked:?}"
            );
        });
    }

    #[test]
    fn a_reaction_names_the_message_it_is_on_and_stays_silent() {
        let script = |call, _: &HarnessRequest| {
            let reply = if call == 2 { "SILENT" } else { "Deployed." };
            vec![text(reply), done(reply, json!({}))]
        };
        bench(script, up(), |b| {
            b.answer(json!({ "text": "deploy" }));
            let sent = b.telegram.calls.lock().unwrap().len();
            let mut reaction = ChannelReaction {
                conversation_id: "42".into(),
                sender_id: "42".into(),
                from_username: None,
                target_message_id: sent.to_string(),
                emoji: "👍".into(),
                action: super::super::reactions::ReactionAction::Added,
            };
            b.turns.react(&reaction, &AbortSignal::new()).unwrap();
            assert!(b.asked()[1].contains("Deployed."), "{:?}", b.asked());
            assert_eq!(b.telegram.texts().len(), 1);
            reaction.emoji = "😡".into();
            b.turns.react(&reaction, &AbortSignal::new()).unwrap();
            assert_eq!(b.telegram.texts().len(), 2);
        });
    }

    #[test]
    fn a_stopped_turn_sends_nothing_more() {
        bench(says("late"), up(), |b| {
            let signal = AbortSignal::new();
            signal.abort_with_reason("stop");
            b.turns.bot.send_text(&signal, "42", "late").unwrap();
            assert!(b.telegram.texts().is_empty());
        });
    }
}

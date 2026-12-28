use super::*;
use crate::audio::{AudioForm, AudioHttpResponse};
use crate::channels::daemon_lifecycle::DaemonLifecycle;
use crate::channels::daemon_phantomchat::{record_app_caps, run_live_message};
use crate::channels::daemon_phantomchat_intake::tests::{run, text as message_json, Relay};
use crate::channels::phantomchat::blossom_upload::tests::{open, Servers};
use crate::channels::phantomchat::relay_catchup::RelayCatchUp;
use crate::channels::phantomchat::relay_pool::{OutboundRelayPool, ReadbackTiming};
use crate::channels::phantomchat::transport::LiveGroupDelivery;
use crate::channels::reactions::RecentOutbound;
use crate::engine_scope::{run_in_engine_scope, EngineScope};
use crate::reply_mode::ReplyMode;
use crate::turn::harness::{ChunkStream, Harness, HarnessRequest};
use crate::turn::tool_note::ToolCallDetail;
use nostr::{Event, EventBuilder, Keys, Kind};
use serde_json::Value;
use std::collections::HashSet;
use std::sync::Mutex as StdMutex;
use std::time::Duration;
use tokio::sync::Mutex;

/// Speaks by echoing the text.
struct Echo;

impl AudioHttp for Echo {
    fn post_form(
        &self,
        _: &str,
        _: &[(&str, String)],
        _: &AudioForm,
        _: Duration,
    ) -> Result<AudioHttpResponse, String> {
        unreachable!("nothing to transcribe")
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
            content_type: Some("audio/ogg".into()),
            body: body["input"].as_str().unwrap().into(),
        })
    }
}

type Script = dyn Fn(&HarnessRequest) -> Vec<HarnessChunk> + Send + Sync;

struct Model {
    script: Box<Script>,
    requests: StdMutex<Vec<HarnessRequest>>,
}

impl Harness for Model {
    fn id(&self) -> &str {
        "mock"
    }
    fn available(&self) -> bool {
        true
    }
    fn invoke(&self, request: HarnessRequest) -> ChunkStream {
        self.requests.lock().unwrap().push(request.clone());
        Box::new((self.script)(&request).into_iter())
    }
}

fn say(text: &str) -> HarnessChunk {
    HarnessChunk::Text(text.into())
}

fn tool() -> HarnessChunk {
    HarnessChunk::Progress {
        note: "bash: ls".into(),
        tool: Some(ToolCallDetail::default()),
    }
}

fn done(text: &str) -> HarnessChunk {
    HarnessChunk::Done {
        final_text: text.into(),
        final_segment: None,
        meta: Default::default(),
    }
}

fn profile(keys: &Keys, name: &str, bot: bool) -> Event {
    let content = json!({"name": name, "bot": bot}).to_string();
    let event = EventBuilder::new(Kind::Metadata, content);
    event.sign_with_keys(keys).unwrap()
}

/// One phantom, "kai", with the principal Andrew and the teammate Lena.
struct Bench {
    kai: Keys,
    andrew: Keys,
    lena: Keys,
    relay: Relay,
    servers: Arc<Servers>,
    model: Arc<Model>,
    turns: Arc<ActiveTurns>,
    /// Whether anyone could still interrupt once the reply was out.
    interruptible: StdMutex<Option<bool>>,
    handoffs: StdMutex<u64>,
    dir: PathBuf,
}

struct Ask {
    /// The room it was said in, and whether Lena said it.
    group: Option<bool>,
    signal: AbortSignal,
    apps: Option<ReaderApps>,
    uploads: &'static str,
    /// Capability tokens the sender's app advertises on its rumor; `Some(&[])`
    /// is a message that advertised none, `None` records no capability
    /// message at all.
    caps: Option<&'static [&'static str]>,
}

const DIRECT: Option<bool> = None;
const FROM_ANDREW: Option<bool> = Some(false);
const FROM_LENA: Option<bool> = Some(true);

fn ask(group: Option<bool>) -> Ask {
    Ask {
        group,
        signal: AbortSignal::new(),
        apps: None,
        uploads: "one",
        caps: None,
    }
}

impl Bench {
    fn conversation(&self, group: Option<bool>) -> String {
        match group {
            Some(_) => "phantomchat:group:room".into(),
            None => format!("phantomchat:{}", self.andrew.public_key().to_hex()),
        }
    }

    fn answer_by_voice(&self, group: Option<bool>) {
        let overrides = Overrides::new("kai", &self.conversation(group));
        overrides.set(Some(ReplyMode::Voice)).unwrap();
    }

    fn set_team(&self, members: &[&Keys]) {
        let hexes: Vec<String> = members.iter().map(|k| k.public_key().to_hex()).collect();
        let groups = json!({"group:room": {"roster": hexes}}).to_string();
        std::fs::write(self.dir.join("phantomchat-groups.json"), groups).unwrap();
    }

    async fn answer(&self, ask: Ask) {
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
        let daemon = DaemonLifecycle::acquire(&self.dir.join("run.lock")).unwrap();
        let runner = DaemonTurnRunner::for_tests(config, "kai");
        runner.replace_harnesses(vec![self.model.clone()]);
        let v2 = V2Context::new(self.kai.clone());
        let relays = vec![self.relay.url.clone()];
        let timing = ReadbackTiming {
            settle: Duration::ZERO,
            timeout: Duration::from_secs(1),
        };
        let pool = OutboundRelayPool::new(relays.clone(), self.kai.clone(), timing).unwrap();
        let (outbound, recent) = (Mutex::new(pool), Mutex::new(RecentOutbound::new()));
        let lookup = RelayCatchUp::new(relays, self.kai.clone()).ok();
        let own = self.kai.public_key().to_hex();
        let bots = BotProfiles::new(&own, &HashSet::new(), lookup);
        let people = [&self.andrew, &self.lena].map(|keys| keys.public_key().to_hex());
        bots.resolve(people.clone()).await;
        let runner = Arc::new(runner);
        let intake = Intake {
            bots: Arc::new(bots),
            speech: Speech {
                audio: Arc::new(Echo),
                upload: self.servers.clone(),
                secret: |_, _| Some("key".into()),
                servers: Some(vec![format!("https://{}", ask.uploads)]),
            },
            turns: self.turns.clone(),
            ..Intake::for_tests(&daemon, runner, &self.dir, &v2, &outbound, &recent)
        };
        let from_lena = ask.group == FROM_LENA;
        let sender = if from_lena { &self.lena } else { &self.andrew };
        let mut tags = vec![vec!["p".to_string(), own]];
        if ask.group.is_some() {
            tags.push(vec!["group".into(), "room".into()]);
            tags.extend(people.map(|hex| vec!["p".into(), hex]));
        }
        if let Some(caps) = ask.caps {
            if !caps.is_empty() {
                let mut tag = vec!["caps".to_string()];
                tag.extend(caps.iter().map(|cap| (*cap).to_string()));
                tags.push(tag);
            }
        }
        let content = message_json("m", "hi");
        let message = AdmittedMessage {
            rumor: crate::channels::phantomchat::crypto::create_rumor(sender, content, tags, 1)
                .unwrap(),
            live: true,
            group_delivery: ask
                .group
                .map(|woken_by_phantom| LiveGroupDelivery::Wake { woken_by_phantom }),
            tier: SenderTier::Principal,
            sender_label: None,
            allowed: false,
            context_sources: Vec::new(),
            absorbed_ids: Vec::new(),
            also_waiting: String::new(),
        };
        if ask.caps.is_some() {
            record_app_caps(&intake, &message);
        }
        let conversation = message.conversation();
        let (_, turn) = intake.turns.start_turn(&conversation);
        let signal = AbortSignal::any([turn, ask.signal]);
        match ask.apps {
            None => run_live_message(&intake, &message, signal).await.unwrap(),
            Some(apps) => {
                let turn = ChatTurn {
                    conversation: conversation.clone(),
                    prompt: "hi".into(),
                    detail: None,
                    audience: ReplyAudience::Shared,
                    apps,
                };
                answer(&intake, &message, turn, signal).await.unwrap();
            }
        }
        *self.interruptible.lock().unwrap() =
            Some(intake.turns.active_signal(&conversation).is_some());
        *self.handoffs.lock().unwrap() = intake.take_own_handoffs("room");
        let mut pool = outbound.lock().await;
        pool.flush().await.unwrap();
    }

    /// The messages `reader` was sent, oldest first.
    fn messages(&self, reader: &Keys) -> Vec<Value> {
        let rumors = self.relay.read_by(reader, &self.kai);
        let parsed = rumors.into_iter().map(|rumor| {
            serde_json::from_str(&rumor.content).unwrap_or(json!({"content": rumor.content}))
        });
        parsed.collect()
    }

    fn texts(&self, reader: &Keys) -> Vec<String> {
        let messages = self.messages(reader).into_iter();
        messages
            .filter(|message| message["type"] != "voice")
            .map(|message| message["content"].as_str().unwrap().trim().to_owned())
            .collect()
    }

    /// What `reader` hears, played with what the message carries.
    fn spoken(&self, reader: &Keys) -> Vec<String> {
        let puts = self.servers.puts.lock().unwrap();
        let messages = self.messages(reader).into_iter();
        let mut spoken = Vec::new();
        for message in messages.filter(|message| message["type"] == "voice") {
            let Envelope::Media { media, .. } = parse_envelope(&message.to_string()) else {
                panic!("not a file: {message}");
            };
            let sent = puts.iter().find_map(|(.., body)| {
                let hash = crate::channels::file_encrypt::sha256_hex(body);
                (hash == media.sha256).then_some(body)
            });
            let heard = open(&media.key_hex, &media.iv_hex, &media.sha256, sent.unwrap());
            spoken.push(String::from_utf8(heard).unwrap());
        }
        spoken
    }

    fn events(&self, kind: u16) -> Vec<Event> {
        let published = self.relay.published.lock().unwrap();
        let events = published.iter().filter(|event| event.kind.as_u16() == kind);
        events.cloned().collect()
    }

    fn dots(&self) -> Vec<String> {
        let ticks = self.events(20001).into_iter();
        ticks.map(|tick| tick.content).collect()
    }

    fn request(&self) -> HarnessRequest {
        self.model.requests.lock().unwrap()[0].clone()
    }

    fn last_request(&self) -> HarnessRequest {
        self.model.requests.lock().unwrap().last().unwrap().clone()
    }
}

fn bench<F: std::future::Future<Output = ()>>(
    script: impl Fn(&HarnessRequest) -> Vec<HarnessChunk> + Send + Sync + 'static,
    test: impl FnOnce(Bench) -> F,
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
        run(async {
            let [kai, andrew, lena] = [(); 3].map(|()| Keys::generate());
            let profiles = vec![
                profile(&andrew, "Andrew", false),
                profile(&lena, "Lena", true),
            ];
            let relay = Relay::start(profiles).await;
            let config = crate::config::load(None).unwrap();
            let persona_dir = config.personas_dir.join("kai");
            std::fs::create_dir_all(&persona_dir).unwrap();
            std::fs::write(persona_dir.join("SOUL.md"), "soul").unwrap();
            let channel = json!({
                "relays": [relay.url], "nsec": kai.secret_key().to_secret_hex(),
                "allowed_npubs": [andrew.public_key().to_hex()],
            });
            std::fs::write(persona_dir.join("phantomchat.json"), channel.to_string()).unwrap();
            let bench = Bench {
                kai,
                andrew,
                lena,
                relay,
                servers: Arc::default(),
                model: Arc::new(Model {
                    script: Box::new(script),
                    requests: StdMutex::default(),
                }),
                turns: Arc::default(),
                interruptible: StdMutex::default(),
                handoffs: StdMutex::default(),
                dir: persona_dir,
            };
            test(bench).await;
        })
    });
}

fn checks_then_answers(_: &HarnessRequest) -> Vec<HarnessChunk> {
    vec![
        say("Let me check. "),
        tool(),
        say("It is noon. "),
        say("Lunch is"),
        say(" ready."),
        done("Let me check. It is noon. Lunch is ready."),
    ]
}

#[test]
fn a_direct_message_is_answered_bubble_by_bubble_while_the_dots_run() {
    bench(checks_then_answers, |b| async move {
        b.answer(ask(DIRECT)).await;
        let expected = ["Let me check.", "It is noon.", "Lunch is ready."];
        assert_eq!(b.texts(&b.andrew), expected);
        let dots = b.dots();
        assert_eq!(dots.last().unwrap(), "stop");
        assert!(dots[..dots.len() - 1].iter().all(|tick| tick.is_empty()));
        let request = b.request();
        let prompt = &request.system_prompt;
        assert!(prompt.contains(CHAT_REPLY_INSTRUCTION));
        assert!(prompt.contains(PHANTOMCHAT_INSTRUCTION));
        assert!(!prompt.contains(PHANTOMCHAT_TEAM_INSTRUCTION));
        assert!(!prompt.contains(VOICE_REPLY_INSTRUCTION));
        // A message that arrives now waits instead of cutting the reply short.
        assert_eq!(*b.interruptible.lock().unwrap(), Some(false));
    });
}

#[test]
fn a_spoken_reply_is_one_voice_note_with_the_answer_only() {
    bench(checks_then_answers, |b| async move {
        b.answer_by_voice(DIRECT);
        b.answer(ask(DIRECT)).await;
        assert_eq!(b.spoken(&b.andrew), ["It is noon. Lunch is ready."]);
        assert!(b.texts(&b.andrew).is_empty());
        let dots = b.dots();
        assert_eq!(dots.last().unwrap(), "stop");
        assert!(dots.len() > 1);
        assert!(dots[..dots.len() - 1]
            .iter()
            .all(|tick| tick == "recording"));
        assert!(b.request().system_prompt.contains(VOICE_REPLY_INSTRUCTION));
    });
}

#[test]
fn a_voice_note_that_cannot_be_uploaded_is_sent_as_text() {
    bench(checks_then_answers, |b| async move {
        b.answer_by_voice(DIRECT);
        let uploads = "down";
        b.answer(Ask {
            uploads,
            ..ask(DIRECT)
        })
        .await;
        assert_eq!(b.texts(&b.andrew).join(" "), "It is noon. Lunch is ready.");
    });
}

#[test]
fn a_request_to_a_teammate_arrives_in_one_piece() {
    let reply = "The build is green. Please review it. Thanks @Lena";
    let script = move |_: &HarnessRequest| vec![say(reply), done(reply)];
    bench(script, |b| async move {
        b.set_team(&[&b.kai, &b.andrew, &b.lena]);
        b.answer(ask(FROM_ANDREW)).await;
        assert_eq!(b.texts(&b.lena), [reply]);
        assert_eq!(b.texts(&b.andrew), [reply]);
        assert_eq!(*b.handoffs.lock().unwrap(), 1);
        let prompt = b.request().system_prompt;
        assert!(prompt.contains(PHANTOMCHAT_TEAM_INSTRUCTION));
        // The dots belong to the group, and reach everyone in it.
        for tick in b.events(20001) {
            let tags: Vec<_> = tick.tags.iter().map(|t| t.as_slice().to_vec()).collect();
            assert_eq!(tags[0], ["group", "room"]);
            assert_eq!(tags.len(), 3);
        }
    });
}

#[test]
fn a_mention_of_nobody_is_reported_once_after_the_whole_answer() {
    let reply = "The build is green. Please review it, @lenawork.";
    let script = move |_: &HarnessRequest| vec![say(reply), done(reply)];
    bench(script, |b| async move {
        b.set_team(&[&b.kai, &b.andrew, &b.lena]);
        b.answer(ask(FROM_ANDREW)).await;
        let texts = b.texts(&b.andrew);
        assert_eq!(texts[..2].join(" "), reply);
        assert_eq!(texts.len(), 3, "{texts:?}");
        assert!(texts[2].contains("\"lenawork\""), "{texts:?}");
        assert_eq!(*b.handoffs.lock().unwrap(), 0);
    });
}

#[test]
fn a_spoken_group_reply_writes_out_what_a_teammate_must_read() {
    let reply = "The build is green.\n\n@Lena please review it.";
    let script = move |_: &HarnessRequest| vec![say(reply), done(reply)];
    bench(script, |b| async move {
        b.set_team(&[&b.kai, &b.andrew, &b.lena]);
        b.answer_by_voice(FROM_ANDREW);
        b.answer(ask(FROM_ANDREW)).await;
        for reader in [&b.andrew, &b.lena] {
            assert_eq!(b.spoken(reader), ["The build is green."]);
            assert_eq!(b.texts(reader), ["@Lena please review it."]);
        }
    });
}

#[test]
fn a_teammates_request_that_needs_no_answer_gets_none() {
    let script = |_: &HarnessRequest| vec![say("SILENT"), done("SILENT")];
    bench(script, |b| async move {
        b.set_team(&[&b.kai, &b.andrew, &b.lena]);
        b.answer(ask(FROM_LENA)).await;
        assert!(b.messages(&b.andrew).is_empty());
        assert_eq!(b.dots().last().unwrap(), "stop");
        let prompt = b.request().system_prompt;
        assert!(prompt.contains(PHANTOM_TEAM_HANDOFF_INSTRUCTION));
    });
}

#[test]
fn a_group_nobody_described_to_us_is_answered_where_it_spoke() {
    let script = |_: &HarnessRequest| vec![say("Hello."), done("Hello.")];
    bench(script, |b| async move {
        b.answer(ask(FROM_ANDREW)).await;
        assert_eq!(b.texts(&b.andrew), ["Hello."]);
        assert_eq!(b.texts(&b.lena), ["Hello."]);
    });
}

#[test]
fn a_stopped_turn_says_nothing_more_but_clears_its_dots() {
    let stop = AbortSignal::new();
    let press = stop.clone();
    let script = move |_: &HarnessRequest| {
        press.abort_with_reason("stop");
        vec![say("Half an ans"), done("Half an answer.")]
    };
    bench(script, |b| async move {
        let signal = stop.clone();
        b.answer(Ask {
            signal,
            ..ask(DIRECT)
        })
        .await;
        assert!(b.texts(&b.andrew).is_empty());
        assert_eq!(b.dots().last().unwrap(), "stop");
    });
}

#[test]
fn the_card_and_activity_gates_follow_the_humans_latest_caps_message() {
    bench(checks_then_answers, |b| async move {
        b.set_team(&[&b.kai, &b.andrew, &b.lena]);
        b.answer(Ask {
            caps: Some(&["openui:1", "activity:1"]),
            ..ask(FROM_ANDREW)
        })
        .await;
        let prompt = b.last_request().system_prompt;
        assert!(prompt.contains(PHANTOMCHAT_CARDS_INSTRUCTION), "{prompt}");
        assert!(
            prompt.contains(crate::channels::activity::ACTIVITY_INSTRUCTION),
            "{prompt}"
        );
        assert!(!b.events(20002).is_empty());

        // The same person's next message advertises nothing: both gates
        // close, and no activity bubble goes out.
        let before = b.events(20002).len();
        b.answer(Ask {
            caps: Some(&[]),
            ..ask(FROM_ANDREW)
        })
        .await;
        let prompt = b.last_request().system_prompt;
        assert!(!prompt.contains(PHANTOMCHAT_CARDS_INSTRUCTION), "{prompt}");
        assert!(
            !prompt.contains(crate::channels::activity::ACTIVITY_INSTRUCTION),
            "{prompt}"
        );
        assert_eq!(b.events(20002).len(), before);
    });
}

fn card_reply(_: &HarnessRequest) -> Vec<HarnessChunk> {
    vec![done("Two PRs.\n```openui\nroot = Card(\"PRs\", [])\n```\n")]
}

#[test]
fn a_phantomchats_card_is_drawn_only_when_the_readers_app_can_draw_it() {
    bench(card_reply, |b| async move {
        b.set_team(&[&b.kai, &b.andrew, &b.lena]);
        b.answer(Ask {
            caps: Some(&["openui:1"]),
            ..ask(FROM_ANDREW)
        })
        .await;
        assert!(
            b.texts(&b.andrew).join("\n").contains("```openui"),
            "{:?}",
            b.texts(&b.andrew)
        );

        let before = b.texts(&b.andrew).len();
        b.answer(Ask {
            caps: Some(&[]),
            ..ask(FROM_ANDREW)
        })
        .await;
        let texts = b.texts(&b.andrew);
        let second: Vec<&str> = texts[before..].iter().map(String::as_str).collect();
        assert_eq!(second, ["Two PRs."], "{texts:?}");
    });
}

#[test]
fn tool_steps_go_to_the_activity_bubble_of_people_only() {
    bench(checks_then_answers, |b| async move {
        b.set_team(&[&b.kai, &b.andrew, &b.lena]);
        let apps = Some(ReaderApps {
            cards: true,
            activity: true,
        });
        b.answer(Ask {
            apps,
            ..ask(FROM_ANDREW)
        })
        .await;
        let updates = b.events(20002);
        assert!(!updates.is_empty());
        let read = |event: &Event| -> Value {
            assert_eq!(
                event.tags.public_keys().collect::<Vec<_>>(),
                [&b.andrew.public_key()]
            );
            let secret = b.andrew.secret_key();
            let state =
                nostr::nips::nip44::decrypt(secret, &b.kai.public_key(), &event.content).unwrap();
            serde_json::from_str(&state).unwrap()
        };
        let closing = updates.iter().map(read).find(|state| state["done"] == true);
        let lines = closing.unwrap()["lines"].to_string();
        assert!(lines.contains("Let me check."), "{lines}");
        assert_eq!(b.texts(&b.andrew).join(" "), "It is noon. Lunch is ready.");
        let prompt = b.request().system_prompt;
        assert!(prompt.contains(PHANTOMCHAT_CARDS_INSTRUCTION));
        assert!(prompt.contains(crate::channels::activity::ACTIVITY_INSTRUCTION));
    });
}

const WALL: &str = "The backup of the new server ran again last night and this time every one of \
     the 12 checks passed, which means that nothing was lost, that the old copy can stay where it \
     is for now, and that there is nothing you have to do today, although I would still like to \
     try a full restore on a spare machine before we delete anything at all.";

const WALL_AS_CARD: &str =
    "The backup worked.\n```openui\nroot = Card(\"All 12 checks passed\", [t])\n\
     t = Text(\"Nothing to do today.\")\n```";

fn cards() -> Ask {
    Ask {
        caps: Some(&["openui:1", "activity:1"]),
        ..ask(FROM_ANDREW)
    }
}

/// Answers a turn with `reply` and the rewrite of it with `rewrite`.
fn rewriter(
    reply: &'static str,
    rewrite: &'static str,
) -> impl Fn(&HarnessRequest) -> Vec<HarnessChunk> {
    move |request| {
        let rewriting = request
            .system_prompt
            .contains("reformat one finished chat reply");
        let text = if rewriting { rewrite } else { reply };
        vec![say(text), done(text)]
    }
}

#[test]
fn a_wall_of_text_arrives_as_a_card() {
    bench(rewriter(WALL, WALL_AS_CARD), |b| async move {
        b.answer(cards()).await;
        assert_eq!(b.texts(&b.andrew).join("\n"), WALL_AS_CARD);
        let request = b.last_request();
        assert_eq!(
            request.tools_mode,
            Some(crate::turn::harness::ToolsMode::None)
        );
        assert!(request.user_message.contains("every one of the 12 checks"));
    });
}

#[test]
fn a_reply_is_sent_as_written_when_its_rewrite_is_no_good() {
    for rewrite in [
        "KEEP",
        "",
        "It went fine.",
        "Now @Lena knows.\n```openui\nroot = Card(\"x\", [])\n```",
    ] {
        bench(rewriter(WALL, rewrite), |b| async move {
            b.answer(cards()).await;
            assert_eq!(b.texts(&b.andrew).join(" "), WALL, "{rewrite}");
        });
    }
}

#[test]
fn a_message_during_the_rewrite_gets_the_reply_as_written() {
    let turns: Arc<std::sync::OnceLock<Arc<ActiveTurns>>> = Arc::default();
    let seen = turns.clone();
    let rewrite = rewriter(WALL, WALL_AS_CARD);
    let script = move |request: &HarnessRequest| {
        if request
            .system_prompt
            .contains("reformat one finished chat reply")
        {
            let turns = seen.get().unwrap();
            turns.begin_message("phantomchat:group:room");
            assert!(request.signal.as_ref().unwrap().is_aborted());
            return Vec::new();
        }
        rewrite(request)
    };
    bench(script, |b| async move {
        turns.set(b.turns.clone()).ok();
        b.answer(cards()).await;
        assert_eq!(b.model.requests.lock().unwrap().len(), 2);
        assert_eq!(b.texts(&b.andrew).join(" "), WALL);
    });
}

#[test]
fn a_reply_is_not_rewritten_when_it_is_short_or_its_reader_cannot_draw_cards() {
    bench(rewriter("All is well.", WALL_AS_CARD), |b| async move {
        b.answer(cards()).await;
        assert_eq!(b.texts(&b.andrew), ["All is well."]);
    });
    bench(rewriter(WALL, WALL_AS_CARD), |b| async move {
        b.answer(ask(FROM_ANDREW)).await;
        assert_eq!(b.texts(&b.andrew).join(" "), WALL);
    });
}

#[test]
fn a_long_request_to_a_teammate_keeps_its_words() {
    let reply: &'static str = Box::leak(format!("{WALL} @Lena please review it.").into());
    bench(rewriter(reply, WALL_AS_CARD), move |b| async move {
        b.set_team(&[&b.kai, &b.andrew, &b.lena]);
        b.answer(cards()).await;
        assert_eq!(b.texts(&b.lena), [reply]);
    });
}

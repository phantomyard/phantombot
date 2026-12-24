use super::*;
use crate::channels::{
    daemon_phantomchat::{
        listen, observe_group, run_live_message, take_wake_context, Catchup, InboundLedger,
    },
    daemon_queue::drain_conversations,
    phantomchat::relay_pool::ReadbackTiming,
};
use futures_util::{SinkExt, StreamExt};
use nostr::{Event, EventBuilder, Keys, Kind};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;

/// A relay with one inbox. It hands over `inbound` as the test adds to it,
/// knows some public profiles, and records what is published.
#[derive(Clone)]
pub(in crate::channels) struct Relay {
    pub url: String,
    inbound: watch::Sender<Vec<Event>>,
    /// The phantom has its history and now hears what is new.
    live: watch::Sender<bool>,
    pub published: Arc<StdMutex<Vec<Event>>>,
}

impl Relay {
    pub async fn start(profiles: Vec<Event>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay = Relay {
            url: format!("ws://{}", listener.local_addr().unwrap()),
            inbound: watch::channel(Vec::new()).0,
            live: watch::channel(false).0,
            published: Arc::default(),
        };
        let shared = relay.clone();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let (shared, profiles) = (shared.clone(), profiles.clone());
                tokio::spawn(async move {
                    let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
                    let mut inbound = shared.inbound.subscribe();
                    let (mut inbox, mut sent) = (false, 0);
                    loop {
                        let mut answers = Vec::new();
                        tokio::select! {
                            frame = socket.next() => {
                                let Some(Ok(frame)) = frame else { return };
                                let Message::Text(text) = frame else { continue };
                                let request: Value = serde_json::from_str(&text).unwrap();
                                if request[0] == "EVENT" {
                                    let event: Event =
                                        serde_json::from_value(request[1].clone()).unwrap();
                                    answers.push(json!(["OK", event.id.to_hex(), true, ""]));
                                    shared.published.lock().unwrap().push(event);
                                } else if request[0] == "REQ" {
                                    let kept = shared.published.lock().unwrap().clone();
                                    for event in profiles.iter().chain(&kept) {
                                        let filter = &request[2];
                                        let asked = |field: &str, value: String| {
                                            filter[field].as_array().is_some_and(|list| {
                                                list.iter().any(|item| *item == value)
                                            })
                                        };
                                        if asked("ids", event.id.to_hex())
                                            || asked("authors", event.pubkey.to_hex())
                                        {
                                            answers.push(json!(["EVENT", request[1], event]));
                                        }
                                    }
                                    if !inbox && request[1] == "inbox" {
                                        // Sent while the phantom was away.
                                        inbox = true;
                                        let missed = inbound.borrow_and_update().clone();
                                        for event in &missed {
                                            answers.push(json!(["EVENT", "inbox", event]));
                                        }
                                        sent = missed.len();
                                    }
                                    answers.push(json!(["EOSE", request[1]]));
                                }
                            }
                            _ = inbound.changed(), if inbox => {}
                        }
                        if inbox {
                            let waiting = inbound.borrow_and_update().clone();
                            for event in &waiting[sent..] {
                                answers.push(json!(["EVENT", "inbox", event]));
                            }
                            sent = waiting.len();
                        }
                        for answer in answers {
                            if socket.send(answer.to_string().into()).await.is_err() {
                                return;
                            }
                        }
                        if inbox {
                            shared.live.send_replace(true);
                        }
                    }
                });
            }
        });
        relay
    }

    fn deliver(&self, events: impl IntoIterator<Item = Event>) {
        self.inbound.send_modify(|inbound| inbound.extend(events));
    }

    /// What `reader` can read of what the phantom published.
    pub fn read_by(&self, reader: &Keys, phantom: &Keys) -> Vec<Rumor> {
        let v2 = V2Context::new(reader.clone());
        v2.warm(&phantom.public_key()).unwrap();
        let mut seen = HashSet::new();
        let published = self.published.lock().unwrap();
        let read = published.iter().filter_map(|event| {
            v2.unwrap(event)
                .or_else(|_| crypto::unwrap_nip17(event, reader))
                .ok()
        });
        read.filter(|rumor| seen.insert(rumor.id.clone())).collect()
    }
}

pub(in crate::channels) fn wrap(
    from: &Keys,
    to: &Keys,
    content: &str,
    tags: &[[&str; 2]],
) -> (Event, String) {
    let now = crate::js::now_ms() as u64;
    let mut all = vec![vec!["p".to_string(), to.public_key().to_hex()]];
    all.extend(tags.iter().map(|tag| tag.map(str::to_owned).to_vec()));
    let (mut wraps, rumor) =
        crypto::wrap_nip17(from, &to.public_key(), content, all.split_off(1), now).unwrap();
    (wraps.remove(0), rumor.id)
}

pub(in crate::channels) fn text(id: &str, words: &str) -> String {
    json!({"type": "text", "id": id, "content": words}).to_string()
}

fn file(id: &str) -> String {
    let metadata = json!({
        "url": "https://blossom.example/abc", "sha256": "ab".repeat(32),
        "keyHex": "cd".repeat(32), "ivHex": "ef".repeat(12),
        "mediaType": "image", "mimeType": "image/png",
    });
    json!({"type": "image", "id": id, "content": metadata.to_string()}).to_string()
}

struct Chat {
    relay: Relay,
    phantom: Keys,
    owner: Keys,
    dir: tempfile::TempDir,
    channel: Value,
    /// Every turn that started, and how each ended.
    turns: Arc<StdMutex<Vec<String>>>,
    /// The ones that were for this phantom to answer.
    woken: Arc<StdMutex<Vec<String>>>,
    /// The catch-up lines those turns were given.
    contexts: Arc<StdMutex<Vec<String>>>,
}

impl Chat {
    async fn new(profiles: Vec<Event>, trust: impl Fn(&str) -> Value) -> Self {
        let (phantom, owner) = (Keys::generate(), Keys::generate());
        let relay = Relay::start(profiles).await;
        let dir = tempfile::tempdir().unwrap();
        let persona = dir.path().join("personas/kai");
        std::fs::create_dir_all(&persona).unwrap();
        let mut channel = trust(&owner.public_key().to_hex());
        channel["nsec"] = json!(phantom.secret_key().to_secret_hex());
        channel["relays"] = json!([relay.url]);
        std::fs::write(persona.join("phantomchat.json"), channel.to_string()).unwrap();
        Self {
            relay,
            phantom,
            owner,
            dir,
            channel,
            turns: Arc::default(),
            woken: Arc::default(),
            contexts: Arc::default(),
        }
    }

    async fn owned() -> Self {
        Self::new(vec![], |owner| json!({"allowed_npubs": [owner]})).await
    }

    fn persona_dir(&self) -> std::path::PathBuf {
        self.dir.path().join("personas/kai")
    }

    /// The team of the group "room".
    fn set_roster(&self, members: &[String]) {
        std::fs::write(
            self.persona_dir().join("phantomchat-groups.json"),
            json!({"group:room": {"roster": members}}).to_string(),
        )
        .unwrap();
    }

    fn memory_db(&self) -> std::path::PathBuf {
        self.dir.path().join("memory.sqlite")
    }

    fn send(&self, content: &str) -> String {
        let (event, id) = wrap(&self.owner, &self.phantom, content, &[]);
        self.relay.deliver([event]);
        id
    }

    /// Run the real listener until `script` returns. A turn whose text is
    /// "hang" runs until it is stopped.
    async fn while_listening<T>(&self, script: impl std::future::Future<Output = T>) -> T {
        let daemon = DaemonLifecycle::acquire(&self.dir.path().join("run.lock")).unwrap();
        let mut config = crate::notify::tests::bare_config();
        config.personas_dir = self.dir.path().join("personas");
        config.memory_db_path = self.memory_db();
        let v2 = V2Context::new(self.phantom.clone());
        let relays = vec![self.relay.url.clone()];
        let timing = ReadbackTiming::default();
        let pool = OutboundRelayPool::new(relays.clone(), self.phantom.clone(), timing).unwrap();
        let (outbound, recent) = (Mutex::new(pool), Mutex::new(RecentOutbound::new()));
        let (own_hex, siblings) = (self.phantom.public_key().to_hex(), HashSet::new());
        let dir = self.persona_dir();
        let lookup = RelayCatchUp::new(relays, self.phantom.clone()).ok();
        let runner = Arc::new(DaemonTurnRunner::for_tests(config, "kai"));
        let intake = Intake {
            bots: Arc::new(BotProfiles::new(&own_hex, &siblings, lookup)),
            ..Intake::for_tests(&daemon, runner, &dir, &v2, &outbound, &recent)
        };
        let catchup = intake.catchup.clone();
        let listener = listen(
            &daemon,
            &dir,
            &v2,
            &self.channel,
            crate::js::now_ms() as u64 / 1000,
            &own_hex,
            None,
            &siblings,
            "kai",
            &[],
            None,
            Some(intake.runner.clone() as Arc<dyn InboundLedger>),
            &intake,
            |message, signal| {
                let turns = self.turns.clone();
                // Observed at the start of its turn slot, as
                // `run_live_message` does.
                if group_id(&message.rumor).is_some() {
                    let mut states = catchup.lock().unwrap();
                    observe_group(
                        &mut states,
                        &message.conversation(),
                        message.live,
                        own_hex.eq_ignore_ascii_case(&message.rumor.pubkey),
                        message.allowed,
                        &message.rumor.pubkey,
                        message.sender_label.clone(),
                        &message.rumor.content,
                        &message.ledger_ids(),
                        message.group_delivery.as_ref(),
                        message.tier == SenderTier::Drop,
                    );
                }
                // A replay or an observe-only line runs no turn
                // (`reply_audience`): it neither wakes nor answers.
                let answers = message.live && message.tier != SenderTier::Drop;
                if answers && matches!(message.group_delivery, Some(LiveGroupDelivery::Wake { .. }))
                {
                    let text = words(&parse_envelope(&message.rumor.content)).to_owned();
                    self.woken.lock().unwrap().push(text);
                    // The catch-up preamble is taken at turn start, exactly as
                    // `run_live_message` does.
                    let conversation = message.conversation();
                    let (context, _) = take_wake_context(
                        &catchup,
                        &conversation,
                        |_, _| false,
                        message.sender_label.as_deref().unwrap_or_default(),
                        &message.rumor.content,
                    );
                    self.contexts.lock().unwrap().extend(context);
                }
                async move {
                    if !answers {
                        return Ok(());
                    }
                    let envelope = parse_envelope(&message.rumor.content);
                    let kind = if matches!(envelope, Envelope::Media { .. }) {
                        "file:"
                    } else {
                        ""
                    };
                    let line = format!("{kind}{}", words(&envelope));
                    turns.lock().unwrap().push(line.clone());
                    if line == "hang" {
                        while !signal.is_aborted() {
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                        let reason = signal.abort_reason().unwrap_or_default();
                        turns
                            .lock()
                            .unwrap()
                            .push(format!("hang stopped: {reason}"));
                    }
                    Ok(())
                }
            },
            |_| async { Ok(()) },
            |_| async { Ok(()) },
            |_, _| async { Ok(()) },
            async |_| {},
        );
        let script = async {
            let mut live = self.relay.live.subscribe();
            live.wait_for(|live| *live).await.unwrap();
            script.await
        };
        tokio::select! {
            ended = listener => panic!("listener ended: {ended:?}"),
            done = tokio::time::timeout(Duration::from_secs(20), script) => done.expect("in time"),
        }
    }

    fn turns(&self) -> Vec<String> {
        self.turns.lock().unwrap().clone()
    }

    fn answers(&self) -> Vec<Rumor> {
        self.relay.read_by(&self.owner, &self.phantom)
    }

    /// The ids the owner's app was told have arrived.
    fn receipts(&self) -> Vec<String> {
        let tag = |rumor: &Rumor, name: &str| {
            let tag = rumor.tags.iter().find(|tag| tag[0] == name);
            tag.map(|tag| tag[1].clone())
        };
        let answers = self.answers();
        let receipts = answers
            .iter()
            .filter(|rumor| tag(rumor, "receipt-type").as_deref() == Some("delivery"));
        receipts
            .map(|rumor| {
                assert_eq!(rumor.content, "");
                tag(rumor, "e").unwrap()
            })
            .collect()
    }

    fn replies(&self) -> Vec<String> {
        let answers = self.answers().into_iter().map(|rumor| rumor.content);
        answers.filter(|text| !text.is_empty()).collect()
    }
}

pub(in crate::channels) async fn until(what: &str, done: impl Fn() -> bool) {
    for _ in 0..1500 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never happened: {what}");
}

pub(in crate::channels) fn run(test: impl std::future::Future<Output = ()>) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(test);
}

fn profile(of: &Keys, bot: bool) -> Event {
    named(of, "x", bot)
}

fn named(of: &Keys, name: &str, bot: bool) -> Event {
    EventBuilder::new(
        Kind::Metadata,
        json!({"name": name, "bot": bot}).to_string(),
    )
    .sign_with_keys(of)
    .unwrap()
}

#[test]
fn a_direct_message_is_acknowledged_by_the_id_the_app_tracks() {
    run(async {
        let chat = Chat::owned().await;
        chat.while_listening(async {
            chat.send(&text("app-1", "envelope"));
            until("first receipt", || chat.receipts().len() == 1).await;
            let plain = chat.send("plain");
            until("second receipt", || chat.receipts().len() == 2).await;
            assert_eq!(chat.receipts(), ["app-1".to_string(), plain]);
            assert_eq!(chat.turns(), ["envelope", "plain"]);
        })
        .await;
    });
}

#[test]
fn a_receipt_from_the_app_starts_no_turn_and_is_not_acknowledged() {
    run(async {
        let chat = Chat::owned().await;
        chat.while_listening(async {
            let tags = [["e", "some-reply"], ["receipt-type", "delivery"]];
            let (receipt, _) = wrap(&chat.owner, &chat.phantom, "", &tags);
            chat.relay.deliver([receipt]);
            chat.send(&text("app-1", "after"));
            until("receipt", || !chat.receipts().is_empty()).await;
            assert_eq!(chat.turns(), ["after"]);
            assert_eq!(chat.receipts(), ["app-1"]);
        })
        .await;
    });
}

#[test]
fn a_phantoms_direct_message_gets_no_turn_and_no_receipt() {
    run(async {
        let teammate = Keys::generate();
        let hex = teammate.public_key().to_hex();
        let trust = |owner: &str| json!({"allowed_npubs": [owner, hex]});
        let chat = Chat::new(vec![profile(&teammate, true)], trust).await;
        chat.while_listening(async {
            let (hello, _) = wrap(&teammate, &chat.phantom, "hello, phantom", &[]);
            let (secret, _) = wrap(&teammate, &chat.phantom, "/secret A_KEY value", &[]);
            chat.relay.deliver([hello, secret]);
            chat.send(&text("app-1", "from a person"));
            until("receipt", || !chat.receipts().is_empty()).await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(chat.turns(), ["from a person"]);
            assert!(chat.relay.read_by(&teammate, &chat.phantom).is_empty());
            assert!(!chat.persona_dir().join("vault.sqlite").exists());
        })
        .await;
    });
}

#[test]
fn a_file_and_the_text_after_it_become_one_turn() {
    run(async {
        let chat = Chat::owned().await;
        chat.while_listening(async {
            chat.send(&file("file-1"));
            chat.send(&text("text-1", "what is this?"));
            until("both receipts", || chat.receipts().len() == 2).await;
            assert_eq!(chat.turns(), ["file:what is this?"]);
            assert_eq!(chat.receipts(), ["text-1", "file-1"]);
        })
        .await;
    });
}

#[test]
fn a_burst_of_files_stops_the_running_turn_once_and_loses_nothing() {
    run(async {
        let chat = Chat::owned().await;
        chat.while_listening(async {
            chat.send("hang");
            until("turn", || !chat.turns().is_empty()).await;
            chat.send(&file("file-1"));
            chat.send(&file("file-2"));
            chat.send(&text("text-1", "compare these"));
            until("every turn", || chat.turns().len() == 4).await;
            let turns = chat.turns();
            assert_eq!(
                turns[1..],
                ["hang stopped: interrupt", "file:compare these", "file:"]
            );
        })
        .await;
    });
}

#[test]
fn a_file_without_text_still_gets_its_turn_after_the_wait() {
    run(async {
        let chat = Chat::owned().await;
        chat.while_listening(async {
            let sent = Instant::now();
            chat.send(&file("file-1"));
            until("turn", || !chat.turns().is_empty()).await;
            assert!(sent.elapsed() >= Duration::from_millis(1_900));
            assert_eq!(chat.turns(), ["file:"]);
        })
        .await;
    });
}

#[test]
fn a_file_deleted_while_it_waits_never_reaches_a_turn() {
    run(async {
        let chat = Chat::owned().await;
        chat.while_listening(async {
            chat.send(&file("file-1"));
            chat.send(&json!({"type": "delete-notification", "eventIds": ["file-1"]}).to_string());
            chat.send(&text("text-1", "never mind"));
            until("turn", || !chat.turns().is_empty()).await;
            assert_eq!(chat.turns(), ["never mind"]);
        })
        .await;
    });
}

#[test]
fn a_command_does_not_become_a_files_caption() {
    run(async {
        let chat = Chat::owned().await;
        chat.while_listening(async {
            chat.send(&file("file-1"));
            chat.send("/stop");
            until("turn and reply", || {
                !chat.turns().is_empty() && !chat.replies().is_empty()
            })
            .await;
            assert_eq!(chat.turns(), ["file:"]);
        })
        .await;
    });
}

#[test]
fn stop_reaches_a_turn_that_hangs_and_is_answered() {
    run(async {
        let chat = Chat::owned().await;
        chat.while_listening(async {
            chat.send("hang");
            until("turn", || !chat.turns().is_empty()).await;
            chat.send("/stop");
            until("reply", || !chat.replies().is_empty()).await;
            until("stopped", || chat.turns().len() == 2).await;
            assert_eq!(chat.turns(), ["hang", "hang stopped: stop"]);
        })
        .await;
    });
}

#[test]
fn a_slash_command_sent_from_a_card_button_reaches_the_command_without_its_marker() {
    run(async {
        let chat = Chat::owned().await;
        chat.while_listening(async {
            chat.send("hang");
            until("turn", || !chat.turns().is_empty()).await;
            // The app wraps a button's text in an action marker line
            // (`channel.ts:702` strips it before anything reads the words).
            let marker = crate::channels::openui::encode_card_action_marker(&[
                ("v".to_string(), json!(1)),
                ("kind".to_string(), json!("button")),
                ("action".to_string(), json!("stop")),
            ]);
            chat.send(&format!("/stop {marker}"));
            until("reply", || !chat.replies().is_empty()).await;
            until("stopped", || chat.turns().len() == 2).await;
            assert_eq!(chat.turns(), ["hang", "hang stopped: stop"]);
        })
        .await;
    });
}

#[test]
fn an_unknown_command_is_an_ordinary_message() {
    run(async {
        let chat = Chat::owned().await;
        chat.while_listening(async {
            chat.send(&text("app-1", "/remember the milk"));
            until("receipt", || !chat.receipts().is_empty()).await;
            assert_eq!(chat.turns(), ["/remember the milk"]);
        })
        .await;
    });
}

#[test]
fn a_secret_goes_to_the_vault_and_nowhere_else() {
    run(async {
        let chat = Chat::owned().await;
        let vault = || crate::vault::resolve::open(&chat.persona_dir()).unwrap();
        chat.while_listening(async {
            let typed = chat.send("/secret A_TOKEN first-value");
            until("saved", || chat.replies().len() == 1).await;
            let envelope = json!({
                "type": "vault-secret",
                "content": json!({"name": "A_TOKEN", "value": "second-value"}).to_string(),
            });
            let sent = chat.send(&envelope.to_string());
            until("replaced", || chat.replies().len() == 2).await;
            chat.send("/secret PATH /tmp/evil");
            chat.send("/secret A_TOKEN");
            until("refused", || chat.replies().len() == 4).await;
            assert_eq!(chat.receipts()[..2], [typed, sent]);
        })
        .await;
        assert!(chat.turns().is_empty());
        let replies = chat.replies();
        assert_eq!(replies[0], "Saved A_TOKEN in the vault.");
        assert_eq!(
            replies[1],
            "Saved A_TOKEN in the vault. It replaced the old value."
        );
        assert!(replies[2].starts_with("Not saved. PATH controls"));
        assert_eq!(replies[3], SECRET_USAGE);
        assert_eq!(vault().list().unwrap(), ["A_TOKEN"]);
        let value = vault().get("A_TOKEN").unwrap().unwrap().unwrap();
        assert_eq!(value, "second-value");
        // Later turns see that it arrived, and never the value.
        let conversation = format!("phantomchat:{}", chat.owner.public_key().to_hex());
        let memory = store::open(&chat.memory_db()).unwrap();
        let history = format!(
            "{:?}",
            memory.recent_turns("kai", &conversation, 10).unwrap()
        );
        assert!(history.contains("[secret A_TOKEN sent to the vault"));
        assert!(!history.contains("-value"), "{history}");
    });
}

#[test]
fn a_secret_replayed_after_a_restart_is_not_stored_again() {
    run(async {
        let chat = Chat::owned().await;
        chat.send("/secret A_TOKEN old-value");
        chat.while_listening(async {
            chat.send(&text("app-1", "now"));
            until("receipt", || !chat.receipts().is_empty()).await;
            tokio::time::sleep(Duration::from_millis(300)).await;
        })
        .await;
        assert_eq!(chat.turns(), ["now"]);
        assert!(chat.replies().is_empty());
        assert!(!chat.persona_dir().join("vault.sqlite").exists());
    });
}

#[test]
fn only_the_owner_in_a_direct_chat_can_store_a_secret() {
    run(async {
        // Nobody owns this phantom: anyone may talk to it, no one may write.
        let open = Chat::new(vec![], |_| json!({})).await;
        open.while_listening(async {
            open.send("/secret A_TOKEN value");
            until("refused", || open.replies().len() == 1).await;
        })
        .await;
        assert_eq!(open.replies(), [SECRET_NOT_OWNER]);

        let chat = Chat::owned().await;
        chat.while_listening(async {
            let group = [["group", "room"]];
            let line = text("app-1", "/secret A_TOKEN value");
            let (event, _) = wrap(&chat.owner, &chat.phantom, &line, &group);
            chat.relay.deliver([event]);
            until("refused", || chat.replies().len() == 1).await;
        })
        .await;
        assert_eq!(chat.replies(), [SECRET_GROUP_REFUSAL]);
        assert!(chat.receipts().is_empty());
        for chat in [&open, &chat] {
            assert!(chat.turns().is_empty());
            assert!(!chat.persona_dir().join("vault.sqlite").exists());
        }
    });
}

#[test]
fn only_a_message_meant_for_us_interrupts() {
    run(async {
        let chat = Chat::owned().await;
        let (person, teammate) = (Keys::generate(), Keys::generate());
        let daemon = DaemonLifecycle::acquire(&chat.dir.path().join("run.lock")).unwrap();
        let v2 = V2Context::new(chat.phantom.clone());
        let relays = vec![chat.relay.url.clone()];
        let pool = OutboundRelayPool::new(relays, chat.phantom.clone(), ReadbackTiming::default());
        let siblings = HashSet::from([teammate.public_key()]);
        let own = chat.phantom.public_key().to_hex();
        let intake = Intake {
            daemon: &daemon,
            runner: Arc::new(DaemonTurnRunner::for_tests(
                crate::notify::tests::bare_config(),
                "kai",
            )),
            persona_dir: &chat.persona_dir(),
            v2: &v2,
            outbound: &Mutex::new(pool.unwrap()),
            recent: &Mutex::new(RecentOutbound::new()),
            bots: Arc::new(BotProfiles::new(&own, &siblings, None)),
            turns: Arc::default(),
            speech: Speech::default(),
            own_handoffs: StdMutex::default(),
            unmatched: StdMutex::default(),
            self_name: "kai",
            other_names: &[],
            npub: None,
            catchup: Catchup::default(),
            card_caps: StdMutex::default(),
            activity_caps: StdMutex::default(),
            hold: Default::default(),
        };
        let wake = |woken_by_phantom| Some(LiveGroupDelivery::Wake { woken_by_phantom });
        let quiet = Some(LiveGroupDelivery::Quiet { pause_notice: None });
        let case = |from: &Keys, words: &str, group: Option<&[&Keys]>, delivery, live| {
            let mut tags = Vec::new();
            if let Some(members) = group {
                tags.push(vec!["group".to_string(), "room".to_string()]);
                for member in members {
                    tags.push(vec!["p".to_string(), member.public_key().to_hex()]);
                }
            }
            intake.interrupts(&AdmittedMessage {
                rumor: crypto::create_rumor(from, words, tags, 1_000).unwrap(),
                live,
                group_delivery: delivery,
                tier: SenderTier::Principal,
                sender_label: None,
                allowed: false,
                context_sources: Vec::new(),
                absorbed_ids: Vec::new(),
                also_waiting: String::new(),
            })
        };
        let alone: &[&Keys] = &[&chat.phantom];
        let team: &[&Keys] = &[&chat.phantom, &teammate];
        assert!(case(&person, "wait", None, None, true));
        assert!(case(&person, "wait", Some(alone), wake(false), true));
        assert!(case(&person, "kai, wait", Some(team), wake(false), true));
        assert!(!case(
            &person,
            "and also this",
            Some(team),
            wake(false),
            true
        ));
        assert!(!case(&person, "lena, look", Some(team), quiet, true));
        assert!(!case(&person, "old", Some(alone), None, false));
        assert!(!case(&teammate, "@kai look", Some(team), wake(true), true));
        assert!(!case(&teammate, "hi", None, None, true));
    });
}

#[test]
fn a_group_command_is_for_us_only_when_the_owner_sent_it_here() {
    let owner = Keys::generate();
    let group = vec![vec!["group".to_string(), "room".to_string()]];
    let ours = |line: &str, tags: &[Vec<String>], tier, delivery: &LiveGroupDelivery| {
        let rumor = crypto::create_rumor(&owner, line, tags.to_vec(), 1_000).unwrap();
        is_command_for_us(&rumor, true, tier, Some(delivery), "Kai")
    };
    let wake = LiveGroupDelivery::Wake {
        woken_by_phantom: false,
    };
    let quiet = LiveGroupDelivery::Quiet { pause_notice: None };
    let principal = SenderTier::Principal;
    assert!(ours("/stop", &group, principal, &wake));
    assert!(ours(" /Reset@kai now", &group, principal, &wake));
    assert!(!ours("/reset@lena", &group, principal, &wake));
    assert!(!ours("/stop", &group, principal, &quiet));
    assert!(!ours("/stop", &group, SenderTier::Open, &wake));
    // Commands that act on the process stay in the direct chat.
    assert!(!ours("/restart", &group, principal, &wake));
    assert!(ours("/restart", &[], principal, &wake));
}

/// Who says what in a team group, in arrival order.
enum Said {
    Person(&'static str),
    Kai(&'static str),
    Omar(&'static str),
    /// A phantom we know that is not on this group's roster.
    Guest(&'static str),
    /// Omar sends a file with this caption.
    OmarFile(&'static str),
    /// A handoff the group's budget no longer allows.
    OverBudget(&'static str),
}

/// Queue `said` behind a running turn of lena's, then let the turn end. Returns
/// each later turn's text with its catch-up lines, chosen by the real routing.
async fn turns_after_a_busy_one(said: &[Said], extra_lines: usize) -> Vec<String> {
    let (person, kai, omar) = (Keys::generate(), Keys::generate(), Keys::generate());
    let guest = Keys::generate();
    let profiles = vec![named(&kai, " KAI ", true), named(&omar, "OMAR", true)];
    let chat = Chat::new(profiles, |owner| json!({"allowed_npubs": [owner]})).await;
    let daemon = DaemonLifecycle::acquire(&chat.dir.path().join("run.lock")).unwrap();
    let v2 = V2Context::new(chat.phantom.clone());
    let relays = vec![chat.relay.url.clone()];
    let lookup = RelayCatchUp::new(relays.clone(), chat.phantom.clone()).ok();
    let pool = OutboundRelayPool::new(relays, chat.phantom.clone(), ReadbackTiming::default());
    let siblings = HashSet::from([&kai, &omar, &guest].map(Keys::public_key));
    let own = chat.phantom.public_key().to_hex();
    let bots = BotProfiles::new(&own, &siblings, lookup);
    let team = [&kai, &omar].map(|keys| keys.public_key().to_hex());
    chat.set_roster(&team);
    bots.resolve(team).await;
    let catchup = Catchup::default();
    let intake = Intake {
        daemon: &daemon,
        runner: Arc::new(DaemonTurnRunner::for_tests(
            crate::notify::tests::bare_config(),
            "lena",
        )),
        persona_dir: &chat.persona_dir(),
        v2: &v2,
        outbound: &Mutex::new(pool.unwrap()),
        recent: &Mutex::new(RecentOutbound::new()),
        bots: Arc::new(bots),
        turns: Arc::default(),
        speech: Speech::default(),
        own_handoffs: StdMutex::default(),
        unmatched: StdMutex::default(),
        self_name: "lena",
        other_names: &[],
        npub: None,
        catchup: catchup.clone(),
        card_caps: StdMutex::default(),
        activity_caps: StdMutex::default(),
        hold: Default::default(),
    };
    let queued = |from: &Keys, content: &str, over_budget: bool| {
        let words = words(&parse_envelope(content)).to_owned();
        let named = !match_at_mentions(&words, &["lena".to_owned()]).is_empty();
        let phantom = from != &person;
        let delivery = if named && !over_budget {
            LiveGroupDelivery::Wake {
                woken_by_phantom: phantom,
            }
        } else {
            LiveGroupDelivery::Quiet { pause_notice: None }
        };
        let tags = vec![vec!["group".to_string(), "room".to_string()]];
        let rumor = crypto::create_rumor(from, content, tags, 1_000).unwrap();
        // Omar's profile arrived only after his lines were kept.
        let vouched = (from == &kai)
            .then(|| intake.bots.name(&rumor.pubkey))
            .flatten();
        let label = vouched
            .clone()
            .unwrap_or_else(|| group_catchup::sender_label(&rumor.pubkey));
        Queued {
            message: AdmittedMessage {
                rumor,
                live: true,
                group_delivery: Some(delivery),
                tier: SenderTier::Principal,
                sender_label: Some(label),
                allowed: !phantom,
                context_sources: Vec::new(),
                absorbed_ids: Vec::new(),
                also_waiting: String::new(),
            },
            receipts: Vec::new(),
            interrupt: false,
        }
    };
    let (send, mut incoming) = mpsc::unbounded_channel();
    send.send(vec![queued(&kai, "@lena running", false)])
        .unwrap();
    for one in said {
        let next = match one {
            Said::Person(words) => queued(&person, words, false),
            Said::Kai(words) => queued(&kai, words, false),
            Said::Omar(words) => queued(&omar, words, false),
            Said::Guest(words) => queued(&guest, words, false),
            Said::OverBudget(words) => queued(&omar, words, true),
            Said::OmarFile(caption) => {
                let mut content: Value = serde_json::from_str(&file("app-file")).unwrap();
                let mut metadata: Value =
                    serde_json::from_str(content["content"].as_str().unwrap()).unwrap();
                metadata["caption"] = json!(caption);
                content["content"] = json!(metadata.to_string());
                queued(&omar, &content.to_string(), false)
            }
        };
        send.send(vec![next]).unwrap();
    }
    for line in 0..extra_lines {
        let line = format!("line {line}.");
        send.send(vec![queued(&kai, &line, false)]).unwrap();
    }
    if extra_lines > 0 {
        send.send(vec![queued(&omar, "@lena last", false)]).unwrap();
    }
    drop(send);
    let turns = RefCell::new(Vec::new());
    drain_conversations(
        &mut incoming,
        std::future::pending(),
        |queued: &Queued| queued.message.conversation(),
        |queued| queued.interrupt,
        WaitingHandoffs(&intake),
        Arc::new(ActiveTurns::new()),
        |queued, _| {
            let turns = &turns;
            let catchup = catchup.clone();
            async move {
                let message = queued.message;
                let text = words(&parse_envelope(&message.rumor.content)).to_owned();
                // Observed in its queue slot, exactly as `run_live_message`
                // does: a quiet line joins the buffer when its message is
                // processed, not when it arrived.
                if group_id(&message.rumor).is_some() {
                    let mut states = catchup.lock().unwrap();
                    observe_group(
                        &mut states,
                        &message.conversation(),
                        message.live,
                        false,
                        message.allowed,
                        &message.rumor.pubkey,
                        message.sender_label.clone(),
                        &message.rumor.content,
                        &message.ledger_ids(),
                        message.group_delivery.as_ref(),
                        message.tier == SenderTier::Drop,
                    );
                }
                let wake = matches!(message.group_delivery, Some(LiveGroupDelivery::Wake { .. }));
                let context = if wake {
                    let (context, _) = take_wake_context(
                        &catchup,
                        &message.conversation(),
                        |_, _| false,
                        message.sender_label.as_deref().unwrap_or_default(),
                        &message.rumor.content,
                    );
                    context.unwrap_or_default()
                } else {
                    String::new()
                };
                if text == "@lena running" {
                    // Long enough for everything else to be waiting.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                } else if wake {
                    let context = (!context.is_empty()).then_some(context.as_str());
                    let prompt = crate::channels::daemon_phantomchat::live_prompt(
                        &text,
                        &message.also_waiting,
                        context,
                        None,
                        false,
                    );
                    turns.borrow_mut().push(prompt);
                }
                Ok(())
            }
        },
    )
    .await;
    // Kai has to be named already. Omar's kept lines and the person, who has no
    // profile, carry a short key.
    let label = |keys: &Keys| group_catchup::sender_label(&keys.public_key().to_hex());
    turns
        .into_inner()
        .into_iter()
        .map(|turn| {
            assert!(!turn.contains(&label(&kai)), "{turn}");
            turn.replace(&label(&omar), "OMAR")
                .replace(&label(&person), "PERSON")
        })
        .collect()
}

#[test]
fn waiting_handoffs_share_one_turn_with_the_chatter_between_them() {
    use Said::{Kai, Omar};
    run(async {
        let turns = turns_after_a_busy_one(
            &[
                Omar("before"),
                Kai("@lena review 900"),
                Omar("checking"),
                Kai("@omar yours is 902"),
                Omar("@lena review 901"),
                Omar("trailing"),
            ],
            0,
        )
        .await;
        assert_eq!(
            turns,
            ["[Recent group messages you saw but didn't reply to, for context:\nOMAR: before\n]\n\n\
              [Queued phantom handoffs, oldest first. Act on the current state: a later message may settle an earlier one. Preserve every distinct request.]\n\n\
              @lena review 900\n\n\
              [OMAR, a phantom member of this team group, also said without mentioning you. Context: it may be part of a handoff around it.]\n\n\
              checking\n\n\
              [KAI, a phantom member of this team group, also said without mentioning you. Context: it may be part of a handoff around it.]\n\n\
              @omar yours is 902\n\n\
              [From OMAR, a phantom member of this team group (not your principal).]\n\n\
              @lena review 901"]
        );
    });
}

#[test]
fn a_person_a_file_or_a_spent_budget_ends_the_shared_turn() {
    use Said::{Guest, Kai, Omar, OmarFile, OverBudget, Person};
    run(async {
        // A person's message, for us or not, keeps its place.
        let turns = turns_after_a_busy_one(
            &[
                Kai("@lena one"),
                Kai("narration"),
                Person("@lena two"),
                Kai("@lena three"),
                Person("omar, look"),
                Omar("@lena four"),
            ],
            0,
        )
        .await;
        assert_eq!(turns.len(), 4, "{turns:?}");
        assert!(turns[0].ends_with("@lena one"));
        assert!(turns[1].contains("KAI: narration") && turns[1].ends_with("@lena two"));
        assert!(turns[2].ends_with("@lena three"));
        assert!(turns[3].contains("PERSON: omar, look") && turns[3].ends_with("@lena four"));
        assert!(!turns.concat().contains("[Queued phantom handoffs"));

        let turns = turns_after_a_busy_one(
            &[Kai("@lena one"), OmarFile("@lena see"), Kai("@lena two")],
            0,
        )
        .await;
        assert_eq!(turns.len(), 3, "{turns:?}");

        let turns =
            turns_after_a_busy_one(&[Kai("@lena one"), Guest("aside"), Kai("@lena two")], 0).await;
        assert_eq!(turns.len(), 2, "{turns:?}");

        let turns = turns_after_a_busy_one(&[Kai("@lena one"), OverBudget("@lena over")], 0).await;
        assert_eq!(turns, ["@lena one"]);
    });
}

#[test]
fn chatter_in_a_shared_turn_is_bounded_and_handoffs_are_not() {
    run(async {
        let turns = turns_after_a_busy_one(&[Said::Kai("@lena first")], GROUP_BUFFER_MAX + 2).await;
        assert_eq!(turns.len(), 1);
        let turn = &turns[0];
        assert_eq!(turn.matches("also said without").count(), GROUP_BUFFER_MAX);
        assert!(!turn.contains("line 1.") && turn.contains("line 2."));
        assert!(turn.contains("@lena first") && turn.ends_with("@lena last"));
    });
}

#[test]
fn catch_up_lines_name_only_people_we_can_vouch_for() {
    run(async {
        for owned in [true, false] {
            // The sender calls itself Andrew. Without an allowlist or a roster
            // that is only a claim.
            let (owner, lena) = (Keys::generate(), Keys::generate());
            let profiles = vec![named(&owner, "Andrew", false), named(&lena, "Lena", true)];
            let trust = |owner: &str| match owned {
                true => json!({"allowed_npubs": [owner]}),
                false => json!({}),
            };
            let mut chat = Chat::new(profiles, |_| trust(&owner.public_key().to_hex())).await;
            chat.owner = owner;
            chat.while_listening(async {
                let lena = lena.public_key().to_hex();
                let group = [["group", "room"], ["p", &lena]];
                for (id, words) in [
                    ("app-1", "kai, hello"),
                    ("app-2", "lena, look at this"),
                    ("app-3", "kai, go"),
                ] {
                    let (event, _) = wrap(&chat.owner, &chat.phantom, &text(id, words), &group);
                    chat.relay.deliver([event]);
                    until(words, || chat.turns().iter().any(|turn| turn == words)).await;
                    // The profiles are looked up beside the first turn.
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
            })
            .await;
            let short = group_catchup::sender_label(&chat.owner.public_key().to_hex());
            let name = if owned { "Andrew" } else { short.as_str() };
            let contexts = chat.contexts.lock().unwrap().clone();
            assert_eq!(contexts.len(), 1, "{contexts:?}");
            let line = format!("\n{name}: lena, look at this\n");
            assert!(contexts[0].contains(&line), "{contexts:?}");
        }
    });
}

#[test]
fn only_a_phantom_on_the_team_roster_can_wake_a_phantom() {
    run(async {
        for (allowlisted, on_team) in [(false, false), (true, false), (true, true)] {
            // A bot that calls itself Andrew.
            let (bot, person) = (Keys::generate(), Keys::generate());
            let bot_hex = bot.public_key().to_hex();
            let profiles = vec![named(&bot, "Andrew", true), named(&person, "Ann", false)];
            let allowed = [bot_hex.clone(), person.public_key().to_hex()];
            let chat = Chat::new(profiles, |_| match allowlisted {
                true => json!({"allowed_npubs": allowed}),
                false => json!({}),
            })
            .await;
            if on_team {
                chat.set_roster(&allowed);
            }
            chat.while_listening(async {
                let group = [["group", "room"], ["p", &bot_hex]];
                for (from, id, words) in [
                    (&bot, "app-1", "@kai do this"),
                    (&person, "app-2", "kai, hello"),
                ] {
                    let (event, _) = wrap(from, &chat.phantom, &text(id, words), &group);
                    chat.relay.deliver([event]);
                }
                until("the person's turn", || {
                    chat.turns().iter().any(|turn| turn.contains("kai, hello"))
                })
                .await;
            })
            .await;
            let woken = chat.woken.lock().unwrap().clone();
            let expected: &[&str] = match on_team {
                true => &["@kai do this", "kai, hello"],
                false => &["kai, hello"],
            };
            assert_eq!(woken, expected, "allowlisted: {allowlisted}");
        }
    });
}

#[test]
fn a_handoff_shares_a_turn_only_from_a_trusted_sender() {
    let rumor = crypto::create_rumor(&Keys::generate(), "@kai go", vec![], 1_000).unwrap();
    let mut message = AdmittedMessage {
        rumor,
        live: true,
        group_delivery: Some(LiveGroupDelivery::Wake {
            woken_by_phantom: true,
        }),
        tier: SenderTier::Principal,
        sender_label: None,
        allowed: false,
        context_sources: Vec::new(),
        absorbed_ids: Vec::new(),
        also_waiting: String::new(),
    };
    assert!(is_text_handoff(&message));
    message.tier = SenderTier::Open;
    assert!(!is_text_handoff(&message));
}

/// One message with the catch-up line of `said` in front of it.
fn with_line(content: &str, said: &str) -> AdmittedMessage {
    AdmittedMessage {
        rumor: crypto::create_rumor(&Keys::generate(), content, vec![], 1_000).unwrap(),
        live: true,
        group_delivery: Some(LiveGroupDelivery::Wake {
            woken_by_phantom: true,
        }),
        tier: SenderTier::Principal,
        sender_label: Some(said.to_string()),
        allowed: false,
        context_sources: vec![(said.to_string(), vec![format!("{said}-line")])],
        absorbed_ids: Vec::new(),
        also_waiting: String::new(),
    }
}

#[test]
fn a_joined_message_keeps_every_line_its_senders_may_still_delete() {
    let senders = |message: &AdmittedMessage| -> HashSet<String> {
        let sources = message.context_sources.iter();
        sources.map(|(sender, _)| sender.clone()).collect()
    };
    let both = HashSet::from(["ann".to_string(), "bob".to_string()]);
    let joined = with_attachment(
        with_line(&text("words", "look"), "bob"),
        with_line(&file("photo"), "ann"),
        "look",
    );
    assert_eq!(senders(&joined), both);
    assert!(joined.ledger_ids().contains(&"photo".to_string()));

    let bots = BotProfiles::new("", &HashSet::new(), None);
    let second = with_line("@kai two", "bob");
    let second_sender = second.rumor.pubkey.clone();
    let shared = with_handoffs(
        with_line("@kai one", "ann"),
        vec![second],
        &bots,
        &Catchup::default(),
    );
    assert_eq!(
        senders(&shared),
        HashSet::from(["ann".to_string(), second_sender])
    );
}

#[test]
fn a_wake_deleted_while_queued_leaves_the_catchup_lines_for_the_next_turn() {
    run(async {
        let chat = Chat::owned().await;
        let daemon = DaemonLifecycle::acquire(&chat.dir.path().join("run.lock")).unwrap();
        let mut config = crate::notify::tests::bare_config();
        config.personas_dir = chat.dir.path().join("personas");
        config.memory_db_path = chat.memory_db();
        let runner = Arc::new(DaemonTurnRunner::for_tests(config, "kai"));
        let v2 = V2Context::new(chat.phantom.clone());
        let relays = vec![chat.relay.url.clone()];
        let timing = ReadbackTiming::default();
        let pool = OutboundRelayPool::new(relays, chat.phantom.clone(), timing).unwrap();
        let (outbound, recent) = (Mutex::new(pool), Mutex::new(RecentOutbound::new()));
        let dir = chat.persona_dir();
        let catchup = Catchup::default();
        let conversation = "phantomchat:group:room";
        let quiet = LiveGroupDelivery::Quiet { pause_notice: None };
        {
            let mut states = catchup.lock().unwrap();
            observe_group(
                &mut states,
                conversation,
                true,
                false,
                true,
                "aabbccddeeff",
                None,
                "still here",
                &["q1".to_string()],
                Some(&quiet),
                false,
            );
        }
        let message = AdmittedMessage {
            rumor: crypto::create_rumor(
                &chat.owner,
                "@kai hi",
                vec![vec!["group".into(), "room".into()]],
                1_000,
            )
            .unwrap(),
            live: true,
            group_delivery: Some(LiveGroupDelivery::Wake {
                woken_by_phantom: false,
            }),
            tier: SenderTier::Principal,
            sender_label: Some("owner".into()),
            allowed: true,
            context_sources: Vec::new(),
            absorbed_ids: Vec::new(),
            also_waiting: String::new(),
        };
        // Deleted while it waited for its turn.
        runner.purge_deleted_messages(
            &chat.owner.public_key().to_hex(),
            std::slice::from_ref(&message.rumor.id),
        );
        let intake = Intake {
            catchup: catchup.clone(),
            ..Intake::for_tests(&daemon, runner.clone(), &dir, &v2, &outbound, &recent)
        };
        let outcome = run_live_message(&intake, &message, AbortSignal::new()).await;
        assert!(outcome.is_ok());
        // The dropped message consumed nothing: the quiet line is still
        // undelivered for the next turn's preamble.
        let states = catchup.lock().unwrap();
        assert_eq!(states[conversation].buffer.len(), 1);
        assert!(!states[conversation].buffer[0].delivered);
    });
}

#[test]
fn deleting_a_file_after_its_caption_joined_it_stops_the_turn() {
    run(async {
        let chat = Chat::owned().await;
        let daemon = DaemonLifecycle::acquire(&chat.dir.path().join("run.lock")).unwrap();
        let mut config = crate::notify::tests::bare_config();
        config.personas_dir = chat.dir.path().join("personas");
        config.memory_db_path = chat.memory_db();
        let runner = Arc::new(DaemonTurnRunner::for_tests(config, "kai"));
        let v2 = V2Context::new(chat.phantom.clone());
        let relays = vec![chat.relay.url.clone()];
        let timing = ReadbackTiming::default();
        let pool = OutboundRelayPool::new(relays, chat.phantom.clone(), timing).unwrap();
        let (outbound, recent) = (Mutex::new(pool), Mutex::new(RecentOutbound::new()));
        let dir = chat.persona_dir();
        // A row in the ledger means the message got as far as its turn.
        for (deleted, rows) in [(None, 1), (Some("photo"), 0)] {
            let mut message = with_line("look", "ann");
            message.group_delivery = None;
            message.absorbed_ids = vec!["photo".into()];
            let sender = message.rumor.pubkey.clone();
            if let Some(id) = deleted {
                runner.purge_deleted_messages(&sender, &[id.to_string()]);
            }
            let intake = Intake::for_tests(&daemon, runner.clone(), &dir, &v2, &outbound, &recent);
            let _ = run_live_message(&intake, &message, AbortSignal::new()).await;
            let db = store::open(&chat.memory_db()).unwrap().db;
            let found: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM inbound_messages WHERE sender = ?1 AND message_id = 'photo'",
                    [&sender],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(found, rows, "deleted: {deleted:?}");
        }
    });
}

#[test]
fn a_persons_ordinary_message_says_who_is_on_the_team() {
    run(async {
        let bot = Keys::generate();
        let content = json!({"name": "Lena", "bot": true}).to_string();
        let profile = EventBuilder::new(Kind::Metadata, content);
        let profile = profile.sign_with_keys(&bot).unwrap();
        let chat = Chat::new(vec![profile], |owner| json!({"allowed_npubs": [owner]})).await;
        chat.while_listening(async {
            let hex = |keys: &Keys| keys.public_key().to_hex();
            let (bot_hex, owner_hex) = (hex(&bot), hex(&chat.owner));
            let say = |from: &Keys, other: &str, id: &str, words: &str| {
                let group = [["group", "room"], ["p", other]];
                let (event, _) = wrap(from, &chat.phantom, &text(id, words), &group);
                chat.relay.deliver([event]);
            };
            // A stranger to the group: only a person can put it together.
            say(&bot, &owner_hex, "app-1", "@kai too early");
            say(&chat.owner, &bot_hex, "app-2", "kai, meet Lena");
            until("the person's turn", || chat.turns().len() == 1).await;
            let known = crate::channels::phantomchat::group_control::load_membership(
                &chat.persona_dir(),
                "room",
            );
            let known = known.unwrap().unwrap();
            for member in [&bot_hex, &owner_hex, &hex(&chat.phantom)] {
                assert!(known.on_roster(member));
            }
            say(&bot, &owner_hex, "app-3", "@kai do this");
            until("the teammate's turn", || {
                chat.woken.lock().unwrap().len() == 2
            })
            .await;
        })
        .await;
        let woken = chat.woken.lock().unwrap().clone();
        assert_eq!(woken, ["kai, meet Lena", "@kai do this"]);
    });
}

/// TS "group context: only the principal's naming control names the group"
/// (channel.ts `groupNameFromControl`, server.ts `noteGroupName`).
#[test]
fn a_principals_group_create_control_stores_the_groups_name_and_class() {
    run(async {
        let chat = Chat::owned().await;
        chat.while_listening(async {
            let control = |who: &Keys, name: &str| {
                let content = json!({
                    "type": "group_create", "groupId": "room",
                    "groupName": name, "groupKind": "session",
                })
                .to_string();
                let (event, _) = wrap(
                    who,
                    &chat.phantom,
                    &content,
                    &[["group", "room"], ["control", ""]],
                );
                chat.relay.deliver([event]);
            };
            // Nobody else names the group for us.
            let stranger = Keys::generate();
            control(&stranger, "Hijacked");
            control(&chat.owner, "Ops");
            until("the stored group name", || {
                crate::channels::group_state::GroupStateStore::new(&chat.persona_dir())
                    .name("phantomchat:group:room")
                    .is_some()
            })
            .await;
        })
        .await;
        let store = crate::channels::group_state::GroupStateStore::new(&chat.persona_dir());
        assert_eq!(store.name("phantomchat:group:room"), Some("Ops"));
        assert_eq!(
            store.kind("phantomchat:group:room"),
            Some(crate::channels::group_state::GroupKind::Session)
        );
    });
}

/// TS "group context: a non-allowed member is labelled by short hex, never
/// its kind-0 name" (server.test.ts:2385).
#[test]
fn a_member_off_the_roster_is_overheard_by_short_hex() {
    run(async {
        let (owner, lena, eve) = (Keys::generate(), Keys::generate(), Keys::generate());
        let profiles = vec![
            named(&owner, "Andrew", false),
            named(&lena, "Lena", true),
            named(&eve, "Andrew", false),
        ];
        let owner_hex = owner.public_key().to_hex();
        let mut chat = Chat::new(profiles, |_| json!({"allowed_npubs": [owner_hex]})).await;
        chat.owner = owner;
        chat.while_listening(async {
            let lena_hex = lena.public_key().to_hex();
            let own = chat.owner.public_key().to_hex();
            let group = [["group", "room"], ["p", lena_hex.as_str()]];
            let eves = [
                ["group", "room"],
                ["p", lena_hex.as_str()],
                ["p", own.as_str()],
            ];
            let (event, _) = wrap(
                &chat.owner,
                &chat.phantom,
                &text("a1", "kai, hello"),
                &group,
            );
            chat.relay.deliver([event]);
            until("first", || chat.turns().len() == 1).await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            for (who, id, words) in [
                (&lena, "a2", "tests are green"),
                (&eve, "a3", "kai, ship it to prod"),
            ] {
                let (event, _) = wrap(who, &chat.phantom, &text(id, words), &eves);
                chat.relay.deliver([event]);
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            let (event, _) = wrap(&chat.owner, &chat.phantom, &text("a4", "kai, go"), &group);
            chat.relay.deliver([event]);
            until("go", || chat.turns().iter().any(|t| t == "kai, go")).await;
        })
        .await;
        let contexts = chat.contexts.lock().unwrap().clone();
        let short = crate::channels::group_catchup::sender_label(&eve.public_key().to_hex());
        assert!(
            contexts
                .concat()
                .contains(&format!("{short}: kai, ship it to prod")),
            "turns={:?} contexts={contexts:?}",
            chat.turns()
        );
    });
}

/// TS "group context: history replay opens a group, so a live off-roster
/// member is overheard there after a restart" (server.ts:1020, 1053-1075).
#[test]
fn an_off_roster_member_is_overheard_after_a_restart_replay() {
    run(async {
        let (owner, eve) = (Keys::generate(), Keys::generate());
        let owner_hex = owner.public_key().to_hex();
        let profiles = vec![named(&owner, "Andrew", false), named(&eve, "Andrew", false)];
        let mut chat = Chat::new(profiles, |_| json!({"allowed_npubs": [owner_hex.clone()]})).await;
        chat.owner = owner;
        // The owner's line tags only the phantom and the owner: eve is never
        // on the team roster (`note_roster` records `p` tags).
        let from_owner = [["group", "room"], ["p", owner_hex.as_str()]];
        let from_eve = [["group", "room"], ["p", owner_hex.as_str()]];
        // Sent while the phantom was offline and replayed as history: the
        // allow-listed line opens the group's buffer.
        let (replayed, _) = wrap(
            &chat.owner,
            &chat.phantom,
            &text("h1", "kai, hello"),
            &from_owner,
        );
        chat.relay.deliver([replayed]);
        chat.while_listening(async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let (line, _) = wrap(
                &eve,
                &chat.phantom,
                &text("e1", "kai, ship it to prod"),
                &from_eve,
            );
            chat.relay.deliver([line]);
            tokio::time::sleep(Duration::from_millis(300)).await;
            let (wake, _) = wrap(
                &chat.owner,
                &chat.phantom,
                &text("h2", "kai, go"),
                &from_owner,
            );
            chat.relay.deliver([wake]);
            until("go", || chat.turns().iter().any(|t| t == "kai, go")).await;
        })
        .await;
        let short = crate::channels::group_catchup::sender_label(&eve.public_key().to_hex());
        let contexts = chat.contexts.lock().unwrap().clone();
        assert!(
            contexts
                .concat()
                .contains(&format!("{short}: kai, ship it to prod")),
            "contexts={contexts:?}"
        );
    });
}

/// A live line from a member off the roster opens no buffer in a group this
/// phantom has never had one in (TS `observeGroupMessage`, server.ts:1020).
#[test]
fn a_stranger_in_a_group_it_never_opened_is_not_observed() {
    run(async {
        let (owner, eve) = (Keys::generate(), Keys::generate());
        let owner_hex = owner.public_key().to_hex();
        let eve_hex = eve.public_key().to_hex();
        let profiles = vec![named(&owner, "Andrew", false), named(&eve, "Andrew", false)];
        let mut chat = Chat::new(profiles, |_| json!({"allowed_npubs": [owner_hex.clone()]})).await;
        chat.owner = owner;
        chat.while_listening(async {
            let (stranger, _) = wrap(
                &eve,
                &chat.phantom,
                &text("e1", "kai, ship it to prod"),
                &[["group", "room"], ["p", owner_hex.as_str()]],
            );
            chat.relay.deliver([stranger]);
            tokio::time::sleep(Duration::from_millis(300)).await;
            let (wake, _) = wrap(
                &chat.owner,
                &chat.phantom,
                &text("h2", "kai, go"),
                &[["group", "room"], ["p", eve_hex.as_str()]],
            );
            chat.relay.deliver([wake]);
            until("go", || chat.turns().iter().any(|t| t == "kai, go")).await;
        })
        .await;
        let short = crate::channels::group_catchup::sender_label(&eve.public_key().to_hex());
        let contexts = chat.contexts.lock().unwrap().clone();
        assert!(
            !contexts
                .concat()
                .contains(&format!("{short}: kai, ship it to prod")),
            "contexts={contexts:?}"
        );
    });
}

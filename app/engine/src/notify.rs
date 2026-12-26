//! `phantombot notify` (src/cli/notify.ts, R7): the agent's out-of-band line
//! to its owners. Behind `PHANTOMYARD_CONTRACT_ROUTE=notify` until R9.
//!
//! ROUTING: notify BROADCASTS to EVERY authorized recipient on EVERY configured
//! channel for the persona — every Telegram `allowedUserIds` entry of the
//! persona-bound bot, the effective bot and the HOST bot, plus every
//! phantomchat `allowed_npubs` owner. Recipients are deduped per (token,
//! chatId) and per recipient hex. Each send is independent: one failing
//! recipient is logged and swallowed, never aborting the others.
//!
//! `--message` → text on both channels; `--voice` → TTS voice note on Telegram
//! only (Nostr DMs are text-only, so phantomchat gets the text instead).
//!
//! Every delivered notification is persisted as an assistant turn under the
//! recipient's conversation key (#381: the single writer). The summary line is
//! the ground truth the security broker parses ([`format_notify_summary`] /
//! `sandbox::session::notify_summary_delivered`).
//!
//! TS's `exitAfterFlush` hard-exit is not needed here: every runtime this
//! command builds is dropped before `run` returns, so nothing keeps the
//! process alive after the summary is written.

use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::path::PathBuf;

use serde_json::{json, Value};

use crate::audio::{self, AudioHttp, AudioSupport, SecretLookup, SynthesizedAudio};
use crate::cli::{self, ArgDef, ArgKind, CommandDef, Parent, Parsed};
use crate::config::Config;
use crate::lifecycle_broadcast::PhantomchatOneShotSend;
use crate::log::{self, Level};
use crate::memory::api::{AppendTurn, Role, TurnOrigin, TurnStore};
use crate::telegram_send::{HttpTelegramSender, TelegramHttp};
use crate::version;

/// `formatNotifySummary(persona, channels, counts)`.
pub fn format_notify_summary(
    persona: &str,
    channels: &[&str],
    telegram_text: u64,
    telegram_voice: u64,
    phantomchat_text: u64,
) -> String {
    format!(
        "notify: persona={persona} channels=[{}] telegram(text={telegram_text} voice={telegram_voice}) phantomchat(text={phantomchat_text})\n",
        channels.join(", ")
    )
}

/// One Telegram bot as notify sends through it.
pub trait NotifyTelegram {
    fn send_message(&self, chat_id: &str, text: &str) -> Result<(), String>;
    fn send_voice(&self, chat_id: &str, audio: &[u8], mime: &str) -> Result<(), String>;
}

impl NotifyTelegram for HttpTelegramSender<'_> {
    fn send_message(&self, chat_id: &str, text: &str) -> Result<(), String> {
        HttpTelegramSender::send_message(self, chat_id, text)
    }
    fn send_voice(&self, chat_id: &str, audio: &[u8], mime: &str) -> Result<(), String> {
        HttpTelegramSender::send_voice(self, chat_id, audio, mime)
    }
}

/// `store.appendTurn` as notify calls it.
pub type AppendTurnFn<'a> = dyn Fn(&AppendTurn) -> Result<(), String> + 'a;

/// The injection points `runNotify`'s tests use. `None` = production.
#[derive(Default)]
pub struct RunNotifyInput<'a> {
    pub message: Option<String>,
    pub voice: Option<String>,
    pub persona: Option<String>,
    /// Test injection: the effective config (also used as the host layer).
    pub config: Option<&'a Config>,
    /// Test injection: one transport reused for every bot.
    pub transport: Option<&'a dyn NotifyTelegram>,
    /// Test injection: the phantomchat one-shot sender.
    pub phantomchat_send: Option<&'a dyn PhantomchatOneShotSend>,
    /// Test injection: the turn writer (`store.appendTurn`); the default
    /// opens `config.memoryDbPath` lazily on the first delivered send.
    pub memory: Option<&'a AppendTurnFn<'a>>,
    /// Test injection: TTS HTTP and the vault lookup.
    pub audio_http: Option<&'a dyn AudioHttp>,
    pub secret: Option<SecretLookup<'a>>,
    /// Test injection: the environment the sandbox-session check reads.
    pub env: Option<BTreeMap<String, String>>,
}

struct TgAccount {
    token: String,
    allowed_user_ids: Vec<String>,
}

fn parse_tg_account(v: Option<&Value>) -> Option<TgAccount> {
    let v = v.filter(|v| v.is_object())?;
    let token = v.get("token").and_then(Value::as_str)?.to_string();
    let allowed_user_ids = v
        .get("allowedUserIds")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|id| crate::js::to_string(Some(id))).collect())
        .unwrap_or_default();
    Some(TgAccount {
        token,
        allowed_user_ids,
    })
}

struct PcTarget {
    secret_key: Vec<u8>,
    relays: Vec<String>,
    recipient_hexes: Vec<String>,
}

fn persona_dir(config: &Config, persona: &str) -> PathBuf {
    config.personas_dir.join(persona)
}

/// `loadPhantomchatPersonaConfig(agentDir)` as far as notify reads it.
fn load_pc_target(config: &Config, persona: &str) -> Result<Option<PcTarget>, String> {
    let dir = persona_dir(config, persona);
    let channel = match crate::channels::phantomchat::read_channel_config(&dir) {
        Ok(Some(c)) => c,
        Ok(None) => return Ok(None),
        Err(e) => return Err(format!("{e:?}")),
    };
    let Some(keys) = crate::channels::phantomchat::channel_keys(&dir, &channel) else {
        return Ok(None);
    };
    let npubs: Vec<String> = channel
        .get("allowed_npubs")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let mut seen = HashSet::new();
    let recipient_hexes: Vec<String> = crate::persona::decode_allowed_npubs(&npubs)
        .into_iter()
        .filter(|h| seen.insert(h.clone()))
        .collect();
    if recipient_hexes.is_empty() {
        return Ok(None);
    }
    Ok(Some(PcTarget {
        secret_key: keys.secret_key().to_secret_bytes().to_vec(),
        relays: crate::channels::phantomchat::channel_relays(&channel),
        recipient_hexes,
    }))
}

fn describe_audio_failure(s: &AudioSupport) -> String {
    match s {
        AudioSupport::ProviderNone { .. } => "no TTS provider configured".into(),
        AudioSupport::ProviderNoStt { provider } => {
            format!("{provider} has no STT (shouldn't happen on tts path)")
        }
        AudioSupport::ProviderRemoved { .. } => {
            "Azure Edge TTS was removed; run `phantombot voice` to migrate".into()
        }
        AudioSupport::KeyMissing { provider, env_var } => {
            format!("key missing for {provider} (vault key {env_var})")
        }
        AudioSupport::Ok => String::new(),
    }
}

fn warn(msg: &str, fields: &[(&str, Value)]) {
    log::emit(Level::Warn, msg, fields);
}

fn non_empty(s: &Option<String>) -> Option<&str> {
    s.as_deref().filter(|s| !s.is_empty())
}

/// `runNotify(input)`.
pub fn run_notify(input: RunNotifyInput<'_>, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    if non_empty(&input.message).is_none() && non_empty(&input.voice).is_none() {
        let _ = err.write_all("nothing to notify — pass --message and/or --voice.\n".as_bytes());
        return 2;
    }
    if input.config.is_none() {
        // Sandboxed turn: the session's notify is text-only.
        let env = input
            .env
            .clone()
            .unwrap_or_else(|| std::env::vars().collect());
        let text = input.message.clone().or_else(|| input.voice.clone());
        let op = json!({ "kind": "notify", "message": text });
        if let Some(code) =
            crate::sandbox::sandbox_cli::forward_to_sandbox_session(&op, out, err, &env)
        {
            return code;
        }
    }

    // Target persona first, THEN its effective config (phantombot#439); the
    // HOST layer is kept for its default bot, which a non-default persona's
    // layer deliberately does not carry.
    let loaded: Option<(Config, Config)>;
    let (config, host, persona): (&Config, &Config, String) = match input.config {
        Some(c) => (
            c,
            c,
            crate::ask::resolve_persona(input.persona.as_deref(), c),
        ),
        None => {
            let host = match crate::config::load(None) {
                Ok(c) => c,
                Err(e) => {
                    let _ = writeln!(err, "phantombot notify: {e}");
                    return 1;
                }
            };
            let persona = crate::ask::resolve_persona(input.persona.as_deref(), &host);
            let host_layer = host
                .persona_layer
                .clone()
                .unwrap_or_else(|| host.default_persona.clone());
            let config = if persona == host_layer {
                host.clone()
            } else {
                match crate::config::load(Some(&persona)) {
                    Ok(layered) => crate::config::with_host_harness_bins(layered, &host),
                    Err(e) => {
                        let _ = writeln!(err, "phantombot notify: {e}");
                        return 1;
                    }
                }
            };
            loaded = Some((config, host));
            let (c, h) = loaded.as_ref().expect("loaded above");
            (c, h, persona)
        }
    };

    // ── Telegram: persona bot, effective bot, host bot; dedupe (token, chat).
    let mut accounts: Vec<TgAccount> = Vec::new();
    accounts.extend(parse_tg_account(
        config
            .channels
            .get("telegramPersonas")
            .and_then(|m| m.get(&persona)),
    ));
    accounts.extend(parse_tg_account(config.channels.get("telegram")));
    accounts.extend(parse_tg_account(host.channels.get("telegram")));
    let mut tg_targets: Vec<(String, Vec<String>)> = Vec::new();
    {
        let mut seen = HashSet::new();
        for account in accounts {
            if account.allowed_user_ids.is_empty() {
                continue;
            }
            let chat_ids: Vec<String> = account
                .allowed_user_ids
                .into_iter()
                .filter(|id| seen.insert(format!("{}:{id}", account.token)))
                .collect();
            if !chat_ids.is_empty() {
                tg_targets.push((account.token, chat_ids));
            }
        }
    }

    // ── Phantomchat: the persona's own phantomchat.json.
    let pc_target = match load_pc_target(config, &persona) {
        Ok(t) => t,
        Err(e) => {
            warn(
                "notify: failed to load phantomchat config",
                &[("persona", json!(persona)), ("error", json!(e))],
            );
            None
        }
    };

    if tg_targets.is_empty() && pc_target.is_none() {
        let _ = writeln!(
            err,
            "no notify channel configured for persona '{persona}' — set up Telegram (`phantombot telegram`) and/or phantomchat (`phantombot phantomchat`) with at least one allowed owner first."
        );
        return 2;
    }

    // ── Persistence: lazily opened, best-effort, never changes the exit code.
    let mut owned_store: Option<crate::memory::store::SqliteMemoryStore> = None;
    let mut persist = |conversation: String, text: &str| {
        let turn = AppendTurn {
            persona: persona.clone(),
            conversation: conversation.clone(),
            role: Role::Assistant,
            text: format!("[notification] {text}"),
            source: None,
            // Machine-produced: the persona speaking unprompted.
            origin: Some(TurnOrigin::Notification),
            embeddable: None,
        };
        let result = match input.memory {
            Some(append) => append(&turn),
            None => {
                if owned_store.is_none() {
                    match crate::memory::store::open(&config.memory_db_path) {
                        Ok(s) => owned_store = Some(s),
                        Err(e) => {
                            warn(
                                "notify: failed to persist notification turn",
                                &[
                                    ("conversation", json!(conversation)),
                                    ("error", json!(e.to_string())),
                                ],
                            );
                            return;
                        }
                    }
                }
                owned_store
                    .as_ref()
                    .expect("opened above")
                    .append_turn(&turn)
                    .map_err(|e| e.to_string())
            }
        };
        if let Err(e) = result {
            warn(
                "notify: failed to persist notification turn",
                &[("conversation", json!(conversation)), ("error", json!(e))],
            );
        }
    };

    let secret: SecretLookup<'_> = input.secret.unwrap_or(&audio::persona_secret);
    let real_http = crate::telegram_send::ReqwestTelegramHttp;
    let real_audio = audio::ReqwestAudioHttp;
    let message = non_empty(&input.message).map(str::to_string);
    let voice = non_empty(&input.voice).map(str::to_string);

    let mut text_sent = 0u64;
    let mut voice_sent = 0u64;
    let mut pc_sent = 0u64;

    if !tg_targets.is_empty() {
        // Synthesize ONCE, before any text send, so a provider misconfig fails
        // before we half-notify.
        let mut voice_audio: Option<SynthesizedAudio> = None;
        if let Some(v) = &voice {
            let support = audio::tts_support(config, secret);
            if !support.is_ok() {
                if message.is_none() {
                    let _ = writeln!(
                        err,
                        "voice notification not possible: {}",
                        describe_audio_failure(&support)
                    );
                } else {
                    let _ = writeln!(
                        err,
                        "voice synthesis unavailable ({}); sending text only.",
                        describe_audio_failure(&support)
                    );
                }
            } else {
                match audio::synthesize(config, v, input.audio_http.unwrap_or(&real_audio), secret)
                {
                    Ok(a) => voice_audio = Some(a),
                    Err(e) => {
                        let _ = writeln!(err, "voice synthesis failed ({e}); sending text only.");
                    }
                }
            }
        }

        for (token, chat_ids) in &tg_targets {
            let http_sender;
            let transport: &dyn NotifyTelegram = match input.transport {
                Some(t) => t,
                None => {
                    http_sender = HttpTelegramSender {
                        token: token.clone(),
                        http: &real_http as &dyn TelegramHttp,
                    };
                    &http_sender
                }
            };
            for chat_id in chat_ids {
                let result = (|| -> Result<(), String> {
                    if let Some(m) = &message {
                        transport.send_message(chat_id, m)?;
                        text_sent += 1;
                        persist(format!("telegram:{chat_id}"), m);
                    }
                    if let Some(a) = &voice_audio {
                        transport.send_voice(chat_id, &a.data, &a.mime)?;
                        voice_sent += 1;
                        // Voice-only: persist what the user actually heard.
                        if message.is_none() {
                            if let Some(v) = &voice {
                                persist(format!("telegram:{chat_id}"), v);
                            }
                        }
                    }
                    Ok(())
                })();
                if let Err(e) = result {
                    warn(
                        "notify: telegram send failed",
                        &[("chatId", json!(chat_id)), ("error", json!(e))],
                    );
                }
            }
        }
    }

    if let Some(pc) = &pc_target {
        // `input.message ?? input.voice`, then `if (text)`.
        let text = match &input.message {
            Some(m) => Some(m.clone()),
            None => input.voice.clone(),
        }
        .filter(|t| !t.is_empty());
        if let Some(text) = text {
            let real_pc = crate::channels::phantomchat::one_shot::RelayOneShotSend;
            let send: &dyn PhantomchatOneShotSend = input.phantomchat_send.unwrap_or(&real_pc);
            for hex in &pc.recipient_hexes {
                match send.send(&pc.secret_key, &pc.relays, hex, &text) {
                    Ok(()) => {
                        pc_sent += 1;
                        persist(format!("phantomchat:{hex}"), &text);
                    }
                    Err(e) => warn(
                        "notify: phantomchat send failed",
                        &[
                            (
                                "recipient",
                                json!(format!("{}…", crate::audio::utf16_prefix(hex, 12))),
                            ),
                            ("error", json!(e)),
                        ],
                    ),
                }
            }
        }
    }
    drop(persist);
    drop(owned_store);

    let mut channels: Vec<&str> = Vec::new();
    if !tg_targets.is_empty() {
        channels.push("telegram");
    }
    if pc_target.is_some() {
        channels.push("phantomchat");
    }
    let _ = out.write_all(
        format_notify_summary(&persona, &channels, text_sent, voice_sent, pc_sent).as_bytes(),
    );
    let _ = out.flush();
    // Exit 0 when anything landed anywhere; 1 when nothing could be delivered.
    if text_sent + voice_sent + pc_sent > 0 {
        0
    } else {
        1
    }
}

fn run_handler(a: &Parsed) -> i32 {
    let input = RunNotifyInput {
        message: a.text("message"),
        voice: a.text("voice"),
        persona: a.text("persona"),
        ..RunNotifyInput::default()
    };
    let stdout = std::io::stdout();
    let stderr = std::io::stderr();
    run_notify(input, &mut stdout.lock(), &mut stderr.lock())
}

const NOTIFY_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "message",
        kind: ArgKind::String,
        required: false,
        description: "Text to send via sendMessage.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "voice",
        kind: ArgKind::String,
        required: false,
        description: "Text to synthesize via the configured TTS provider and send as a voice note.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "persona",
        kind: ArgKind::String,
        required: false,
        description: "Which persona's channels to notify (its Telegram bot + phantomchat identity). Default: PHANTOMBOT_PERSONA env, then the default persona. Broadcasts to every authorized owner of each configured channel.",
        default: None,
        alias: None,
    },
];

pub(crate) const NOTIFY: CommandDef = CommandDef {
    name: "notify",
    description: "Send a message to every authorised owner on every configured channel.",
    args: NOTIFY_ARGS,
    subcommands: &[],
    run: Some(run_handler),
};

/// `notify` (the command name, then its arguments). Always answered natively.
pub fn run(args: &[String]) -> Option<i32> {
    Some(cli::run_command(
        &NOTIFY,
        args,
        Some(Parent {
            name: "phantombot",
            version: Some(version::VERSION),
        }),
    ))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::path::PathBuf;

    pub(crate) fn bare_config() -> Config {
        Config {
            default_persona: "omar".into(),
            autostart_personas: None,
            autostart_modes: None,
            persona_layer: None,
            harness_idle_timeout_ms: 1,
            harness_hard_timeout_ms: 1,
            harness_soft_timeout_ms: None,
            harness_nudge_cap: None,
            harness_tool_timeout_ms: None,
            harness_thinking_timeout_ms: None,
            harness_startup_timeout_ms: 1,
            personas_dir: PathBuf::from("/nonexistent-notify-personas"),
            memory_db_path: PathBuf::from("/nonexistent-notify/m.sqlite"),
            config_path: PathBuf::from("/c.toml"),
            harnesses: crate::config::Harnesses {
                chain: Vec::new(),
                personas: None,
                own_bins: None,
                instances: None,
                claude: crate::config::ClaudeHarness {
                    bin: "/host/claude".into(),
                    model: "a".into(),
                    fallback_model: "b".into(),
                },
                pi: crate::config::PiHarness::default(),
                codex: None,
            },
            channels: Value::Null,
            telegram_streaming: None,
            prompt_cache: None,
            tick: None,
            chattiness: None,
            update_channel: None,
            vault_agent_env: None,
            embeddings: Value::Null,
            retrieval: None,
            durable_facts: None,
            voice: Value::Null,
            jev: None,
            p2p: None,
        }
    }

    #[derive(Default)]
    struct FakeTg {
        calls: RefCell<Vec<String>>,
        fail_for: Option<&'static str>,
    }

    impl NotifyTelegram for FakeTg {
        fn send_message(&self, chat_id: &str, text: &str) -> Result<(), String> {
            if self.fail_for == Some(chat_id) {
                return Err("blocked".into());
            }
            self.calls
                .borrow_mut()
                .push(format!("text {chat_id} {text}"));
            Ok(())
        }
        fn send_voice(&self, chat_id: &str, audio: &[u8], mime: &str) -> Result<(), String> {
            self.calls.borrow_mut().push(format!(
                "voice {chat_id} {} {mime}",
                String::from_utf8_lossy(audio)
            ));
            Ok(())
        }
    }

    #[derive(Default)]
    struct FakePc {
        calls: std::sync::Mutex<Vec<String>>,
        fail: bool,
    }

    impl PhantomchatOneShotSend for FakePc {
        fn send(&self, _sk: &[u8], relays: &[String], hex: &str, text: &str) -> Result<(), String> {
            if self.fail {
                return Err("relay down".into());
            }
            self.calls
                .lock()
                .unwrap()
                .push(format!("{hex} {text} {}", relays.join(",")));
            Ok(())
        }
    }

    #[derive(Default)]
    struct FakeStore {
        turns: RefCell<Vec<(String, String)>>,
    }

    impl FakeStore {
        fn append(&self, t: &AppendTurn) -> Result<(), String> {
            assert_eq!(t.role, Role::Assistant);
            assert_eq!(t.origin, Some(TurnOrigin::Notification));
            self.turns
                .borrow_mut()
                .push((t.conversation.clone(), t.text.clone()));
            Ok(())
        }
    }

    fn tg_config(channels: Value) -> Config {
        let mut c = bare_config();
        c.channels = channels;
        c
    }

    fn account(token: &str, ids: &[i64]) -> Value {
        json!({ "token": token, "allowedUserIds": ids })
    }

    struct Run {
        code: i32,
        out: String,
        err: String,
    }

    fn run(input: RunNotifyInput<'_>) -> Run {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_notify(input, &mut out, &mut err);
        Run {
            code,
            out: String::from_utf8(out).unwrap(),
            err: String::from_utf8(err).unwrap(),
        }
    }

    #[test]
    fn notify_has_the_three_flags() {
        assert_eq!(NOTIFY.name, "notify");
        assert_eq!(NOTIFY.args.len(), 3);
        assert!(NOTIFY_ARGS
            .iter()
            .all(|a| !a.required && a.kind == ArgKind::String));
    }

    #[test]
    fn nothing_to_notify_is_a_usage_error() {
        let c = bare_config();
        let r = run(RunNotifyInput {
            config: Some(&c),
            message: Some(String::new()),
            ..Default::default()
        });
        assert_eq!(r.code, 2);
        assert_eq!(
            r.err,
            "nothing to notify — pass --message and/or --voice.\n"
        );
    }

    #[test]
    fn no_channel_is_exit_2_with_the_ts_message() {
        let c = bare_config();
        let r = run(RunNotifyInput {
            config: Some(&c),
            persona: Some("kai".into()),
            message: Some("hi".into()),
            ..Default::default()
        });
        assert_eq!(r.code, 2);
        assert!(r
            .err
            .starts_with("no notify channel configured for persona 'kai'"));
        assert_eq!(r.out, "");
    }

    #[test]
    fn broadcasts_to_persona_effective_and_host_bots_deduped() {
        let c = tg_config(json!({
            "telegramPersonas": { "omar": account("P", &[1, 1, 2]) },
            "telegram": account("P", &[2, 3]),
        }));
        let tg = FakeTg::default();
        let store = FakeStore::default();
        let r = run(RunNotifyInput {
            config: Some(&c),
            persona: Some("omar".into()),
            message: Some("hi".into()),
            transport: Some(&tg),
            memory: Some(&|t: &AppendTurn| store.append(t)),
            ..Default::default()
        });
        assert_eq!(r.code, 0);
        // P:1, P:2 from the persona bot; P:3 from the effective bot; the host
        // layer (same config here) adds nothing new.
        assert_eq!(
            *tg.calls.borrow(),
            vec!["text 1 hi", "text 2 hi", "text 3 hi"]
        );
        assert_eq!(
            r.out,
            "notify: persona=omar channels=[telegram] telegram(text=3 voice=0) phantomchat(text=0)\n"
        );
        assert_eq!(
            store.turns.borrow()[0],
            ("telegram:1".into(), "[notification] hi".into())
        );
        assert_eq!(
            crate::sandbox::session::notify_summary_delivered(&r.out),
            Some(3)
        );
    }

    #[test]
    fn a_failing_recipient_never_aborts_the_others() {
        let c = tg_config(json!({ "telegram": account("T", &[1, 2]) }));
        let tg = FakeTg {
            fail_for: Some("1"),
            ..Default::default()
        };
        let store = FakeStore::default();
        let r = run(RunNotifyInput {
            config: Some(&c),
            message: Some("x".into()),
            transport: Some(&tg),
            memory: Some(&|t: &AppendTurn| store.append(t)),
            ..Default::default()
        });
        assert_eq!(r.code, 0);
        assert_eq!(*tg.calls.borrow(), vec!["text 2 x"]);
        assert_eq!(store.turns.borrow().len(), 1);
    }

    #[test]
    fn everything_failing_exits_1_with_a_zero_summary() {
        let c = tg_config(json!({ "telegram": account("T", &[1]) }));
        let tg = FakeTg {
            fail_for: Some("1"),
            ..Default::default()
        };
        let store = FakeStore::default();
        let r = run(RunNotifyInput {
            config: Some(&c),
            message: Some("x".into()),
            transport: Some(&tg),
            memory: Some(&|t: &AppendTurn| store.append(t)),
            ..Default::default()
        });
        assert_eq!(r.code, 1);
        assert_eq!(
            r.out,
            "notify: persona=omar channels=[telegram] telegram(text=0 voice=0) phantomchat(text=0)\n"
        );
    }

    #[test]
    fn voice_only_without_tts_reports_and_exits_1() {
        let mut c = tg_config(json!({ "telegram": account("T", &[1]) }));
        c.voice = json!({ "provider": "none" });
        let tg = FakeTg::default();
        let r = run(RunNotifyInput {
            config: Some(&c),
            voice: Some("spoken".into()),
            transport: Some(&tg),
            ..Default::default()
        });
        assert_eq!(r.code, 1);
        assert_eq!(
            r.err,
            "voice notification not possible: no TTS provider configured\n"
        );
        assert!(tg.calls.borrow().is_empty());
    }

    #[test]
    fn text_plus_unavailable_voice_falls_back_to_text() {
        let mut c = tg_config(json!({ "telegram": account("T", &[1]) }));
        c.voice = json!({ "provider": "elevenlabs", "elevenlabs": { "voiceId": "v" } });
        let tg = FakeTg::default();
        let store = FakeStore::default();
        let none = |_: &Config, _: &str| -> Option<String> { None };
        let r = run(RunNotifyInput {
            config: Some(&c),
            message: Some("t".into()),
            voice: Some("v".into()),
            transport: Some(&tg),
            memory: Some(&|t: &AppendTurn| store.append(t)),
            secret: Some(&none),
            ..Default::default()
        });
        assert_eq!(r.code, 0);
        assert_eq!(
            r.err,
            format!(
                "voice synthesis unavailable (key missing for elevenlabs (vault key {})); sending text only.\n",
                crate::voice::ELEVENLABS_KEY_ENV
            )
        );
        assert_eq!(*tg.calls.borrow(), vec!["text 1 t"]);
    }

    struct OkAudio;
    impl AudioHttp for OkAudio {
        fn post_form(
            &self,
            _url: &str,
            _h: &[(&str, String)],
            _f: &audio::AudioForm,
            _t: std::time::Duration,
        ) -> Result<audio::AudioHttpResponse, String> {
            unreachable!("notify never transcribes")
        }

        fn post_json(
            &self,
            _url: &str,
            _h: &[(&str, String)],
            _b: &Value,
            _t: std::time::Duration,
        ) -> Result<audio::AudioHttpResponse, String> {
            Ok(audio::AudioHttpResponse {
                status: 200,
                content_type: None,
                body: b"OGG".to_vec(),
            })
        }
    }

    #[test]
    fn voice_only_sends_a_voice_note_and_persists_the_spoken_text() {
        let mut c = tg_config(json!({ "telegram": account("T", &[9]) }));
        c.voice = json!({ "provider": "elevenlabs", "elevenlabs": { "voiceId": "v" } });
        let tg = FakeTg::default();
        let store = FakeStore::default();
        let pc = FakePc::default();
        let key = |_: &Config, _: &str| -> Option<String> { Some("k".into()) };
        let r = run(RunNotifyInput {
            config: Some(&c),
            voice: Some("spoken".into()),
            transport: Some(&tg),
            memory: Some(&|t: &AppendTurn| store.append(t)),
            audio_http: Some(&OkAudio),
            secret: Some(&key),
            phantomchat_send: Some(&pc),
            ..Default::default()
        });
        assert_eq!(r.code, 0, "{}", r.err);
        assert_eq!(*tg.calls.borrow(), vec!["voice 9 OGG audio/ogg"]);
        assert_eq!(
            *store.turns.borrow(),
            vec![(
                "telegram:9".to_string(),
                "[notification] spoken".to_string()
            )]
        );
        assert!(r.out.contains("telegram(text=0 voice=1)"));
    }

    fn write_phantomchat(dir: &std::path::Path, npubs: &[String]) {
        std::fs::create_dir_all(dir).unwrap();
        let keys = nostr::Keys::generate();
        use nostr::nips::nip19::ToBech32;
        std::fs::write(
            dir.join("phantomchat.json"),
            serde_json::to_string(&json!({
                "nsec": keys.secret_key().to_bech32().unwrap(),
                "relays": ["wss://r.example"],
                "allowed_npubs": npubs,
            }))
            .unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn phantomchat_gets_the_voice_text_deduped_and_failures_swallowed() {
        let tmp = tempfile::tempdir().unwrap();
        let mut c = bare_config();
        c.personas_dir = tmp.path().to_path_buf();
        use nostr::nips::nip19::ToBech32;
        let owner = nostr::Keys::generate().public_key();
        let npub = owner.to_bech32().unwrap();
        write_phantomchat(
            &tmp.path().join("omar"),
            &[npub.clone(), npub, "junk".into()],
        );
        c.voice = json!({ "provider": "none" });
        let pc = FakePc::default();
        let store = FakeStore::default();
        let r = run(RunNotifyInput {
            config: Some(&c),
            voice: Some("hear me".into()),
            phantomchat_send: Some(&pc),
            memory: Some(&|t: &AppendTurn| store.append(t)),
            ..Default::default()
        });
        assert_eq!(r.code, 0, "{}", r.err);
        assert_eq!(
            *pc.calls.lock().unwrap(),
            vec![format!("{} hear me wss://r.example", owner.to_hex())]
        );
        assert_eq!(
            r.out,
            "notify: persona=omar channels=[phantomchat] telegram(text=0 voice=0) phantomchat(text=1)\n"
        );
        assert_eq!(
            store.turns.borrow()[0].0,
            format!("phantomchat:{}", owner.to_hex())
        );

        let failing = FakePc {
            fail: true,
            ..Default::default()
        };
        let r = run(RunNotifyInput {
            config: Some(&c),
            message: Some("x".into()),
            phantomchat_send: Some(&failing),
            memory: Some(&|t: &AppendTurn| store.append(t)),
            ..Default::default()
        });
        assert_eq!(r.code, 1);
        assert!(r.out.contains("phantomchat(text=0)"));
    }
}

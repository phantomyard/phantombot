//! `lib/lifecycleBroadcast.ts` (R7, phantombot#519/#523): tell every persona on
//! the host when the shared process is about to bounce, and again when it is
//! back.
//!
//! Two halves, deliberately split: [`plan_lifecycle_broadcast`] is PURE (facts
//! in — config, roster, origin — recipients out), and
//! [`send_lifecycle_broadcast`] is the BEST-EFFORT applier that never fails the
//! caller: a heads-up that fails to send must not abort the restart the user
//! asked for.
//!
//! The "we're back" half survives the restart in a small marker file next to
//! the pending-update marker: persona NAMES only, never tokens or chat ids.
//!
//! The channel transports themselves (Telegram HTTP, PhantomChat one-shot send)
//! are not ported yet, so both are injection seams here — exactly the TS test
//! seams (`createTransport`, `sendPhantomchat`). With no seam supplied a send
//! counts as failed rather than silently pretending to deliver.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::Config;
use crate::js;
use crate::log::{self, Level};
use crate::paths;
use crate::telegram_send::{HttpTelegramSender, ReqwestTelegramHttp};

/* -------------------------------------------------------------------------- *
 * Planning (pure)
 * -------------------------------------------------------------------------- */

/// `TelegramBroadcastRecipient` (the `channel: "telegram"` arm).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramBroadcastRecipient {
    pub persona: String,
    /// Bot token to send through — this persona's own bot.
    pub token: String,
    /// Telegram chat ids to notify (that bot's allow-list).
    pub chat_ids: Vec<i64>,
}

/// `PhantomchatBroadcastRecipient`: DM the persona's allowed owners from its
/// own identity. Recipients are allowed_npubs hexes — the RELAY tier is never
/// notified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhantomchatBroadcastRecipient {
    pub persona: String,
    pub secret_key: Vec<u8>,
    pub relays: Vec<String>,
    pub recipient_hexes: Vec<String>,
}

/// `BroadcastRecipient`. (The TS discriminant field `channel` is the variant.)
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BroadcastRecipient {
    Telegram(TelegramBroadcastRecipient),
    Phantomchat(PhantomchatBroadcastRecipient),
}

impl BroadcastRecipient {
    pub fn persona(&self) -> &str {
        match self {
            BroadcastRecipient::Telegram(r) => &r.persona,
            BroadcastRecipient::Phantomchat(r) => &r.persona,
        }
    }
}

/// `LifecycleAccount`: a persona's REAL channel account as the daemon started
/// it. (TS's optional `channel?: "telegram"` on the Telegram arm is the
/// variant here.)
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LifecycleAccount {
    Telegram {
        persona: String,
        token: String,
        chat_ids: Vec<i64>,
    },
    Phantomchat {
        persona: String,
        secret_key: Vec<u8>,
        relays: Vec<String>,
        recipient_hexes: Vec<String>,
    },
}

impl LifecycleAccount {
    pub fn persona(&self) -> &str {
        match self {
            LifecycleAccount::Telegram { persona, .. } => persona,
            LifecycleAccount::Phantomchat { persona, .. } => persona,
        }
    }
}

pub struct PlanLifecycleBroadcastInput<'a> {
    pub config: &'a Config,
    /// Authoritative persona -> account map. When present it is the ONLY
    /// source of recipients; config is not consulted for ownership at all
    /// (even an empty map is exhaustive: nobody has a channel).
    pub accounts: Option<&'a [LifecycleAccount]>,
    /// Personas this daemon actually started. Authoritative; absent or empty
    /// derives the roster from config.
    pub running_personas: Option<&'a [String]>,
    /// Persona that issued the command. Excluded — it gets the command's own
    /// reply in its own chat.
    pub exclude_persona: Option<&'a str>,
    /// Restrict to these personas (the "we're back" half re-notifies exactly
    /// the set that was warned). `None` = the whole roster.
    pub only: Option<&'a [String]>,
}

struct TgAccount {
    token: String,
    allowed_user_ids: Vec<i64>,
}

fn parse_tg_account(v: &Value) -> Option<TgAccount> {
    if !v.is_object() {
        return None;
    }
    let token = v.get("token")?.as_str()?.to_string();
    let allowed_user_ids = v
        .get("allowedUserIds")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    Some(TgAccount {
        token,
        allowed_user_ids,
    })
}

/// Fallback ownership inference, used ONLY when no account map was supplied.
/// Deliberately conservative: it would rather skip a persona than send as the
/// wrong one.
fn account_for(config: &Config, persona: &str) -> Option<TgAccount> {
    let channels = config.channels.as_object()?;
    if let Some(own) = channels
        .get("telegramPersonas")
        .and_then(Value::as_object)
        .and_then(|m| m.get(persona))
        .and_then(parse_tg_account)
    {
        return Some(own);
    }
    // The effective `[channels.telegram]` block belongs to the persona this
    // Config was RESOLVED for — `personaLayer` when set, otherwise the host
    // layer's default persona. Attributing it to `defaultPersona` regardless
    // would label the default persona while sending through a non-default
    // caller's token (kaieriksen on #520).
    let owner = config
        .persona_layer
        .as_deref()
        .unwrap_or(&config.default_persona);
    if !owner.is_empty() && persona == owner {
        return channels.get("telegram").and_then(parse_tg_account);
    }
    None
}

/// Who to tell. Deduped so a host where two personas share one bot sends one
/// Telegram message, not two (by (token, chatId)), and so a repeated hex in
/// one persona's phantomchat allowlist DMs once (by (persona, hex)).
///
/// NOTE: the config-derived roster's `telegramPersonas` keys come from
/// `Config.channels`, a `serde_json::Value` whose maps sort — so they are
/// alphabetical here rather than in insertion order. Membership, dedupe and
/// recipient contents are identical.
pub fn plan_lifecycle_broadcast(
    input: &PlanLifecycleBroadcastInput<'_>,
) -> Vec<BroadcastRecipient> {
    let channels = input.config.channels.as_object();
    let roster: Vec<String> = match input.running_personas {
        Some(r) if !r.is_empty() => r.to_vec(),
        _ => {
            let mut v = Vec::new();
            if !input.config.default_persona.is_empty() {
                v.push(input.config.default_persona.clone());
            }
            if let Some(a) = &input.config.autostart_personas {
                v.extend(a.iter().cloned());
            }
            if let Some(keys) = channels
                .and_then(|c| c.get("telegramPersonas"))
                .and_then(Value::as_object)
            {
                v.extend(keys.keys().cloned());
            }
            v
        }
    };

    let only: Option<HashSet<&str>> = input.only.map(|o| o.iter().map(String::as_str).collect());
    let mut seen_tg: HashSet<String> = HashSet::new();
    let mut seen_pc: HashSet<String> = HashSet::new();
    let mut out: Vec<BroadcastRecipient> = Vec::new();

    // Group the supplied accounts by persona: a persona can carry BOTH a
    // telegram and a phantomchat account, and both must be planned
    // independently.
    let supplied: Option<HashMap<&str, Vec<&LifecycleAccount>>> = input.accounts.map(|accounts| {
        let mut m: HashMap<&str, Vec<&LifecycleAccount>> = HashMap::new();
        for a in accounts {
            m.entry(a.persona()).or_default().push(a);
        }
        m
    });

    for persona in &roster {
        if input.exclude_persona == Some(persona.as_str()) {
            continue;
        }
        if let Some(only) = &only {
            if !only.contains(persona.as_str()) {
                continue;
            }
        }
        let mapped = supplied
            .as_ref()
            .and_then(|m| m.get(persona.as_str()))
            .map(Vec::as_slice);
        // A supplied map is exhaustive by construction: a persona missing
        // from it has no channel at all, and must NOT fall back to guessing
        // at config.
        let tg_account: Option<(String, Vec<i64>)> = match &supplied {
            Some(_) => mapped.and_then(|list| {
                list.iter().find_map(|a| match a {
                    LifecycleAccount::Telegram {
                        token, chat_ids, ..
                    } => Some((token.clone(), chat_ids.clone())),
                    _ => None,
                })
            }),
            None => account_for(input.config, persona).map(|a| (a.token, a.allowed_user_ids)),
        };
        let has_tg = tg_account.is_some();
        if let Some((token, chat_ids)) = tg_account {
            let mut kept = Vec::new();
            for id in chat_ids {
                if seen_tg.insert(format!("{token}:{id}")) {
                    kept.push(id);
                }
            }
            if !kept.is_empty() {
                out.push(BroadcastRecipient::Telegram(TelegramBroadcastRecipient {
                    persona: persona.clone(),
                    token,
                    chat_ids: kept,
                }));
            }
        }
        // Supplied-only: the fallback inference above is Telegram-shaped, so
        // a phantomchat account is only ever used when the daemon's real
        // listener plan supplied it.
        let pc_account: Option<(Vec<u8>, Vec<String>, Vec<String>)> = if supplied.is_some() {
            mapped.and_then(|list| {
                list.iter().find_map(|a| match a {
                    LifecycleAccount::Phantomchat {
                        secret_key,
                        relays,
                        recipient_hexes,
                        ..
                    } => Some((secret_key.clone(), relays.clone(), recipient_hexes.clone())),
                    _ => None,
                })
            })
        } else {
            None
        };
        let has_pc = pc_account.is_some();
        if let Some((secret_key, relays, hexes)) = pc_account {
            // Lowercased: allowedHex is lowercased upstream, but the planner
            // defends against a mixed-case entry turning one owner into two
            // DMs.
            let mut kept = Vec::new();
            for hex in hexes {
                let hex = hex.to_lowercase();
                if seen_pc.insert(format!("{persona}:{hex}")) {
                    kept.push(hex);
                }
            }
            if !kept.is_empty() {
                out.push(BroadcastRecipient::Phantomchat(
                    PhantomchatBroadcastRecipient {
                        persona: persona.clone(),
                        secret_key,
                        relays,
                        recipient_hexes: kept,
                    },
                ));
            }
        }
        if !has_tg && !has_pc {
            log::emit(
                Level::Debug,
                "lifecycleBroadcast: persona has no channel account, skipped",
                &[("persona", Value::String(persona.clone()))],
            );
        }
    }
    out
}

/* -------------------------------------------------------------------------- *
 * Messages
 * -------------------------------------------------------------------------- */

/// Heads-up sent to every OTHER persona just before the process goes down.
pub fn impending_restart_message(command: &str, origin_persona: &str) -> String {
    format!(
        "⏳ Heads-up: {command} was just run in {origin_persona}'s chat. \
         One phantombot process serves every persona on this host, so I'm going \
         down with it for a moment. I'll say when I'm back."
    )
}

/// Sent to those same personas once the process is answering again.
pub fn back_online_message(command: &str, version: &str) -> String {
    format!("✅ Back online on v{version} (after {command}).")
}

/* -------------------------------------------------------------------------- *
 * Sending (best-effort applier)
 * -------------------------------------------------------------------------- */

/// `TelegramTransport`: one bot token's `sendMessage`.
pub trait TelegramTransport: Send + Sync {
    fn send_message(&self, chat_id: &str, text: &str) -> Result<(), String>;
}

/// `PhantomchatOneShotSend` (the `notify` one-shot out-of-loop primitive).
pub trait PhantomchatOneShotSend: Send + Sync {
    fn send(
        &self,
        secret_key: &[u8],
        relays: &[String],
        recipient_hex: &str,
        text: &str,
    ) -> Result<(), String>;
}

/// `createTransport`: one bot token -> its transport ([`http_transport`] in
/// production). `Send + Sync` so the bounded heads-up fan-out can run it on a
/// worker thread.
pub type TransportFactory<'a> =
    dyn Fn(&str) -> Result<Box<dyn TelegramTransport>, String> + Send + Sync + 'a;

/// `new HttpTelegramTransport(token)`: the real Bot API.
pub fn http_transport(token: &str) -> Result<Box<dyn TelegramTransport>, String> {
    struct Http(String);
    impl TelegramTransport for Http {
        fn send_message(&self, chat_id: &str, text: &str) -> Result<(), String> {
            HttpTelegramSender {
                token: self.0.clone(),
                http: &ReqwestTelegramHttp,
            }
            .send_message(chat_id, text)
        }
    }
    Ok(Box::new(Http(token.to_string())))
}

/// `sendPhantomchat`: the shared one-shot sender seam.
pub type PhantomchatSender<'a> = dyn PhantomchatOneShotSend + 'a;

pub struct SendLifecycleBroadcastInput<'a> {
    pub recipients: &'a [BroadcastRecipient],
    pub message: &'a str,
    /// `None` = no Telegram transport: each chat id counts as failed, the TS
    /// constructor-throw branch.
    pub create_transport: Option<&'a TransportFactory<'a>>,
    /// `None` counts each hex as failed.
    pub send_phantomchat: Option<&'a PhantomchatSender<'a>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SendCounts {
    pub sent: u64,
    pub failed: u64,
}

/// `HEADS_UP_TIMEOUT_MS` (src/channels/commands.ts): a slow channel
/// (PhantomChat one-shot connects pools, answers NIP-42 challenges,
/// gift-wraps, flushes — seconds per recipient) must not delay the restart
/// the user asked for. The announce race resolves here and whatever is still
/// in flight dies with the process.
pub const HEADS_UP_TIMEOUT_MS: u64 = 4_000;

/// Owned, `Send` inputs for [`send_lifecycle_broadcast_bounded`]: everything
/// the worker thread needs, outliving the caller's stack borrows.
pub struct BoundedLifecycleBroadcastInput {
    pub recipients: Vec<BroadcastRecipient>,
    pub message: String,
    pub create_transport: Option<Arc<TransportFactory<'static>>>,
    pub send_phantomchat: Option<Arc<PhantomchatSender<'static>>>,
    pub timeout_ms: u64,
}

/// `s.slice(0, n)`: the first `n` UTF-16 code units.
fn utf16_prefix(s: &str, n: usize) -> String {
    let mut units = 0usize;
    let mut out = String::new();
    for ch in s.chars() {
        let len = ch.len_utf16();
        if units + len > n {
            break;
        }
        units += len;
        out.push(ch);
    }
    out
}

/// Fan the message out. Never fails: a heads-up is a courtesy, and an outage
/// must not be able to block the restart. Each recipient is an independent
/// send — one failure is logged and swallowed, never aborting the others.
pub fn send_lifecycle_broadcast(input: &SendLifecycleBroadcastInput<'_>) -> SendCounts {
    let mut sent = 0u64;
    let mut failed = 0u64;
    for r in input.recipients {
        match r {
            BroadcastRecipient::Phantomchat(pc) => {
                for recipient_hex in &pc.recipient_hexes {
                    let res = match input.send_phantomchat {
                        Some(send) => {
                            send.send(&pc.secret_key, &pc.relays, recipient_hex, input.message)
                        }
                        None => Err("no phantomchat sender".to_string()),
                    };
                    match res {
                        Ok(()) => sent += 1,
                        Err(error) => {
                            failed += 1;
                            log::emit(
                                Level::Warn,
                                "lifecycleBroadcast: phantomchat send failed",
                                &[
                                    ("persona", Value::String(pc.persona.clone())),
                                    (
                                        "recipient",
                                        Value::String(format!(
                                            "{}…",
                                            utf16_prefix(recipient_hex, 12)
                                        )),
                                    ),
                                    ("error", Value::String(error)),
                                ],
                            );
                        }
                    }
                }
            }
            BroadcastRecipient::Telegram(tg) => {
                let transport: Result<Box<dyn TelegramTransport>, String> =
                    match input.create_transport {
                        Some(create) => create(&tg.token),
                        None => Err("no telegram transport".to_string()),
                    };
                let transport = match transport {
                    Ok(t) => t,
                    Err(error) => {
                        failed += tg.chat_ids.len() as u64;
                        log::emit(
                            Level::Warn,
                            "lifecycleBroadcast: transport construction failed",
                            &[
                                ("persona", Value::String(tg.persona.clone())),
                                ("error", Value::String(error)),
                            ],
                        );
                        continue;
                    }
                };
                for chat_id in &tg.chat_ids {
                    match transport.send_message(&chat_id.to_string(), input.message) {
                        Ok(()) => sent += 1,
                        Err(error) => {
                            failed += 1;
                            log::emit(
                                Level::Warn,
                                "lifecycleBroadcast: send failed",
                                &[
                                    ("persona", Value::String(tg.persona.clone())),
                                    ("chatId", Value::from(*chat_id)),
                                    ("error", Value::String(error)),
                                ],
                            );
                        }
                    }
                }
            }
        }
    }
    SendCounts { sent, failed }
}

/// `Promise.race([sendLifecycleBroadcast(...), timeout(HEADS_UP_TIMEOUT_MS)])`:
/// run the fan-out on a worker thread and wait at most `input.timeout_ms`. The
/// loser of the race is abandoned fire-and-forget — the process is about to
/// bounce, and a courtesy heads-up must never hold the restart hostage. The
/// pending-lifecycle marker is written by the caller BEFORE this call.
pub fn send_lifecycle_broadcast_bounded(input: BoundedLifecycleBroadcastInput) -> SendCounts {
    let (tx, rx) = std::sync::mpsc::channel::<SendCounts>();
    let timeout = Duration::from_millis(input.timeout_ms);
    std::thread::spawn(move || {
        let counts = send_lifecycle_broadcast(&SendLifecycleBroadcastInput {
            recipients: &input.recipients,
            message: &input.message,
            create_transport: input.create_transport.as_deref(),
            send_phantomchat: input.send_phantomchat.as_deref(),
        });
        let _ = tx.send(counts);
    });
    rx.recv_timeout(timeout)
        .unwrap_or(SendCounts { sent: 0, failed: 0 })
}

/* -------------------------------------------------------------------------- *
 * The "we warned these personas" marker
 * -------------------------------------------------------------------------- */

pub fn pending_lifecycle_path() -> PathBuf {
    paths::join(
        &paths::xdg_config_home().join("phantombot"),
        ".pending-lifecycle.json",
    )
}

/// Older than this and we clear the record without sending: whatever it was
/// announcing, "back online" is no longer news.
pub const PENDING_LIFECYCLE_MAX_AGE_MS: f64 = 60.0 * 60.0 * 1000.0;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingLifecycle {
    /// "/update" or "/restart". Rendered in the back-online line.
    pub command: String,
    /// Persona that issued it.
    pub origin_persona: String,
    /// Personas to notify on return: the warned others plus — for /restart —
    /// the origin persona itself (its post-restart confirmation).
    pub personas: Vec<String>,
    pub written_at: String,
}

/// `writePendingLifecycle`: atomic tmp+rename, `JSON.stringify(p, null, 2)`.
pub fn write_pending_lifecycle(p: &PendingLifecycle, path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut tmp_os = path.as_os_str().to_owned();
    tmp_os.push(".tmp");
    let tmp = PathBuf::from(tmp_os);
    let json = serde_json::to_string_pretty(p).map_err(std::io::Error::other)?;
    std::fs::write(&tmp, json.as_bytes())?;
    std::fs::rename(&tmp, path)
}

/// `readPendingLifecycle`: anything unreadable or malformed reads as absent
/// rather than throwing at startup. The TS type-checks `personas` only as an
/// array; string elements are required here.
pub fn read_pending_lifecycle(path: &Path) -> Option<PendingLifecycle> {
    let raw = std::fs::read_to_string(path).ok()?;
    let parsed: Value = serde_json::from_str(&raw).ok()?;
    let obj = parsed.as_object()?;
    let command = obj.get("command")?.as_str()?.to_string();
    let origin_persona = obj.get("originPersona")?.as_str()?.to_string();
    let personas_json = obj.get("personas")?.as_array()?;
    let mut personas = Vec::with_capacity(personas_json.len());
    for p in personas_json {
        personas.push(p.as_str()?.to_string());
    }
    let written_at = obj.get("writtenAt")?.as_str()?.to_string();
    Some(PendingLifecycle {
        command,
        origin_persona,
        personas,
        written_at,
    })
}

/// `clearPendingLifecycle`: already gone is the desired state.
pub fn clear_pending_lifecycle(path: &Path) {
    let _ = std::fs::remove_file(path);
}

/* -------------------------------------------------------------------------- *
 * Compose: startup "we're back"
 * -------------------------------------------------------------------------- */

pub struct NotifyLifecycleBackInput<'a> {
    pub config: &'a Config,
    pub current_version: &'a str,
    pub running_personas: Option<&'a [String]>,
    pub accounts: Option<&'a [LifecycleAccount]>,
    pub path: Option<&'a Path>,
    /// Current time in ms; `None` = now.
    pub now_ms: Option<f64>,
    pub create_transport: Option<&'a TransportFactory<'a>>,
    pub send_phantomchat: Option<&'a PhantomchatSender<'a>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotifyLifecycleBackStatus {
    NoMarker,
    Stale,
    NoRecipients,
    Notified,
    SendFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotifyLifecycleBackResult {
    pub status: NotifyLifecycleBackStatus,
    pub sent: Option<u64>,
}

/// Startup half of the broadcast: tell the personas in the marker that the
/// process is answering again, then — usually — delete the record.
///
/// The record is cleared when anything was sent. On a TOTAL send failure
/// (every recipient failed — typically relays not reachable yet this early in
/// boot) the marker is LEFT in place so the next restart retries; the 1h
/// staleness window bounds how long a dead marker can keep retrying.
pub fn notify_lifecycle_back_if_pending(
    input: &NotifyLifecycleBackInput<'_>,
) -> NotifyLifecycleBackResult {
    let default_path = pending_lifecycle_path();
    let path: &Path = input.path.unwrap_or(&default_path);
    let Some(marker) = read_pending_lifecycle(path) else {
        return NotifyLifecycleBackResult {
            status: NotifyLifecycleBackStatus::NoMarker,
            sent: None,
        };
    };

    let now = input.now_ms.unwrap_or_else(js::now_ms);
    // Date.parse of an unparseable string is NaN, and `!Number.isFinite(age)`
    // makes that stale.
    let stale = match js::parse_iso(&marker.written_at) {
        None => true,
        Some(parsed) => now - parsed > PENDING_LIFECYCLE_MAX_AGE_MS,
    };
    if stale {
        clear_pending_lifecycle(path);
        return NotifyLifecycleBackResult {
            status: NotifyLifecycleBackStatus::Stale,
            sent: None,
        };
    }

    let recipients = plan_lifecycle_broadcast(&PlanLifecycleBroadcastInput {
        config: input.config,
        accounts: input.accounts,
        running_personas: input.running_personas,
        exclude_persona: None,
        only: Some(&marker.personas),
    });
    if recipients.is_empty() {
        clear_pending_lifecycle(path);
        return NotifyLifecycleBackResult {
            status: NotifyLifecycleBackStatus::NoRecipients,
            sent: None,
        };
    }

    let message = back_online_message(&marker.command, input.current_version);
    let counts = send_lifecycle_broadcast(&SendLifecycleBroadcastInput {
        recipients: &recipients,
        message: &message,
        create_transport: input.create_transport,
        send_phantomchat: input.send_phantomchat,
    });
    // Total failure → keep the marker so the next restart retries. Partial
    // success still clears: re-sending to the ones that got through is worse
    // noise than a missed copy.
    if counts.sent == 0 && counts.failed > 0 {
        log::emit(
            Level::Warn,
            "lifecycleBroadcast: back-online notify failed for every recipient; marker kept for retry",
            &[
                ("command", Value::String(marker.command.clone())),
                (
                    "originPersona",
                    Value::String(marker.origin_persona.clone()),
                ),
                ("failed", Value::from(counts.failed)),
            ],
        );
        return NotifyLifecycleBackResult {
            status: NotifyLifecycleBackStatus::SendFailed,
            sent: Some(0),
        };
    }
    clear_pending_lifecycle(path);
    log::emit(
        Level::Info,
        "lifecycleBroadcast: back-online notified",
        &[
            ("command", Value::String(marker.command.clone())),
            (
                "originPersona",
                Value::String(marker.origin_persona.clone()),
            ),
            ("sent", Value::from(counts.sent)),
        ],
    );
    NotifyLifecycleBackResult {
        status: NotifyLifecycleBackStatus::Notified,
        sent: Some(counts.sent),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    fn base_config() -> Config {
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
            personas_dir: PathBuf::from("/p"),
            memory_db_path: PathBuf::from("/m.sqlite"),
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
                pi: crate::config::PiHarness {
                    bin: "/host/pi".into(),
                    ..crate::config::PiHarness::default()
                },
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

    fn account(token: &str, allowed_user_ids: &[i64]) -> Value {
        json!({
            "token": token,
            "pollTimeoutS": 30,
            "allowedUserIds": allowed_user_ids,
            "personaNames": [],
        })
    }

    fn config() -> Config {
        let mut c = base_config();
        c.default_persona = "robbie".into();
        c.autostart_personas = Some(vec!["lena".into(), "kai".into()]);
        c.channels = json!({
            "telegram": account("tok-robbie", &[1]),
            "telegramPersonas": {
                "lena": account("tok-lena", &[1]),
                "kai": account("tok-kai", &[1, 2]),
            },
        });
        c
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    /// Kai's exact repro: lena's listener, robbie still named as host default.
    fn lena_resolved_config() -> Config {
        let mut c = base_config();
        c.persona_layer = Some("lena".into());
        c.default_persona = "robbie".into();
        c.autostart_personas = Some(s(&["robbie", "lena"]));
        c.channels = json!({
            // On lena's listener THIS is lena's bot, not robbie's.
            "telegram": account("LENA_BOT", &[1]),
            "telegramPersonas": {},
        });
        c
    }

    fn tg(plan: &[BroadcastRecipient]) -> Vec<TelegramBroadcastRecipient> {
        plan.iter()
            .filter_map(|r| match r {
                BroadcastRecipient::Telegram(t) => Some(t.clone()),
                _ => None,
            })
            .collect()
    }

    fn pc(plan: &[BroadcastRecipient]) -> Vec<PhantomchatBroadcastRecipient> {
        plan.iter()
            .filter_map(|r| match r {
                BroadcastRecipient::Phantomchat(p) => Some(p.clone()),
                _ => None,
            })
            .collect()
    }

    fn sorted_personas(plan: &[BroadcastRecipient]) -> Vec<String> {
        let mut v: Vec<String> = plan.iter().map(|r| r.persona().to_string()).collect();
        v.sort();
        v
    }

    fn pc_account(persona: &str, hexes: &[&str]) -> LifecycleAccount {
        LifecycleAccount::Phantomchat {
            persona: persona.into(),
            secret_key: (0u8..32).collect(),
            relays: s(&["wss://relay.example"]),
            recipient_hexes: s(hexes),
        }
    }

    fn tg_account(persona: &str, token: &str, chat_ids: &[i64]) -> LifecycleAccount {
        LifecycleAccount::Telegram {
            persona: persona.into(),
            token: token.into(),
            chat_ids: chat_ids.to_vec(),
        }
    }

    #[derive(Default)]
    struct FakeHub {
        sent: Mutex<Vec<(String, String, String)>>,
        tg_fail: Mutex<HashSet<String>>,
        pc_sent: Mutex<Vec<(Vec<String>, String, String)>>,
        pc_fail: Mutex<HashSet<String>>,
    }

    struct FakeTelegram {
        token: String,
        hub: Arc<FakeHub>,
    }

    impl TelegramTransport for FakeTelegram {
        fn send_message(&self, chat_id: &str, text: &str) -> Result<(), String> {
            if self.hub.tg_fail.lock().unwrap().contains(&self.token) {
                return Err("telegram is down".into());
            }
            self.hub.sent.lock().unwrap().push((
                self.token.clone(),
                chat_id.to_string(),
                text.to_string(),
            ));
            Ok(())
        }
    }

    impl PhantomchatOneShotSend for FakeHub {
        fn send(
            &self,
            _secret_key: &[u8],
            relays: &[String],
            recipient_hex: &str,
            text: &str,
        ) -> Result<(), String> {
            if self.pc_fail.lock().unwrap().contains(recipient_hex) {
                return Err("relay is down".into());
            }
            self.pc_sent.lock().unwrap().push((
                relays.to_vec(),
                recipient_hex.to_string(),
                text.to_string(),
            ));
            Ok(())
        }
    }

    fn tg_sent(hub: &FakeHub) -> Vec<(String, String, String)> {
        hub.sent.lock().unwrap().clone()
    }

    fn pc_sent(hub: &FakeHub) -> Vec<(Vec<String>, String, String)> {
        hub.pc_sent.lock().unwrap().clone()
    }

    fn create_for(
        hub: &Arc<FakeHub>,
    ) -> impl Fn(&str) -> Result<Box<dyn TelegramTransport>, String> + '_ {
        let hub = hub.clone();
        move |token: &str| {
            Ok(Box::new(FakeTelegram {
                token: token.to_string(),
                hub: hub.clone(),
            }) as Box<dyn TelegramTransport>)
        }
    }

    #[test]
    fn warns_the_other_personas_never_the_one_that_typed_the_command() {
        let c = config();
        let plan = plan_lifecycle_broadcast(&PlanLifecycleBroadcastInput {
            config: &c,
            accounts: None,
            running_personas: None,
            exclude_persona: Some("lena"),
            only: None,
        });
        assert_eq!(sorted_personas(&plan), s(&["kai", "robbie"]));
    }

    #[test]
    fn the_default_personas_bot_is_the_host_telegram_block() {
        let c = config();
        let plan = plan_lifecycle_broadcast(&PlanLifecycleBroadcastInput {
            config: &c,
            accounts: None,
            running_personas: None,
            exclude_persona: Some("kai"),
            only: None,
        });
        let t = tg(&plan);
        assert_eq!(
            t.iter()
                .find(|r| r.persona == "robbie")
                .map(|r| r.token.as_str()),
            Some("tok-robbie")
        );
    }

    #[test]
    fn a_non_default_persona_never_borrows_the_host_telegram_block() {
        // `jake` is on the roster but has no account of his own.
        let c = config();
        let running = s(&["lena", "kai", "jake"]);
        let plan = plan_lifecycle_broadcast(&PlanLifecycleBroadcastInput {
            config: &c,
            accounts: None,
            running_personas: Some(&running),
            exclude_persona: Some("lena"),
            only: None,
        });
        assert_eq!(sorted_personas(&plan), s(&["kai"]));
    }

    #[test]
    fn two_personas_sharing_one_bot_get_one_message_not_two() {
        let mut c = config();
        let shared = account("tok-shared", &[7]);
        c.channels = json!({
            "telegramPersonas": { "lena": shared, "kai": shared },
        });
        let plan = plan_lifecycle_broadcast(&PlanLifecycleBroadcastInput {
            config: &c,
            accounts: None,
            running_personas: None,
            exclude_persona: Some("robbie"),
            only: None,
        });
        let pairs: Vec<String> = tg(&plan)
            .iter()
            .flat_map(|r| r.chat_ids.iter().map(move |c| format!("{}:{c}", r.token)))
            .collect();
        assert_eq!(pairs, s(&["tok-shared:7"]));
    }

    #[test]
    fn the_running_roster_wins_over_the_config_derived_one() {
        let c = config();
        let running = s(&["robbie", "lena"]);
        let plan = plan_lifecycle_broadcast(&PlanLifecycleBroadcastInput {
            config: &c,
            accounts: None,
            running_personas: Some(&running),
            exclude_persona: Some("robbie"),
            only: None,
        });
        assert_eq!(sorted_personas(&plan), s(&["lena"]));
    }

    #[test]
    fn only_restricts_to_the_personas_that_were_actually_warned() {
        let c = config();
        let only = s(&["kai"]);
        let plan = plan_lifecycle_broadcast(&PlanLifecycleBroadcastInput {
            config: &c,
            accounts: None,
            running_personas: None,
            exclude_persona: Some("robbie"),
            only: Some(&only),
        });
        assert_eq!(sorted_personas(&plan), s(&["kai"]));
    }

    #[test]
    fn no_telegram_anywhere_means_nobody_to_warn() {
        let mut c = config();
        c.channels = json!({});
        let plan = plan_lifecycle_broadcast(&PlanLifecycleBroadcastInput {
            config: &c,
            accounts: None,
            running_personas: None,
            exclude_persona: Some("robbie"),
            only: None,
        });
        assert!(plan.is_empty());
    }

    #[test]
    fn the_callers_own_telegram_block_is_never_attributed_to_the_default_persona() {
        let c = lena_resolved_config();
        let plan = plan_lifecycle_broadcast(&PlanLifecycleBroadcastInput {
            config: &c,
            accounts: None,
            running_personas: None,
            exclude_persona: Some("lena"),
            only: None,
        });
        assert!(tg(&plan).iter().all(|r| r.token != "LENA_BOT"));
        assert!(plan.is_empty());
    }

    #[test]
    fn a_supplied_account_map_wins_over_inference() {
        let c = lena_resolved_config();
        let running = s(&["robbie", "lena"]);
        let accounts = vec![
            tg_account("robbie", "ROBBIE_BOT", &[7]),
            tg_account("lena", "LENA_BOT", &[1]),
        ];
        let plan = plan_lifecycle_broadcast(&PlanLifecycleBroadcastInput {
            config: &c,
            accounts: Some(&accounts),
            running_personas: Some(&running),
            exclude_persona: Some("lena"),
            only: None,
        });
        assert_eq!(
            tg(&plan),
            vec![TelegramBroadcastRecipient {
                persona: "robbie".into(),
                token: "ROBBIE_BOT".into(),
                chat_ids: vec![7],
            }]
        );
    }

    #[test]
    fn a_supplied_map_is_exhaustive_an_absent_persona_does_not_fall_back_to_config() {
        let c = config();
        let running = s(&["robbie", "lena", "kai"]);
        let accounts = vec![
            tg_account("robbie", "ROBBIE_BOT", &[7]),
            tg_account("lena", "tok-lena", &[1]),
        ];
        let plan = plan_lifecycle_broadcast(&PlanLifecycleBroadcastInput {
            config: &c,
            accounts: Some(&accounts),
            running_personas: Some(&running),
            exclude_persona: Some("robbie"),
            only: None,
        });
        assert_eq!(sorted_personas(&plan), s(&["lena"]));
    }

    #[test]
    fn a_phantomchat_only_persona_gets_a_phantomchat_recipient() {
        let c = config();
        let running = s(&["robbie", "jake"]);
        let hex = "aa".repeat(32);
        let accounts = vec![
            tg_account("robbie", "ROBBIE_BOT", &[7]),
            pc_account("jake", &[&hex]),
        ];
        let plan = plan_lifecycle_broadcast(&PlanLifecycleBroadcastInput {
            config: &c,
            accounts: Some(&accounts),
            running_personas: Some(&running),
            exclude_persona: Some("robbie"),
            only: None,
        });
        assert_eq!(plan.len(), 1);
        assert_eq!(
            plan[0],
            BroadcastRecipient::Phantomchat(PhantomchatBroadcastRecipient {
                persona: "jake".into(),
                secret_key: (0u8..32).collect(),
                relays: s(&["wss://relay.example"]),
                recipient_hexes: vec![hex],
            })
        );
    }

    #[test]
    fn a_persona_reachable_on_both_channels_is_warned_on_both() {
        let c = config();
        let running = s(&["robbie", "lena"]);
        let hex = "bb".repeat(32);
        let accounts = vec![
            tg_account("robbie", "ROBBIE_BOT", &[7]),
            tg_account("lena", "tok-lena", &[1]),
            pc_account("lena", &[&hex]),
        ];
        let plan = plan_lifecycle_broadcast(&PlanLifecycleBroadcastInput {
            config: &c,
            accounts: Some(&accounts),
            running_personas: Some(&running),
            exclude_persona: Some("robbie"),
            only: None,
        });
        assert_eq!(plan.len(), 2);
        assert!(tg(&plan)
            .iter()
            .any(|r| r.persona == "lena" && r.token == "tok-lena"));
        assert!(pc(&plan)
            .iter()
            .any(|r| r.persona == "lena" && r.recipient_hexes == vec![hex.clone()]));
    }

    #[test]
    fn an_empty_telegram_allowlist_does_not_suppress_phantomchat() {
        let c = config();
        let running = s(&["robbie", "lena"]);
        let hex = "bc".repeat(32);
        let accounts = vec![
            tg_account("robbie", "ROBBIE_BOT", &[7]),
            tg_account("lena", "tok-lena", &[]),
            pc_account("lena", &[&hex]),
        ];
        let plan = plan_lifecycle_broadcast(&PlanLifecycleBroadcastInput {
            config: &c,
            accounts: Some(&accounts),
            running_personas: Some(&running),
            exclude_persona: Some("robbie"),
            only: None,
        });
        assert_eq!(plan.len(), 1);
        assert_eq!(
            plan[0],
            BroadcastRecipient::Phantomchat(PhantomchatBroadcastRecipient {
                persona: "lena".into(),
                secret_key: (0u8..32).collect(),
                relays: s(&["wss://relay.example"]),
                recipient_hexes: vec![hex],
            })
        );
    }

    #[test]
    fn phantomchat_hexes_are_deduped_per_persona_and_lowercased() {
        let c = config();
        let running = s(&["robbie", "jake"]);
        let hex = "cc".repeat(32);
        let upper = hex.to_uppercase();
        let accounts = vec![
            tg_account("robbie", "ROBBIE_BOT", &[7]),
            pc_account("jake", &[&hex, &upper]),
        ];
        let plan = plan_lifecycle_broadcast(&PlanLifecycleBroadcastInput {
            config: &c,
            accounts: Some(&accounts),
            running_personas: Some(&running),
            exclude_persona: Some("robbie"),
            only: None,
        });
        let p = pc(&plan);
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].recipient_hexes, vec![hex]);
    }

    #[test]
    fn an_empty_phantomchat_allowlist_has_no_known_contacts() {
        let c = config();
        let running = s(&["robbie", "jake"]);
        let accounts = vec![
            tg_account("robbie", "ROBBIE_BOT", &[7]),
            pc_account("jake", &[]),
        ];
        let plan = plan_lifecycle_broadcast(&PlanLifecycleBroadcastInput {
            config: &c,
            accounts: Some(&accounts),
            running_personas: Some(&running),
            exclude_persona: Some("robbie"),
            only: None,
        });
        assert!(plan.is_empty());
    }

    #[test]
    fn the_fallback_inference_never_invents_a_phantomchat_account() {
        let c = config();
        let plan = plan_lifecycle_broadcast(&PlanLifecycleBroadcastInput {
            config: &c,
            accounts: None,
            running_personas: None,
            exclude_persona: Some("lena"),
            only: None,
        });
        assert!(plan
            .iter()
            .all(|r| matches!(r, BroadcastRecipient::Telegram(_))));
    }

    #[test]
    fn messages_match_the_typescript_wording() {
        assert_eq!(
            impending_restart_message("/update", "robbie"),
            "⏳ Heads-up: /update was just run in robbie's chat. One phantombot \
             process serves every persona on this host, so I'm going down with \
             it for a moment. I'll say when I'm back."
        );
        assert_eq!(
            back_online_message("/restart", "9.9.9"),
            "✅ Back online on v9.9.9 (after /restart)."
        );
    }

    fn send_plan(
        hub: &Arc<FakeHub>,
        recipients: &[BroadcastRecipient],
        message: &str,
    ) -> SendCounts {
        let create = create_for(hub);
        send_lifecycle_broadcast(&SendLifecycleBroadcastInput {
            recipients,
            message,
            create_transport: Some(&create),
            send_phantomchat: Some(hub.as_ref()),
        })
    }

    #[test]
    fn fans_out_to_every_chat_id_of_every_recipient() {
        let hub = Arc::new(FakeHub::default());
        let c = config();
        let plan = plan_lifecycle_broadcast(&PlanLifecycleBroadcastInput {
            config: &c,
            accounts: None,
            running_personas: None,
            exclude_persona: Some("robbie"),
            only: None,
        });
        let counts = send_plan(&hub, &plan, &impending_restart_message("/update", "robbie"));
        assert_eq!(counts, SendCounts { sent: 3, failed: 0 });
        let mut pairs: Vec<String> = tg_sent(&hub)
            .iter()
            .map(|(t, c, _)| format!("{t}:{c}"))
            .collect();
        pairs.sort();
        assert_eq!(pairs, s(&["tok-kai:1", "tok-kai:2", "tok-lena:1"]));
        assert!(tg_sent(&hub)[0].2.contains("robbie"));
    }

    #[test]
    fn a_failing_transport_is_counted_never_thrown() {
        let hub = Arc::new(FakeHub::default());
        hub.tg_fail.lock().unwrap().insert("tok-lena".into());
        let c = config();
        let plan = plan_lifecycle_broadcast(&PlanLifecycleBroadcastInput {
            config: &c,
            accounts: None,
            running_personas: None,
            exclude_persona: Some("robbie"),
            only: None,
        });
        let counts = send_plan(&hub, &plan, "x");
        assert_eq!(counts, SendCounts { sent: 2, failed: 1 });
    }

    #[test]
    fn phantomchat_dms_every_allowed_owner_from_the_personas_own_identity() {
        let hub = Arc::new(FakeHub::default());
        let hex_a = "dd".repeat(32);
        let hex_b = "ee".repeat(32);
        let recipients = vec![BroadcastRecipient::Phantomchat(
            PhantomchatBroadcastRecipient {
                persona: "jake".into(),
                secret_key: (0u8..32).collect(),
                relays: s(&["wss://relay.example"]),
                recipient_hexes: vec![hex_a.clone(), hex_b.clone()],
            },
        )];
        let msg = back_online_message("/restart", "9.9.9");
        let counts = send_plan(&hub, &recipients, &msg);
        assert_eq!(counts, SendCounts { sent: 2, failed: 0 });
        let sent = pc_sent(&hub);
        assert_eq!(
            sent.iter().map(|(_, h, _)| h.as_str()).collect::<Vec<_>>(),
            vec![hex_a.as_str(), hex_b.as_str()]
        );
        assert_eq!(sent[0].2, msg);
        assert_eq!(sent[0].0, s(&["wss://relay.example"]));
    }

    #[test]
    fn one_failed_hex_never_aborts_the_rest() {
        let hub = Arc::new(FakeHub::default());
        let hex_a = "dd".repeat(32);
        let hex_b = "ee".repeat(32);
        hub.pc_fail.lock().unwrap().insert(hex_a.clone());
        let recipients = vec![BroadcastRecipient::Phantomchat(
            PhantomchatBroadcastRecipient {
                persona: "jake".into(),
                secret_key: (0u8..32).collect(),
                relays: s(&["wss://relay.example"]),
                recipient_hexes: vec![hex_a, hex_b.clone()],
            },
        )];
        let counts = send_plan(&hub, &recipients, "⏳ Heads-up.");
        assert_eq!(counts, SendCounts { sent: 1, failed: 1 });
        assert_eq!(pc_sent(&hub)[0].1, hex_b);
    }

    #[test]
    fn telegram_and_phantomchat_recipients_compose_in_one_fan_out() {
        let hub = Arc::new(FakeHub::default());
        let hex_a = "dd".repeat(32);
        let recipients = vec![
            BroadcastRecipient::Telegram(TelegramBroadcastRecipient {
                persona: "robbie".into(),
                token: "ROBBIE_BOT".into(),
                chat_ids: vec![7],
            }),
            BroadcastRecipient::Phantomchat(PhantomchatBroadcastRecipient {
                persona: "jake".into(),
                secret_key: (0u8..32).collect(),
                relays: s(&["wss://relay.example"]),
                recipient_hexes: vec![hex_a.clone()],
            }),
        ];
        let counts = send_plan(&hub, &recipients, "⏳ Heads-up.");
        assert_eq!(counts, SendCounts { sent: 2, failed: 0 });
        assert_eq!(
            tg_sent(&hub),
            vec![(
                "ROBBIE_BOT".to_string(),
                "7".to_string(),
                "⏳ Heads-up.".to_string()
            )]
        );
        assert_eq!(pc_sent(&hub)[0].1, hex_a);
    }

    #[test]
    fn a_phantomchat_failure_does_not_suppress_telegram_delivery() {
        let hub = Arc::new(FakeHub::default());
        let hex_a = "dd".repeat(32);
        hub.pc_fail.lock().unwrap().insert(hex_a.clone());
        let recipients = vec![
            BroadcastRecipient::Telegram(TelegramBroadcastRecipient {
                persona: "lena".into(),
                token: "LENA_BOT".into(),
                chat_ids: vec![1],
            }),
            BroadcastRecipient::Phantomchat(PhantomchatBroadcastRecipient {
                persona: "jake".into(),
                secret_key: (0u8..32).collect(),
                relays: s(&["wss://relay.example"]),
                recipient_hexes: vec![hex_a],
            }),
        ];
        let counts = send_plan(&hub, &recipients, "⏳ Heads-up.");
        assert_eq!(counts, SendCounts { sent: 1, failed: 1 });
        assert_eq!(
            tg_sent(&hub),
            vec![(
                "LENA_BOT".to_string(),
                "1".to_string(),
                "⏳ Heads-up.".to_string()
            )]
        );
    }

    #[test]
    fn missing_transport_seams_count_as_failed_not_delivered() {
        let recipients = vec![
            BroadcastRecipient::Telegram(TelegramBroadcastRecipient {
                persona: "lena".into(),
                token: "tok-lena".into(),
                chat_ids: vec![1, 2],
            }),
            BroadcastRecipient::Phantomchat(PhantomchatBroadcastRecipient {
                persona: "jake".into(),
                secret_key: vec![0; 32],
                relays: s(&["wss://relay.example"]),
                recipient_hexes: vec!["aa".repeat(32)],
            }),
        ];
        let counts = send_lifecycle_broadcast(&SendLifecycleBroadcastInput {
            recipients: &recipients,
            message: "x",
            create_transport: None,
            send_phantomchat: None,
        });
        assert_eq!(counts, SendCounts { sent: 0, failed: 3 });
    }

    #[test]
    fn the_pending_lifecycle_record_round_trips_and_holds_persona_names_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".pending-lifecycle.json");
        write_pending_lifecycle(
            &PendingLifecycle {
                command: "/update".into(),
                origin_persona: "robbie".into(),
                personas: s(&["lena", "kai"]),
                written_at: "2026-12-22T00:00:00.000Z".into(),
            },
            &path,
        )
        .unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("tok-"));
        // Matches JSON.stringify(p, null, 2): camelCase keys, 2-space indent,
        // no trailing newline.
        assert_eq!(
            raw,
            "{\n  \"command\": \"/update\",\n  \"originPersona\": \"robbie\",\n  \"personas\": [\n    \"lena\",\n    \"kai\"\n  ],\n  \"writtenAt\": \"2026-12-22T00:00:00.000Z\"\n}"
        );
        let read = read_pending_lifecycle(&path).unwrap();
        assert_eq!(read.personas, s(&["lena", "kai"]));
        assert_eq!(read.command, "/update");
        clear_pending_lifecycle(&path);
        assert!(read_pending_lifecycle(&path).is_none());
        // Clearing again is not an error.
        clear_pending_lifecycle(&path);
    }

    #[test]
    fn garbage_on_disk_reads_as_absent_rather_than_throwing_at_startup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".pending-lifecycle.json");
        std::fs::write(&path, "{not json").unwrap();
        assert!(read_pending_lifecycle(&path).is_none());
        std::fs::write(&path, "{\"command\":\"/update\"}").unwrap();
        assert!(read_pending_lifecycle(&path).is_none());
        std::fs::write(&path, "null").unwrap();
        assert!(read_pending_lifecycle(&path).is_none());
        assert!(read_pending_lifecycle(&dir.path().join("missing.json")).is_none());
    }

    fn with_marker(
        marker: Option<PendingLifecycle>,
        run: impl FnOnce(&std::path::Path, &Arc<FakeHub>),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".pending-lifecycle.json");
        if let Some(m) = marker {
            write_pending_lifecycle(&m, &path).unwrap();
        }
        let hub = Arc::new(FakeHub::default());
        run(&path, &hub);
    }

    fn marker(command: &str, personas: &[&str]) -> PendingLifecycle {
        PendingLifecycle {
            command: command.into(),
            origin_persona: "robbie".into(),
            personas: s(personas),
            written_at: "2026-12-22T00:00:00.000Z".into(),
        }
    }

    const NOW: f64 = 1_797_897_600_000.0; // 2026-12-22T00:00:00Z

    fn run_back<'a>(
        c: &'a Config,
        path: &'a std::path::Path,
        hub: &'a Arc<FakeHub>,
        running: Option<&'a [String]>,
        accounts: Option<&'a [LifecycleAccount]>,
        now: f64,
    ) -> NotifyLifecycleBackResult {
        let create = create_for(hub);
        notify_lifecycle_back_if_pending(&NotifyLifecycleBackInput {
            config: c,
            current_version: "1.2.3",
            running_personas: running,
            accounts,
            path: Some(path),
            now_ms: Some(now),
            create_transport: Some(&create),
            send_phantomchat: Some(hub.as_ref()),
        })
    }

    #[test]
    fn no_marker_is_a_silent_no_op() {
        with_marker(None, |path, hub| {
            let c = config();
            let r = run_back(&c, path, hub, None, None, NOW);
            assert_eq!(r.status, NotifyLifecycleBackStatus::NoMarker);
            assert!(tg_sent(hub).is_empty());
        });
    }

    #[test]
    fn tells_exactly_the_personas_that_were_warned_then_clears_the_marker() {
        with_marker(Some(marker("/update", &["lena"])), |path, hub| {
            let c = config();
            let r = run_back(&c, path, hub, None, None, NOW);
            assert_eq!(
                r,
                NotifyLifecycleBackResult {
                    status: NotifyLifecycleBackStatus::Notified,
                    sent: Some(1)
                }
            );
            let sent = tg_sent(hub);
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].0, "tok-lena");
            assert_eq!(sent[0].2, back_online_message("/update", "1.2.3"));
            assert!(read_pending_lifecycle(path).is_none());
        });
    }

    #[test]
    fn a_stale_marker_is_dropped_not_announced_hours_after_the_fact() {
        with_marker(Some(marker("/restart", &["lena", "kai"])), |path, hub| {
            let c = config();
            let r = run_back(
                &c,
                path,
                hub,
                None,
                None,
                NOW + PENDING_LIFECYCLE_MAX_AGE_MS + 1.0,
            );
            assert_eq!(r.status, NotifyLifecycleBackStatus::Stale);
            assert!(tg_sent(hub).is_empty());
            assert!(read_pending_lifecycle(path).is_none());
        });
    }

    #[test]
    fn an_unparseable_written_at_is_stale() {
        with_marker(
            Some(PendingLifecycle {
                written_at: "not a date".into(),
                ..marker("/restart", &["lena"])
            }),
            |path, hub| {
                let c = config();
                let r = run_back(&c, path, hub, None, None, NOW);
                assert_eq!(r.status, NotifyLifecycleBackStatus::Stale);
                assert!(tg_sent(hub).is_empty());
                assert!(read_pending_lifecycle(path).is_none());
            },
        );
    }

    #[test]
    fn a_persona_that_did_not_come_back_up_is_not_messaged() {
        with_marker(Some(marker("/update", &["lena", "kai"])), |path, hub| {
            let c = config();
            let running = s(&["robbie", "lena"]);
            let r = run_back(&c, path, hub, Some(&running), None, NOW);
            assert_eq!(r.status, NotifyLifecycleBackStatus::Notified);
            let tokens: Vec<String> = tg_sent(hub).into_iter().map(|x| x.0).collect();
            assert_eq!(tokens, s(&["tok-lena"]));
        });
    }

    #[test]
    fn a_total_send_failure_keeps_the_marker_so_the_next_restart_retries() {
        with_marker(Some(marker("/update", &["lena"])), |path, hub| {
            hub.tg_fail.lock().unwrap().insert("tok-lena".into());
            let c = config();
            let r = run_back(&c, path, hub, None, None, NOW);
            assert_eq!(
                r,
                NotifyLifecycleBackResult {
                    status: NotifyLifecycleBackStatus::SendFailed,
                    sent: Some(0)
                }
            );
            assert!(read_pending_lifecycle(path).is_some());
        });
    }

    #[test]
    fn the_origin_persona_gets_the_back_online_line_when_the_marker_names_it() {
        with_marker(
            Some(marker("/restart", &["lena", "robbie"])),
            |path, hub| {
                let c = config();
                let r = run_back(&c, path, hub, None, None, NOW);
                assert_eq!(r.status, NotifyLifecycleBackStatus::Notified);
                let mut tokens: Vec<String> = tg_sent(hub).into_iter().map(|x| x.0).collect();
                tokens.sort();
                assert_eq!(tokens, s(&["tok-lena", "tok-robbie"]));
                assert!(read_pending_lifecycle(path).is_none());
            },
        );
    }

    #[test]
    fn the_back_online_half_honours_the_account_map_too() {
        with_marker(
            Some(PendingLifecycle {
                origin_persona: "lena".into(),
                ..marker("/update", &["robbie"])
            }),
            |path, hub| {
                let c = lena_resolved_config();
                let running = s(&["robbie", "lena"]);
                let accounts = vec![tg_account("robbie", "ROBBIE_BOT", &[7])];
                let r = run_back(&c, path, hub, Some(&running), Some(&accounts), NOW);
                assert_eq!(r.status, NotifyLifecycleBackStatus::Notified);
                assert_eq!(
                    tg_sent(hub),
                    vec![(
                        "ROBBIE_BOT".to_string(),
                        "7".to_string(),
                        back_online_message("/update", "1.2.3")
                    )]
                );
            },
        );
    }

    #[test]
    fn the_back_online_line_reaches_a_phantomchat_only_persona_too() {
        let hex = "ff".repeat(32);
        with_marker(
            Some(PendingLifecycle {
                origin_persona: "lena".into(),
                ..marker("/restart", &["jake"])
            }),
            |path, hub| {
                let c = lena_resolved_config();
                let running = s(&["lena", "jake"]);
                let accounts = vec![pc_account("jake", &[&hex])];
                let r = run_back(&c, path, hub, Some(&running), Some(&accounts), NOW);
                assert_eq!(
                    r,
                    NotifyLifecycleBackResult {
                        status: NotifyLifecycleBackStatus::Notified,
                        sent: Some(1)
                    }
                );
                assert!(tg_sent(hub).is_empty());
                assert_eq!(
                    pc_sent(hub),
                    vec![(
                        s(&["wss://relay.example"]),
                        hex.clone(),
                        back_online_message("/restart", "1.2.3")
                    )]
                );
                assert!(read_pending_lifecycle(path).is_none());
            },
        );
    }

    #[test]
    fn the_back_online_line_reaches_both_channels_for_a_dual_channel_persona() {
        let hex = "ff".repeat(32);
        with_marker(
            Some(PendingLifecycle {
                origin_persona: "lena".into(),
                ..marker("/restart", &["jake"])
            }),
            |path, hub| {
                let c = lena_resolved_config();
                let running = s(&["lena", "jake"]);
                let accounts = vec![
                    tg_account("jake", "JAKE_BOT", &[9]),
                    pc_account("jake", &[&hex]),
                ];
                let r = run_back(&c, path, hub, Some(&running), Some(&accounts), NOW);
                assert_eq!(
                    r,
                    NotifyLifecycleBackResult {
                        status: NotifyLifecycleBackStatus::Notified,
                        sent: Some(2)
                    }
                );
                assert_eq!(
                    tg_sent(hub),
                    vec![(
                        "JAKE_BOT".to_string(),
                        "9".to_string(),
                        back_online_message("/restart", "1.2.3")
                    )]
                );
                assert_eq!(pc_sent(hub)[0].1, hex);
            },
        );
    }

    #[test]
    fn the_bounded_fan_out_delivers_and_gives_up_at_the_timeout() {
        assert_eq!(HEADS_UP_TIMEOUT_MS, 4_000);
        let hub = Arc::new(FakeHub::default());
        let create: Arc<TransportFactory<'static>> = {
            let hub = Arc::clone(&hub);
            Arc::new(move |token: &str| {
                Ok(Box::new(FakeTelegram {
                    token: token.to_string(),
                    hub: hub.clone(),
                }) as Box<dyn TelegramTransport>)
            })
        };
        let recipients = vec![BroadcastRecipient::Telegram(TelegramBroadcastRecipient {
            persona: "lena".into(),
            token: "tok-lena".into(),
            chat_ids: vec![1],
        })];
        let counts = send_lifecycle_broadcast_bounded(BoundedLifecycleBroadcastInput {
            recipients,
            message: "\u{23f3} Heads-up.".into(),
            create_transport: Some(create),
            send_phantomchat: None,
            timeout_ms: HEADS_UP_TIMEOUT_MS,
        });
        assert_eq!(counts, SendCounts { sent: 1, failed: 0 });
        assert_eq!(tg_sent(&hub).len(), 1);

        // A black-holed channel: the caller waits at most the bound and the
        // send is abandoned fire-and-forget.
        struct SlowTransport;
        impl TelegramTransport for SlowTransport {
            fn send_message(&self, _chat_id: &str, _text: &str) -> Result<(), String> {
                std::thread::sleep(std::time::Duration::from_millis(900));
                Ok(())
            }
        }
        let slow: Arc<TransportFactory<'static>> =
            Arc::new(|_token: &str| Ok(Box::new(SlowTransport) as Box<dyn TelegramTransport>));
        let started = std::time::Instant::now();
        let counts = send_lifecycle_broadcast_bounded(BoundedLifecycleBroadcastInput {
            recipients: vec![BroadcastRecipient::Telegram(TelegramBroadcastRecipient {
                persona: "lena".into(),
                token: "tok-lena".into(),
                chat_ids: vec![1],
            })],
            message: "x".into(),
            create_transport: Some(slow),
            send_phantomchat: None,
            timeout_ms: 50,
        });
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "the fan-out must be bounded by timeout_ms, took {:?}",
            started.elapsed()
        );
        assert_eq!(counts, SendCounts { sent: 0, failed: 0 });
    }
}

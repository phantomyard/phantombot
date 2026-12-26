//! PhantomChat proactive onboarding greeting (`src/channels/phantomchat/greet.ts`).
//!
//! The onboarding flow is inverted from TOFU: the bot reaches out to every
//! allowed npub it has not greeted yet, sending one short first-contact DM in
//! the persona's own voice, and records each success so a restart re-greets
//! only the npubs added since last time. A npub that fails to decode or send
//! stays un-recorded so the next start retries it; greeting generation never
//! blocks onboarding — any failure falls back to `Hello 👋`.

use std::{
    io::{self, Write},
    panic::AssertUnwindSafe,
    path::Path,
    sync::Arc,
};

use nostr::Keys;
use serde_json::Value;

use crate::p2p::node::P2pLink;
use crate::turn::{
    fallback::{run_with_fallback, RunWithFallbackOptions},
    harness::{AbortSignal, Harness, HarnessChunk, HarnessRequest},
};

use super::phantomchat::{
    crypto::V2Context,
    relay_pool::{OutboundRelayPool, ReadbackTiming, Resend},
};

/// The greeting used when persona-flavored generation is unavailable.
pub(crate) const FALLBACK_GREETING: &str = "Hello 👋";

/// The instruction handed to the persona to compose its first-contact hello.
/// Deliberately tight: one short message, the persona's own voice, no
/// placeholders or meta-commentary — whatever comes back is sent verbatim.
pub(crate) const GREETING_PROMPT: &str = "You've just been added as a contact by someone new on PhantomChat and this is your very first message to them. Write a short, warm one-line hello that introduces yourself in your own voice — no more than two sentences. Reply with ONLY the greeting text itself: no quotes, no preamble, no placeholders, no sign-off, nothing else.";

/// The given `field` of a persona's `phantomchat.json`, keeping only strings
/// (`asStringArray`).
pub(crate) fn string_list(config: &Value, field: &str) -> Vec<String> {
    config[field]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

/// Every allowed npub not yet in `greeted`, in allowlist order.
pub(crate) fn pending_npubs(allowed: &[String], greeted: &[String]) -> Vec<String> {
    allowed
        .iter()
        .filter(|npub| !greeted.iter().any(|done| done == *npub))
        .cloned()
        .collect()
}

/// Durably record that `npub` has been greeted by appending it to the
/// persona's `phantomchat.json` `greeted` list (no-op when already present).
pub(crate) fn record_greeted(persona_dir: &Path, npub: &str) -> io::Result<()> {
    let path = persona_dir.join("phantomchat.json");
    let mut config: serde_json::Map<String, Value> =
        serde_json::from_slice(&std::fs::read(&path)?)?;
    let mut greeted: Vec<Value> = config
        .get("greeted")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !greeted.iter().any(|done| done.as_str() == Some(npub)) {
        greeted.push(Value::String(npub.to_owned()));
    }
    config.insert("greeted".into(), Value::Array(greeted));

    let mut pending = tempfile::NamedTempFile::new_in(persona_dir)?;
    serde_json::to_writer_pretty(pending.as_file_mut(), &config)?;
    pending.write_all(b"\n")?;
    pending.as_file().sync_all()?;
    pending.persist(path)?;
    Ok(())
}

/// One harness turn producing the onboarding greeting in the persona's voice.
/// Never panics or throws: any failure returns `FALLBACK_GREETING`.
pub(crate) struct GreetingHarness<'a> {
    pub harnesses: &'a [Arc<dyn Harness>],
    pub persona: &'a str,
    pub agent_dir: &'a Path,
    pub idle_timeout_ms: u64,
    pub hard_timeout_ms: Option<u64>,
    pub tool_timeout_ms: Option<u64>,
    pub thinking_timeout_ms: Option<u64>,
    pub startup_timeout_ms: Option<u64>,
}

pub(crate) fn resolve_greeting(input: &GreetingHarness<'_>, signal: &AbortSignal) -> String {
    if signal.is_aborted() {
        return FALLBACK_GREETING.to_owned();
    }
    let conversation = format!("phantomchat-greet:{}", input.persona);
    let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| {
        let persona = crate::persona::load(input.agent_dir).map_err(|_| "load persona")?;
        let ctx = crate::persona::prompt::ChannelContext {
            channel: "phantomchat".into(),
            conversation_id: conversation.clone(),
            sender_name: None,
            detail: None,
            timestamp_ms: crate::js::now_ms(),
            trusted: true,
        };
        let system_prompt = crate::persona::prompt::build_system_prompt(
            &persona,
            &ctx,
            &crate::persona::prompt::TurnMemory::default(),
            &crate::persona::prompt::Runtime {
                version: crate::version::VERSION,
                platform: crate::persona::prompt::current_platform(),
            },
        );
        let request = HarnessRequest {
            system_prompt,
            user_message: GREETING_PROMPT.to_owned(),
            persona: Some(input.persona.to_owned()),
            conversation: Some(conversation),
            working_dir: Some(input.agent_dir.to_path_buf()),
            trusted: true,
            idle_timeout_ms: input.idle_timeout_ms,
            hard_timeout_ms: input.hard_timeout_ms,
            tool_timeout_ms: input.tool_timeout_ms,
            thinking_timeout_ms: input.thinking_timeout_ms,
            startup_timeout_ms: input.startup_timeout_ms,
            signal: Some(signal.clone()),
            ..HarnessRequest::default()
        };
        let mut text = String::new();
        for chunk in run_with_fallback(
            input.harnesses,
            &request,
            &RunWithFallbackOptions::default(),
        ) {
            match chunk {
                HarnessChunk::Text(delta) => text.push_str(&delta),
                HarnessChunk::Done { final_text, .. } => text = final_text,
                HarnessChunk::Error(error) => return Err(error.error),
                _ => {}
            }
        }
        let trimmed = crate::js::trim(&text);
        if trimmed.is_empty() {
            return Err("empty greeting".into());
        }
        Ok(trimmed.to_owned())
    }));
    match outcome {
        Ok(Ok(greeting)) => greeting,
        Ok(Err(error)) => {
            crate::log::emit(
                crate::log::Level::Warn,
                &format!(
                    "phantomchat[{}]: greeting generation failed — using fallback",
                    input.persona
                ),
                &[("error", serde_json::json!(error))],
            );
            FALLBACK_GREETING.to_owned()
        }
        Err(_) => {
            crate::log::emit(
                crate::log::Level::Warn,
                &format!(
                    "phantomchat[{}]: greeting generation panicked — using fallback",
                    input.persona
                ),
                &[],
            );
            FALLBACK_GREETING.to_owned()
        }
    }
}

/// The npubs greeted and the npubs left un-recorded for the next pass.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct GreetOutcome {
    pub greeted: Vec<String>,
    pub failed: Vec<String>,
}

/// Send `greeting` to every npub in `allowed_npubs` not already in
/// `greeted_npubs`, recording each success with `record_greeted` as it goes.
/// A npub that fails to decode or send stays un-recorded so the next restart
/// retries it. Best-effort: one bad npub never aborts the rest.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn greet_pending_npubs(
    persona: &str,
    persona_dir: &Path,
    keys: Keys,
    relays: &[String],
    direct: Option<P2pLink>,
    allowed_npubs: &[String],
    greeted_npubs: &[String],
    greeting: &str,
    effective: AbortSignal,
    mut out: Option<&mut dyn Write>,
    mut err: Option<&mut dyn Write>,
) -> GreetOutcome {
    let pending = pending_npubs(allowed_npubs, greeted_npubs);
    let mut outcome = GreetOutcome::default();
    if pending.is_empty() {
        return outcome;
    }
    if effective.is_aborted() {
        outcome.failed = pending;
        return outcome;
    }
    let mut pool =
        match OutboundRelayPool::new(relays.to_vec(), keys.clone(), ReadbackTiming::default()) {
            Ok(pool) => pool,
            Err(error) => {
                crate::log::emit(
                    crate::log::Level::Warn,
                    &format!("phantomchat[{persona}]: greeting relay pool failed"),
                    &[("error", serde_json::json!(format!("{error:?}")))],
                );
                outcome.failed = pending;
                return outcome;
            }
        };

    if let Some(link) = direct {
        pool.set_direct(link);
    }

    for npub in pending {
        let Some(hex) = crate::persona::decode_npub_to_hex(&npub) else {
            crate::log::emit(
                crate::log::Level::Warn,
                &format!("phantomchat[{persona}]: skipping un-decodable npub"),
                &[("npub", serde_json::json!(npub))],
            );
            outcome.failed.push(npub);
            continue;
        };
        if let Err(error) = send_greeting(&mut pool, &keys, &hex, greeting, &effective).await {
            if let Some(sink) = err.as_deref_mut() {
                let _ = writeln!(
                    sink,
                    "  [phantomchat:{persona}] greeting send failed for {npub} — will retry next start"
                );
            }
            crate::log::emit(
                crate::log::Level::Warn,
                &format!("phantomchat[{persona}]: greeting send failed"),
                &[
                    ("npub", serde_json::json!(npub)),
                    ("error", serde_json::json!(error)),
                ],
            );
            outcome.failed.push(npub);
            continue;
        }
        // Sent successfully → record it. A persist failure is non-fatal: the
        // worst case is one duplicate greeting on the next restart, never a
        // missed onboarding, so the npub still counts as greeted this pass.
        if let Err(error) = record_greeted(persona_dir, &npub) {
            crate::log::emit(
                crate::log::Level::Warn,
                &format!("phantomchat[{persona}]: greeted but failed to persist marker"),
                &[
                    ("npub", serde_json::json!(npub)),
                    ("error", serde_json::json!(error.to_string())),
                ],
            );
        }
        if let Some(sink) = out.as_deref_mut() {
            let _ = writeln!(sink, "  [phantomchat:{persona}] greeted {npub}");
        }
        outcome.greeted.push(npub);
    }
    pool.finish_retries().await;
    pool.close().await;
    outcome
}

/// Wrap `text` to `recipient_hex` and publish it through the pass's pool.
async fn send_greeting(
    pool: &mut OutboundRelayPool,
    keys: &Keys,
    recipient_hex: &str,
    text: &str,
    effective: &AbortSignal,
) -> Result<(), String> {
    let recipient = nostr::PublicKey::from_hex(recipient_hex).map_err(|e| e.to_string())?;
    let v2 = V2Context::new(keys.clone());
    let (event, rumor) = v2
        .wrap(&recipient, text, None, crate::js::now_ms() as u64)
        .map_err(|e| format!("{e:?}"))?;
    let event_id = event.id.to_hex();
    let accepted = pool
        .publish_message(event, effective.clone(), Resend::dm(v2, recipient, rumor))
        .await
        .map_err(|e| format!("{e:?}"))?;
    let reports = pool.flush().await.map_err(|e| format!("{e:?}"))?;
    let any_accept = accepted || reports.iter().any(|report| !report.accepted.is_empty());
    if !any_accept {
        crate::log::emit(
            crate::log::Level::Warn,
            "phantomchat: greeting publish failed on all relays",
            &[
                ("relays", serde_json::json!(0)),
                ("eventId", serde_json::json!(event_id)),
            ],
        );
        return Err("no relay accepted".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NPUB_A: &str = "npub1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqq";
    const NPUB_B: &str = "npub1yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy";

    #[test]
    fn pending_npubs_keeps_allowlist_order_and_skips_greeted() {
        let allowed = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let greeted = vec!["b".to_string()];
        assert_eq!(pending_npubs(&allowed, &greeted), vec!["a", "c"]);
        assert!(pending_npubs(&allowed, &allowed).is_empty());
    }

    #[test]
    fn string_list_keeps_only_strings() {
        let config = serde_json::json!({ "allowed_npubs": ["npub1a", 42, null, "npub1b"] });
        assert_eq!(
            string_list(&config, "allowed_npubs"),
            vec!["npub1a", "npub1b"]
        );
        assert!(string_list(&config, "greeted").is_empty());
    }

    #[test]
    fn record_greeted_appends_once_and_keeps_other_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("phantomchat.json");
        std::fs::write(
            &path,
            serde_json::json!({ "nsec": "nsec1x", "allowed_npubs": ["npub1a"], "tofu": true })
                .to_string(),
        )
        .unwrap();
        record_greeted(dir.path(), "npub1a").unwrap();
        record_greeted(dir.path(), "npub1a").unwrap();
        let stored: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(stored["greeted"], serde_json::json!(["npub1a"]));
        assert_eq!(stored["nsec"], "nsec1x");
        assert_eq!(stored["allowed_npubs"], serde_json::json!(["npub1a"]));
        assert_eq!(stored["tofu"], true);
    }

    #[test]
    fn record_greeted_requires_an_existing_config() {
        let dir = tempfile::tempdir().unwrap();
        assert!(record_greeted(dir.path(), "npub1a").is_err());
        assert!(!dir.path().join("phantomchat.json").exists());
    }

    #[test]
    fn undecodable_npub_is_left_pending_without_opening_a_socket() {
        let dir = tempfile::tempdir().unwrap();
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                let keys = Keys::generate();
                let mut out = Vec::new();
                let mut err = Vec::new();
                let outcome = greet_pending_npubs(
                    "kai",
                    dir.path(),
                    keys,
                    &[],
                    None,
                    &["not-an-npub".to_string(), NPUB_A.to_string()],
                    &[NPUB_A.to_string()],
                    FALLBACK_GREETING,
                    AbortSignal::new(),
                    Some(&mut out),
                    Some(&mut err),
                )
                .await;
                assert_eq!(outcome.greeted, Vec::<String>::new());
                assert_eq!(outcome.failed, vec!["not-an-npub"]);
            });
    }

    #[test]
    fn nothing_pending_touches_no_relay_and_returns_empty() {
        let dir = tempfile::tempdir().unwrap();
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                let outcome = greet_pending_npubs(
                    "kai",
                    dir.path(),
                    Keys::generate(),
                    &[],
                    None,
                    &[NPUB_B.to_string()],
                    &[NPUB_B.to_string()],
                    FALLBACK_GREETING,
                    AbortSignal::new(),
                    None,
                    None,
                )
                .await;
                assert_eq!(outcome, GreetOutcome::default());
            });
    }

    #[test]
    fn an_aborted_daemon_leaves_every_pending_npub_for_the_next_start() {
        let dir = tempfile::tempdir().unwrap();
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                let signal = AbortSignal::new();
                signal.abort_with_reason("shutdown");
                let outcome = greet_pending_npubs(
                    "kai",
                    dir.path(),
                    Keys::generate(),
                    &[],
                    None,
                    &[NPUB_A.to_string()],
                    &[],
                    FALLBACK_GREETING,
                    signal,
                    None,
                    None,
                )
                .await;
                assert!(outcome.greeted.is_empty());
                assert_eq!(outcome.failed, vec![NPUB_A]);
                assert!(!dir.path().join("phantomchat.json").exists());
            });
    }
}

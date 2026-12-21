//! The conversation-turn continuity indexer (src/orchestrator/turnIndexer.ts).
//!
//! Runs after interactive turns and from the heartbeat sweep: backfills the
//! raw turns since the last successful index point into the search index —
//! FTS rows always, vectors when an embedder is configured — and repairs
//! turns whose embedding failed at index time.
//!
//! Hot-path invariant: never throw back into the caller. Indexing improves
//! recall; a failure must not break chat. Every function here answers an
//! empty/zero result (or `None`) instead of an error when a query fails,
//! exactly where TypeScript catches and logs.

use super::api::TurnStore;
use super::config::Space;
use super::embed_job::{len_utf16, sha256, slice_utf16, Embedder};
use super::index_write::{open as open_index, render_turn_for_index, turn_path};
use std::path::Path;
use std::time::UNIX_EPOCH;

/// `TurnIndexingSettings` (src/config.ts).
#[derive(Debug, Clone, PartialEq)]
pub struct TurnIndexingSettings {
    pub enabled: bool,
    /// Trigger when at least this many new user turns have accrued.
    pub interval: i64,
    /// Max raw turn rows read from memory in one SQLite page.
    pub batch_size: usize,
    /// Time-based safety net, in hours (0 disables it).
    pub flush_after_hours: f64,
    /// Self-healing budget for turns with no vector.
    pub repair_batch_size: i64,
}

impl Default for TurnIndexingSettings {
    fn default() -> Self {
        TurnIndexingSettings {
            enabled: true,
            interval: 3,
            batch_size: 200,
            flush_after_hours: 0.5,
            repair_batch_size: 32,
        }
    }
}

/// `config.retrieval` (raw TOML/JSON as the engine holds it) + environment →
/// the `TurnIndexingSettings` `makeTurnIndexer` reads
/// (src/orchestrator/turnIndexer.ts).
///
/// TypeScript always calls the factory with a *resolved* `config.retrieval`
/// (`buildRetrievalConfig`: env ?? TOML ?? `DEFAULT_RETRIEVAL`), where
/// `DEFAULT_RETRIEVAL.enabled` and `DEFAULT_TURN_INDEXING.enabled` are both
/// `true` — an absent `[retrieval]` table therefore means turn indexing is ON,
/// not off. This helper resolves the same way (env > table > default) and
/// returns `None` only when retrieval or turn indexing resolves to disabled.
///
/// Values are clamped exactly as `buildRetrievalConfig` /
/// `buildTurnIndexingConfig` clamp them, so an un-clamped raw table cannot
/// slip past the resolved-config expectations. The TOML `turn_indexing`
/// spelling and snake_case keys are accepted alongside the resolved
/// camelCase ones.
pub fn turn_indexing_from_retrieval(
    retrieval: Option<&serde_json::Value>,
) -> Option<TurnIndexingSettings> {
    turn_indexing_from_retrieval_with(retrieval, |k| std::env::var(k).ok())
}

/// The pure half of `turn_indexing_from_retrieval` (env reader injected for
/// tests).
pub fn turn_indexing_from_retrieval_with(
    retrieval: Option<&serde_json::Value>,
    env: impl Fn(&str) -> Option<String>,
) -> Option<TurnIndexingSettings> {
    let d = TurnIndexingSettings::default();
    // buildRetrievalConfig: PHANTOMBOT_RETRIEVAL_ENABLED ?? toml.enabled ?? true.
    let retrieval_enabled = env("PHANTOMBOT_RETRIEVAL_ENABLED")
        .as_deref()
        .and_then(parse_bool_str)
        .or_else(|| retrieval.and_then(|r| json_bool(r.get("enabled"))))
        .unwrap_or(true);
    if !retrieval_enabled {
        return None;
    }
    let ti = retrieval
        .and_then(|r| r.get("turnIndexing"))
        .or_else(|| retrieval.and_then(|r| r.get("turn_indexing")));
    // buildTurnIndexingConfig: PHANTOMBOT_RETRIEVAL_TURN_INDEXING_ENABLED ??
    // toml.enabled ?? true.
    let ti_enabled = env("PHANTOMBOT_RETRIEVAL_TURN_INDEXING_ENABLED")
        .as_deref()
        .and_then(parse_bool_str)
        .or_else(|| ti.and_then(|t| json_bool(t.get("enabled"))))
        .unwrap_or(d.enabled);
    if !ti_enabled {
        return None;
    }
    let env_int = |k: &str| env(k).as_deref().and_then(int_from_str);
    let env_num = |k: &str| env(k).as_deref().and_then(num_from_str);
    let interval = env_int("PHANTOMBOT_RETRIEVAL_TURN_INDEXING_INTERVAL")
        .or_else(|| ti.and_then(|t| json_int(t.get("interval"))))
        .unwrap_or(d.interval)
        .clamp(1, 10_000);
    let batch_size = env_int("PHANTOMBOT_RETRIEVAL_TURN_INDEXING_BATCH_SIZE")
        .or_else(|| ti.and_then(|t| json_int(t.get("batchSize").or_else(|| t.get("batch_size")))))
        .unwrap_or(d.batch_size as i64)
        .clamp(1, 5_000) as usize;
    let flush_after_hours = env_num("PHANTOMBOT_RETRIEVAL_TURN_INDEXING_FLUSH_AFTER_HOURS")
        .or_else(|| {
            ti.and_then(|t| {
                json_number(
                    t.get("flushAfterHours")
                        .or_else(|| t.get("flush_after_hours")),
                )
            })
        })
        .unwrap_or(d.flush_after_hours)
        .clamp(0.0, 8_760.0);
    let repair_batch_size = env_int("PHANTOMBOT_RETRIEVAL_TURN_INDEXING_REPAIR_BATCH_SIZE")
        .or_else(|| {
            ti.and_then(|t| {
                json_int(
                    t.get("repairBatchSize")
                        .or_else(|| t.get("repair_batch_size")),
                )
            })
        })
        .unwrap_or(d.repair_batch_size)
        .clamp(0, 1_000);
    Some(TurnIndexingSettings {
        enabled: true,
        interval,
        batch_size,
        flush_after_hours,
        repair_batch_size,
    })
}

/// `asBool` (src/config.ts) on a string.
fn parse_bool_str(s: &str) -> Option<bool> {
    match crate::js::trim(s).to_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// `asBool` (src/config.ts) on a JSON value.
pub(crate) fn json_bool(v: Option<&serde_json::Value>) -> Option<bool> {
    match v? {
        serde_json::Value::Bool(b) => Some(*b),
        serde_json::Value::String(s) => parse_bool_str(s),
        _ => None,
    }
}

/// JS `Number(s)` for a string, kept only when finite (`asNumber`/`asInt`).
fn num_from_str(s: &str) -> Option<f64> {
    let t = crate::js::trim(s);
    if t.is_empty() {
        return Some(0.0);
    }
    t.parse::<f64>().ok().filter(|f| f.is_finite())
}

/// `asInt` on a string: `Math.floor(Number(s))`.
fn int_from_str(s: &str) -> Option<i64> {
    let n = num_from_str(s)?.floor();
    (n.abs() < 9.0e15).then_some(n as i64)
}

/// JS `Number(v)` for a JSON string/number, kept only when finite
/// (`asNumber`/`asInt` in src/config.ts).
pub(crate) fn json_number(v: Option<&serde_json::Value>) -> Option<f64> {
    match v? {
        serde_json::Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        serde_json::Value::String(s) => num_from_str(s),
        _ => None,
    }
}

/// `asInt`: `Math.floor(Number(v))`, `None` when not finite.
pub(crate) fn json_int(v: Option<&serde_json::Value>) -> Option<i64> {
    let n = json_number(v)?.floor();
    (n.abs() < 9.0e15).then_some(n as i64)
}

#[derive(Debug, Clone, PartialEq)]
pub struct IndexConversationTurnsResult {
    pub triggered: bool,
    pub indexed: i64,
    pub embedded: i64,
    /// Embeddings reused unchanged (text_sha match) — no API call made.
    pub reused: i64,
    pub embedding_failures: i64,
    pub user_turns: i64,
    pub previous_user_turns_indexed: i64,
    pub last_turn_id: i64,
}

pub struct IndexConversationTurnsInput<'a> {
    pub persona: &'a str,
    pub conversation: &'a str,
    pub memory: &'a dyn TurnStore,
    pub settings: &'a TurnIndexingSettings,
    /// The persona's search index (`memoryIndexPath(persona)`).
    pub index_path: &'a Path,
    /// Force a flush of any unindexed tail (`memory index --turns`).
    pub force: bool,
    pub embedder: Option<&'a dyn Embedder>,
    /// `input.embedder?.space ?? embeddingSpaceForConfig(config.embeddings)`.
    pub space: Option<&'a Space>,
    /// `turnEmbedMaxChars(config)`.
    pub turn_embed_max_chars: i64,
    /// `Date.now()`.
    pub now_ms: i64,
}

/// `indexConversationTurnsIfDue`. `None` where TypeScript answers
/// `undefined`: indexing off, or a failure anywhere (logged and swallowed).
pub fn index_conversation_turns_if_due(
    input: &IndexConversationTurnsInput,
) -> Option<IndexConversationTurnsResult> {
    if !input.settings.enabled {
        return None;
    }
    let persona = input.persona;
    let conversation = input.conversation;
    let user_turns = input.memory.count_user_turns(persona, conversation).ok()?;
    let ix = open_index(input.index_path).ok()?;
    let state = ix.turn_index_state(persona, conversation).ok()?;
    let previous_user_turns_indexed = state.as_ref().map(|s| s.user_turns_indexed).unwrap_or(0);
    let last_turn_id = state.as_ref().map(|s| s.last_turn_id).unwrap_or(0);

    // Primary trigger: enough new user turns have accrued (the batch).
    let mut due = user_turns - previous_user_turns_indexed >= input.settings.interval;

    // Secondary triggers — only consulted when the count batch hasn't fired.
    if !due && (input.force || input.settings.flush_after_hours > 0.0) {
        let head = input
            .memory
            .turns_after_id(persona, conversation, last_turn_id, Some(1))
            .ok()?;
        if let Some(first) = head.first() {
            if input.force {
                due = true;
            } else {
                let created_ms = first
                    .created_at
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0);
                let age_ms = input.now_ms - created_ms;
                if age_ms as f64 >= input.settings.flush_after_hours * 3_600_000.0 {
                    due = true;
                }
            }
        }
    }

    if !due {
        return Some(IndexConversationTurnsResult {
            triggered: false,
            indexed: 0,
            embedded: 0,
            reused: 0,
            embedding_failures: 0,
            user_turns,
            previous_user_turns_indexed,
            last_turn_id,
        });
    }

    let embedder = input.embedder;
    let space = input.space;
    let mut after_id = last_turn_id;
    let mut indexed = 0i64;
    let mut embedded = 0i64;
    let mut reused = 0i64;
    let mut embedding_failures = 0i64;

    loop {
        let turns = input
            .memory
            .turns_after_id(
                persona,
                conversation,
                after_id,
                Some(input.settings.batch_size),
            )
            .ok()?;
        if turns.is_empty() {
            break;
        }
        for turn in &turns {
            // QUARANTINED turn (embeddable=0): skip indexing AND embedding,
            // but still advance the cursor past it.
            if !turn.embeddable {
                indexed += 1;
                after_id = turn.id;
                continue;
            }
            let text = render_turn_for_index(turn);
            let text_sha = sha256(&text);
            let path = turn_path(&turn.persona, &turn.conversation, turn.id);
            let have_sha = ix.turn_embedding_sha(&path, space).ok()?;
            let max_chars = input.turn_embed_max_chars;
            let embed_text = if len_utf16(&text) > max_chars {
                slice_utf16(&text, max_chars)
            } else {
                text.clone()
            };
            let unchanged = have_sha.as_deref() == Some(text_sha.as_str());
            let vec = match embedder {
                Some(e) if !unchanged => embed_turn(e, &embed_text),
                _ => None,
            };
            if vec.is_some() {
                embedded += 1;
            } else if embedder.is_some() && !unchanged {
                embedding_failures += 1;
            } else if embedder.is_some() && unchanged {
                reused += 1;
            }
            ix.upsert_turn(
                turn,
                vec.as_ref().map(|v| (v.as_slice(), text_sha.as_str())),
                space,
            )
            .ok()?;
            indexed += 1;
            after_id = turn.id;
        }
        if turns.len() < input.settings.batch_size {
            break;
        }
    }

    ix.update_turn_index_state(persona, conversation, after_id, user_turns)
        .ok()?;

    Some(IndexConversationTurnsResult {
        triggered: true,
        indexed,
        embedded,
        reused,
        embedding_failures,
        user_turns,
        previous_user_turns_indexed,
        last_turn_id: after_id,
    })
}

/// `embedTurn`: one turn's text through the embedder. A failure leaves the
/// turn lexical-only; it is counted, not thrown.
fn embed_turn(embedder: &dyn Embedder, text: &str) -> Option<Vec<f32>> {
    embedder.embed(text).ok()
}

pub struct FlushDueConversationsInput<'a> {
    pub persona: &'a str,
    pub memory: &'a dyn TurnStore,
    pub settings: &'a TurnIndexingSettings,
    pub index_path: &'a Path,
    pub force: bool,
    pub embedder: Option<&'a dyn Embedder>,
    pub space: Option<&'a Space>,
    pub turn_embed_max_chars: i64,
    pub now_ms: i64,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct FlushDueConversationsResult {
    pub conversations: i64,
    pub triggered: i64,
    pub indexed: i64,
    pub embedded: i64,
    pub embedding_failures: i64,
    pub repaired: i64,
    pub repair_failures: i64,
    pub quarantined: i64,
}

/// `flushDueConversationTurns`: sweep every conversation for one persona and
/// flush any tail that is due, then repair missing vectors once. Never
/// throws.
pub fn flush_due_conversation_turns(
    input: &FlushDueConversationsInput,
) -> FlushDueConversationsResult {
    let mut summary = FlushDueConversationsResult::default();
    if !input.settings.enabled {
        return summary;
    }
    let conversations = match input.memory.list_conversations(input.persona) {
        Ok(c) => c,
        Err(_) => return summary,
    };
    summary.conversations = conversations.len() as i64;
    for conversation in &conversations {
        let r = index_conversation_turns_if_due(&IndexConversationTurnsInput {
            persona: input.persona,
            conversation,
            memory: input.memory,
            settings: input.settings,
            index_path: input.index_path,
            force: input.force,
            embedder: input.embedder,
            space: input.space,
            turn_embed_max_chars: input.turn_embed_max_chars,
            now_ms: input.now_ms,
        });
        if let Some(r) = r {
            if r.triggered {
                summary.triggered += 1;
                summary.indexed += r.indexed;
                summary.embedded += r.embedded;
                summary.embedding_failures += r.embedding_failures;
            }
        }
    }
    let repair = repair_missing_turn_embeddings(&RepairMissingTurnEmbeddingsInput {
        persona: input.persona,
        settings: input.settings,
        index_path: input.index_path,
        embedder: input.embedder,
        space: input.space,
        turn_embed_max_chars: input.turn_embed_max_chars,
    });
    summary.repaired = repair.repaired;
    summary.repair_failures = repair.failures;
    summary.quarantined = repair.quarantined;
    summary
}

pub struct RepairMissingTurnEmbeddingsInput<'a> {
    pub persona: &'a str,
    pub settings: &'a TurnIndexingSettings,
    pub index_path: &'a Path,
    pub embedder: Option<&'a dyn Embedder>,
    pub space: Option<&'a Space>,
    pub turn_embed_max_chars: i64,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct RepairMissingTurnEmbeddingsResult {
    pub repaired: i64,
    pub failures: i64,
    pub quarantined: i64,
}

/// How many consecutive repair failures before we assume the provider is
/// down.
const REPAIR_GIVE_UP_AFTER_CONSECUTIVE_FAILURES: i64 = 3;

/// `repairMissingTurnEmbeddings`: re-embed turns that are in the FTS index
/// but have no vector. Bounded by `repair_batch_size`, idempotent, and a
/// content rejection is quarantined instead of retried forever.
pub fn repair_missing_turn_embeddings(
    input: &RepairMissingTurnEmbeddingsInput,
) -> RepairMissingTurnEmbeddingsResult {
    let mut result = RepairMissingTurnEmbeddingsResult::default();
    if !input.settings.enabled || input.settings.repair_batch_size <= 0 {
        return result;
    }
    let embedder = match input.embedder {
        Some(e) => e,
        None => return result,
    };
    let ix = match open_index(input.index_path) {
        Ok(ix) => ix,
        Err(_) => return result,
    };
    let stale = match ix.turns_missing_embeddings(
        input.persona,
        input.settings.repair_batch_size,
        input.space,
    ) {
        Ok(s) => s,
        Err(_) => return result,
    };
    if stale.is_empty() {
        return result;
    }
    let mut consecutive_failures = 0i64;
    for (path, content) in &stale {
        let max_chars = input.turn_embed_max_chars;
        let embed_text = if len_utf16(content) > max_chars {
            slice_utf16(content, max_chars)
        } else {
            content.to_string()
        };
        match embedder.embed(&embed_text) {
            Ok(values) => {
                if ix
                    .upsert_turn_embedding(path, &values, &sha256(&embed_text), input.space)
                    .is_err()
                {
                    return result;
                }
                result.repaired += 1;
                consecutive_failures = 0;
            }
            Err(error) => {
                result.failures += 1;
                consecutive_failures += 1;
                // A provider rejection of the content itself fails
                // identically on every retry: quarantine the turn so it
                // drops out of the missing-embedding scan.
                if is_content_rejection(Some(&error)) {
                    let _ = ix.quarantine_turn_embedding(path, input.space);
                    result.quarantined += 1;
                    continue;
                }
                if consecutive_failures >= REPAIR_GIVE_UP_AFTER_CONSECUTIVE_FAILURES {
                    break;
                }
            }
        }
    }
    result
}

/// `TURN_EMBED_FALLBACK_MAX_CHARS` (turnIndexer.ts).
pub const TURN_EMBED_FALLBACK_MAX_CHARS: i64 = 12_000;

/// `turnEmbedMaxChars`: the resolved note/KB chunk budget, or a generous
/// static cap when no budget resolves (provider none).
pub fn turn_embed_max_chars(chunk_chars: Option<i64>) -> i64 {
    match chunk_chars {
        Some(v) if v > 0 => v,
        _ => TURN_EMBED_FALLBACK_MAX_CHARS,
    }
}

/// `isContentRejection`: does this embedder error mean the CONTENT was
/// rejected as opposed to a transient transport/provider problem?
pub fn is_content_rejection(error: Option<&str>) -> bool {
    let e = match error {
        Some(e) if !e.is_empty() => e.to_lowercase(),
        _ => return false,
    };
    let status = has_http_status(&e);
    let phrasing = [
        "maximum context length",
        "too large",
        "too long",
        "exceeds",
        "invalid 'input'",
        "invalid input",
        "input is invalid",
    ]
    .iter()
    .any(|p| e.contains(p));
    status && phrasing
}

/// `/\bhttp (400|413|422)\b/` — a word boundary before `http`, then the
/// status, then a word boundary (so `http 4001` and `xhttp 400` do not
/// count).
fn has_http_status(lower: &str) -> bool {
    let bytes = lower.as_bytes();
    let mut from = 0usize;
    while let Some(rel) = bytes[from..].windows(5).position(|w| w == b"http ") {
        let at = from + rel;
        let before_ok = at == 0 || !is_word_byte(bytes[at - 1]);
        let after = at + 5;
        if before_ok {
            for code in ["400", "413", "422"] {
                let end = after + code.len();
                // Compare BYTES: `after`/`end` can land mid-character on a
                // non-ASCII error string, where `&lower[..]` would panic.
                if bytes.len() >= end
                    && &bytes[after..end] == code.as_bytes()
                    && (end == bytes.len() || !is_word_byte(bytes[end]))
                {
                    return true;
                }
            }
        }
        from = at + 1;
    }
    false
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

#[cfg(test)]
#[path = "turn_index_tests.rs"]
mod tests;

//! Inbound message ledger (`src/memory/messageLedger.ts`), ported for R1 (#861).
//!
//! The ledger maps a message id to WHERE the message landed, never to WHAT it
//! said: sender, conversation key, the SHA-256 and UTF-16 length of the exact
//! text block, the inbox path of an attachment, the newest turn id of the
//! conversation when the row was written (`after_turn_id`) and the arrival
//! time. On a delete, [`redact_inbound_message`] scans the user turns of that
//! conversation written after the message arrived and replaces the FIRST
//! whole-line block whose hash matches in the FIRST turn that holds one.
//!
//! The work outside the database (the search-index row, the inbox file) is
//! recorded in `redaction_cleanup` in the SAME IMMEDIATE transaction that
//! redacts the turn and drops the ledger rows, so a transient index or file
//! failure is retried by [`list_redaction_cleanup`] rather than lost.

use std::collections::BTreeMap;

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use sha2::{Digest, Sha256};

use super::api::Result;
use crate::js;

/// Ledger rows live this long. A delete for an older message is a no-op.
pub const LEDGER_RETENTION_DAYS: i64 = 90;
/// Tombstones only need to outlive a queued or running turn.
pub const TOMBSTONE_RETENTION_DAYS: i64 = 7;
/// Upper bound on the user turns scanned per delete.
const MAX_TURNS_SCANNED: i64 = 500;
/// A turn text longer than this is not scanned (a pathological row).
const MAX_TURN_CHARS_SCANNED: usize = 2_000_000;
/// What a deleted message block reads as afterwards.
pub const DELETED_PLACEHOLDER: &str = "[message deleted by the sender]";

/// The two forms one message can take inside a persisted user turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LedgerKind {
    /// The message's own block in the turn it woke.
    Turn,
    /// Its one-line catch-up line in a later turn.
    Context,
}

impl LedgerKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            LedgerKind::Turn => "turn",
            LedgerKind::Context => "context",
        }
    }
}

/// `RecordInboundMessageInput`.
#[derive(Debug, Clone)]
pub struct RecordInboundMessageInput<'a> {
    pub persona: &'a str,
    /// Channel sender id; lowercased on write. Only this sender may delete.
    pub sender: &'a str,
    /// Every id the message is known by (app id, rumor id, absorbed ids).
    pub message_ids: Vec<String>,
    /// The turn conversation key, e.g. `phantomchat:<hex>`.
    pub conversation: &'a str,
    /// The exact text block that goes into the user turn.
    pub text: &'a str,
    /// Which rendition `text` is (`None` = `Turn`).
    pub kind: Option<LedgerKind>,
    pub attachment_path: Option<&'a str>,
    /// `receivedAt`: epoch milliseconds (`None` = now).
    pub received_at_ms: Option<f64>,
}

/// `RedactInboundMessageInput`.
#[derive(Debug, Clone)]
pub struct RedactInboundMessageInput<'a> {
    pub persona: &'a str,
    pub sender: &'a str,
    pub message_id: &'a str,
    /// `deletedAt`: epoch milliseconds (`None` = now).
    pub deleted_at_ms: Option<f64>,
}

/// `RedactInboundMessageResult`.
#[derive(Debug, Clone, PartialEq)]
pub struct RedactInboundMessageResult {
    /// A ledger row existed for this sender + id.
    pub known: bool,
    /// Conversation the message landed in (when known).
    pub conversation: Option<String>,
    /// Turn ids whose text changed. Empty when the turn has not persisted yet.
    pub turn_ids: Vec<i64>,
    /// Durable facts dropped because they came from a redacted turn.
    pub facts_dropped: i64,
    /// Inbox file to remove (the caller deletes it; the store does no file I/O).
    pub attachment_path: Option<String>,
}

/// Cleanup still owed after a redaction: index rows to rewrite, files to remove.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RedactionCleanup {
    pub turn_ids: Vec<i64>,
    pub files: Vec<String>,
}

/// The generation each owed row was read at. A redaction of an already-owed
/// turn bumps it, so clearing with the generation a drain processed leaves
/// newer work in place.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RedactionCleanupGen {
    pub turns: BTreeMap<i64, i64>,
    pub files: BTreeMap<String, i64>,
}

/// Hex SHA-256 of a string's UTF-8 bytes.
pub fn sha256_hex(text: &str) -> String {
    let mut h = Sha256::new();
    h.update(text.as_bytes());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn utf16_units(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

/// `cleanIds`: trimmed, non-empty, at most 256 UTF-16 units, deduplicated in
/// first-seen order.
fn clean_ids(ids: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for id in ids {
        let t = js::trim(id);
        let len = utf16_len(t);
        if len > 0 && len <= 256 && !out.iter().any(|x| x == t) {
            out.push(t.to_string());
        }
    }
    out
}

/// One key per message: a hash of its sorted ids (JavaScript's default sort
/// compares UTF-16 code units).
pub fn message_key_of(ids: &[String]) -> String {
    let mut sorted: Vec<&String> = ids.iter().collect();
    sorted.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    let joined = sorted
        .iter()
        .map(|s| s.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    sha256_hex(&joined)
}

/// `recordInboundMessage`.
pub fn record_inbound_message(
    db: &Connection,
    input: &RecordInboundMessageInput<'_>,
) -> Result<()> {
    let ids = clean_ids(&input.message_ids);
    if ids.is_empty() || input.text.is_empty() {
        return Ok(());
    }
    let now_ms = input.received_at_ms.unwrap_or_else(js::now_ms);
    let now = js::iso(now_ms);
    let sha = sha256_hex(input.text);
    let kind = input.kind.unwrap_or(LedgerKind::Turn);
    let key = message_key_of(&ids);
    let sender = input.sender.to_lowercase();
    let text_len = utf16_len(input.text) as i64;

    let tx = rusqlite::Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
    {
        let mut insert = tx.prepare(
            "INSERT INTO inbound_messages
               (persona, sender, message_id, kind, message_key, conversation, text_sha256, text_len,
                attachment_path, after_turn_id, received_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT (persona, sender, message_id, kind) DO UPDATE SET
               message_key     = excluded.message_key,
               conversation    = excluded.conversation,
               text_sha256     = excluded.text_sha256,
               text_len        = excluded.text_len,
               attachment_path = excluded.attachment_path,
               after_turn_id   = excluded.after_turn_id,
               received_at     = excluded.received_at",
        )?;
        // The message is not in any turn that exists now: it can only land in
        // a later one. A turn id, not a clock.
        let after: i64 = tx.query_row(
            "SELECT COALESCE(MAX(id), 0) AS id FROM turns WHERE persona = ? AND conversation = ?",
            params![input.persona, input.conversation],
            |r| r.get(0),
        )?;
        for id in &ids {
            insert.execute(params![
                input.persona,
                sender,
                id,
                kind.as_str(),
                key,
                input.conversation,
                sha,
                text_len,
                input.attachment_path,
                after,
                now,
            ])?;
        }
        tx.execute(
            "DELETE FROM inbound_messages WHERE persona = ? AND received_at < ?",
            params![
                input.persona,
                js::iso(now_ms - LEDGER_RETENTION_DAYS as f64 * 86_400_000.0)
            ],
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// Find every WHOLE-LINE `[start, end)` range in `text` whose content hashes
/// to `sha` and is `len` UTF-16 units long. Indices are UTF-16 offsets, the
/// unit JavaScript strings are measured in.
pub fn find_hashed_blocks(text: &str, sha: &str, len: usize) -> Vec<(usize, usize)> {
    let units = utf16_units(text);
    let n = units.len();
    let mut out: Vec<(usize, usize)> = Vec::new();
    if len == 0 || len > n || n > MAX_TURN_CHARS_SCANNED {
        return out;
    }
    let mut i = 0usize;
    while i + len <= n {
        let e = i + len;
        if (e == n || units[e] == b'\n' as u16)
            && sha256_hex(&String::from_utf16_lossy(&units[i..e])) == sha
        {
            out.push((i, e));
            i = e;
        }
        match units[i..].iter().position(|&u| u == b'\n' as u16) {
            Some(off) => i = i + off + 1,
            None => break,
        }
    }
    out
}

/// `t.slice(start, end)` semantics: UTF-16 offsets, replacement inserted
/// between the two halves.
fn replace_utf16_range(text: &str, start: usize, end: usize, replacement: &str) -> String {
    let units = utf16_units(text);
    let start = start.min(units.len());
    let end = end.min(units.len()).max(start);
    let mut out: Vec<u16> = Vec::with_capacity(units.len());
    out.extend_from_slice(&units[..start]);
    out.extend(replacement.encode_utf16());
    out.extend_from_slice(&units[end..]);
    String::from_utf16_lossy(&out)
}

struct LedgerRow {
    kind: String,
    key: String,
    conversation: String,
    sha: String,
    len: i64,
    att: Option<String>,
    after: i64,
}

/// `redactInboundMessage`: tombstone the delete, rewrite the first matching
/// whole-line block in the first user turn after the message's arrival, drop
/// the ledger rows of every redacted rendition, the durable facts of the
/// redacted turns, and record the owed cleanup.
pub fn redact_inbound_message(
    db: &Connection,
    input: &RedactInboundMessageInput<'_>,
) -> Result<RedactInboundMessageResult> {
    let sender = input.sender.to_lowercase();
    let now_ms = input.deleted_at_ms.unwrap_or_else(js::now_ms);
    let now = js::iso(now_ms);

    let tx = rusqlite::Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;

    // Tombstone first, whatever happens: a delete that arrives before the turn
    // persists must still be honoured once it does.
    tx.execute(
        "INSERT INTO deleted_messages (persona, sender, message_id, deleted_at)
         VALUES (?, ?, ?, ?)
         ON CONFLICT (persona, sender, message_id) DO UPDATE SET deleted_at = excluded.deleted_at",
        params![input.persona, sender, input.message_id, now],
    )?;
    tx.execute(
        "DELETE FROM deleted_messages WHERE persona = ? AND deleted_at < ?",
        params![
            input.persona,
            js::iso(now_ms - TOMBSTONE_RETENTION_DAYS as f64 * 86_400_000.0)
        ],
    )?;

    let rows: Vec<LedgerRow> = {
        let mut st = tx.prepare(
            "SELECT kind, message_key, conversation, text_sha256, text_len, attachment_path, after_turn_id
               FROM inbound_messages WHERE persona = ? AND sender = ? AND message_id = ?
              ORDER BY kind ASC",
        )?;
        let mapped = st.query_map(params![input.persona, sender, input.message_id], |r| {
            Ok(LedgerRow {
                kind: r.get(0)?,
                key: r.get(1)?,
                conversation: r.get(2)?,
                sha: r.get(3)?,
                len: r.get(4)?,
                att: r.get(5)?,
                after: r.get(6)?,
            })
        })?;
        mapped.collect::<rusqlite::Result<Vec<_>>>()?
    };

    if rows.is_empty() {
        tx.commit()?;
        return Ok(RedactInboundMessageResult {
            known: false,
            conversation: None,
            turn_ids: Vec::new(),
            facts_dropped: 0,
            attachment_path: None,
        });
    }

    let mut turn_ids: Vec<i64> = Vec::new();
    {
        let mut scan = tx.prepare(
            "SELECT id, text FROM turns
              WHERE persona = ? AND conversation = ? AND role = 'user' AND id > ?
              ORDER BY id ASC LIMIT ?",
        )?;
        let mut update = tx.prepare("UPDATE turns SET text = ? WHERE id = ?")?;
        let mut drop_rows = tx.prepare(
            "DELETE FROM inbound_messages
              WHERE persona = ? AND sender = ? AND message_key = ? AND kind = ?",
        )?;
        for row in &rows {
            let turns: Vec<(i64, String)> = scan
                .query_map(
                    params![
                        input.persona,
                        row.conversation,
                        row.after,
                        MAX_TURNS_SCANNED
                    ],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let len = usize::try_from(row.len).unwrap_or(0);
            for (id, text) in turns {
                let Some(&(b0, b1)) = find_hashed_blocks(&text, &row.sha, len).first() else {
                    continue;
                };
                let new_text = replace_utf16_range(&text, b0, b1, DELETED_PLACEHOLDER);
                update.execute(params![new_text, id])?;
                if !turn_ids.contains(&id) {
                    turn_ids.push(id);
                }
                // This rendition is gone, so its rows (every id of this
                // message) go too. An unmatched rendition keeps its rows: the
                // turn may still be queued or running.
                drop_rows.execute(params![input.persona, sender, row.key, row.kind])?;
                break;
            }
        }
    }

    let mut facts_dropped = 0i64;
    if !turn_ids.is_empty() {
        let marks = vec!["?"; turn_ids.len()].join(",");
        let sql =
            format!("DELETE FROM durable_facts WHERE persona = ? AND source_turn_id IN ({marks})");
        let mut values: Vec<rusqlite::types::Value> = Vec::with_capacity(turn_ids.len() + 1);
        values.push(rusqlite::types::Value::Text(input.persona.to_string()));
        for id in &turn_ids {
            values.push(rusqlite::types::Value::Integer(*id));
        }
        facts_dropped = tx.execute(&sql, rusqlite::params_from_iter(values))? as i64;
    }

    let att: Option<String> = rows.iter().find_map(|r| match &r.att {
        Some(a) if !a.is_empty() => Some(a.clone()),
        _ => None,
    });

    // The index row and the inbox file are cleaned outside this transaction:
    // record that work here, atomically with the redaction. A row already
    // owed is bumped to a new generation.
    {
        let mut pending = tx.prepare(
            "INSERT INTO redaction_cleanup (persona, kind, ref, created_at, gen)
             VALUES (?, ?, ?, ?, 1)
             ON CONFLICT (persona, kind, ref) DO UPDATE SET gen = gen + 1",
        )?;
        for id in &turn_ids {
            pending.execute(params![input.persona, "index", id.to_string(), now])?;
        }
        if let Some(a) = &att {
            pending.execute(params![input.persona, "file", a, now])?;
        }
    }
    tx.commit()?;

    Ok(RedactInboundMessageResult {
        known: true,
        conversation: Some(rows[0].conversation.clone()),
        turn_ids,
        facts_dropped,
        attachment_path: att,
    })
}

/// `isInboundMessageDeleted`: the first id (in cleaned order) with a tombstone.
pub fn is_inbound_message_deleted(
    db: &Connection,
    persona: &str,
    sender: &str,
    message_ids: &[String],
) -> Result<Option<String>> {
    let sender = sender.to_lowercase();
    let mut st = db.prepare(
        "SELECT 1 FROM deleted_messages WHERE persona = ? AND sender = ? AND message_id = ?",
    )?;
    for id in clean_ids(message_ids) {
        let hit: Option<i64> = st
            .query_row(params![persona, sender, id], |r| r.get(0))
            .optional()?;
        if hit.is_some() {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

/// `listRedactionCleanup`: the cleanup still owed, with the generation each
/// row was read at.
pub fn list_redaction_cleanup(
    db: &Connection,
    persona: &str,
) -> Result<(RedactionCleanup, RedactionCleanupGen)> {
    let mut out = RedactionCleanup::default();
    let mut gen_at = RedactionCleanupGen::default();
    let mut st = db.prepare(
        "SELECT kind, ref, gen FROM redaction_cleanup WHERE persona = ? ORDER BY created_at, ref",
    )?;
    let rows = st.query_map(params![persona], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })?;
    for row in rows {
        let (kind, ref_, gen) = row?;
        if kind == "index" {
            // `Number(ref)` then `Number.isInteger`.
            let parsed = js::trim(&ref_).parse::<f64>().ok();
            if let Some(n) = parsed.filter(|n| n.is_finite() && n.fract() == 0.0) {
                let id = n as i64;
                out.turn_ids.push(id);
                gen_at.turns.insert(id, gen);
            }
        } else if kind == "file" {
            out.files.push(ref_.clone());
            gen_at.files.insert(ref_, gen);
        }
    }
    Ok((out, gen_at))
}

/// `clearRedactionCleanup`: remove done cleanup rows. With `gen`, a row is
/// removed only if it is still at the generation that was processed.
pub fn clear_redaction_cleanup(
    db: &Connection,
    persona: &str,
    done: &RedactionCleanup,
    gen_at: Option<&RedactionCleanupGen>,
) -> Result<()> {
    let tx = rusqlite::Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
    {
        let mut del =
            tx.prepare("DELETE FROM redaction_cleanup WHERE persona = ? AND kind = ? AND ref = ?")?;
        let mut del_at = tx.prepare(
            "DELETE FROM redaction_cleanup WHERE persona = ? AND kind = ? AND ref = ? AND gen = ?",
        )?;
        for id in &done.turn_ids {
            match gen_at.and_then(|g| g.turns.get(id).copied()) {
                None => {
                    del.execute(params![persona, "index", id.to_string()])?;
                }
                Some(g) => {
                    del_at.execute(params![persona, "index", id.to_string(), g])?;
                }
            }
        }
        for f in &done.files {
            match gen_at.and_then(|g| g.files.get(f).copied()) {
                None => {
                    del.execute(params![persona, "file", f])?;
                }
                Some(g) => {
                    del_at.execute(params![persona, "file", f, g])?;
                }
            }
        }
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::store::SCHEMA_V1;

    /// An in-memory database built from the same v1 schema the engine ships.
    fn open_mem() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(SCHEMA_V1).unwrap();
        db
    }

    fn add_turn(db: &Connection, persona: &str, conversation: &str, role: &str, text: &str) -> i64 {
        db.execute(
            "INSERT INTO turns (persona, conversation, role, text, created_at)
             VALUES (?, ?, ?, ?, '2026-12-22T00:00:00.000Z')",
            params![persona, conversation, role, text],
        )
        .unwrap();
        db.last_insert_rowid()
    }

    fn record(db: &Connection, text: &str, ids: &[&str], conv: &str) {
        record_inbound_message(
            db,
            &RecordInboundMessageInput {
                persona: "robbie",
                sender: "Alice",
                message_ids: ids.iter().map(|s| s.to_string()).collect(),
                conversation: conv,
                text,
                kind: None,
                attachment_path: None,
                received_at_ms: Some(1_777_647_600_000.0),
            },
        )
        .unwrap();
    }

    #[test]
    fn sha256_hex_matches_node() {
        assert_eq!(
            sha256_hex("hello"),
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
    }

    #[test]
    fn record_writes_one_row_per_id_with_the_sender_lowercased() {
        let db = open_mem();
        record(&db, "hello there", &["m1", "m2"], "phantomchat:abc");
        let n: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM inbound_messages WHERE sender = 'alice' AND kind = 'turn'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 2);
        let len: i64 = db
            .query_row("SELECT text_len FROM inbound_messages LIMIT 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(len, 11);
    }

    #[test]
    fn record_is_a_no_op_without_ids_or_text() {
        let db = open_mem();
        record(&db, "", &["m1"], "c");
        record(&db, "hi", &[], "c");
        record(&db, "hi", &["   "], "c");
        let n: i64 = db
            .query_row("SELECT COUNT(*) FROM inbound_messages", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn after_turn_id_is_the_newest_turn_of_the_conversation() {
        let db = open_mem();
        let t1 = add_turn(&db, "robbie", "c", "user", "earlier");
        record(&db, "hi", &["m1"], "c");
        let after: i64 = db
            .query_row(
                "SELECT after_turn_id FROM inbound_messages WHERE message_id = 'm1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(after, t1);
    }

    #[test]
    fn find_hashed_blocks_only_matches_whole_lines() {
        let block = "secret token";
        let sha = sha256_hex(block);
        let len = utf16_len(block);
        assert_eq!(
            find_hashed_blocks("line one\nsecret token\nline two", &sha, len),
            vec![(9, 21)]
        );
        // Never inside a longer line.
        assert!(find_hashed_blocks("x secret token y", &sha, len).is_empty());
        // Twice in the same text, both found, in order.
        let two = "secret token\nsecret token";
        assert_eq!(find_hashed_blocks(two, &sha, len), vec![(0, 12), (13, 25)]);
    }

    #[test]
    fn find_hashed_blocks_handles_bounds() {
        let sha = sha256_hex("x");
        assert!(find_hashed_blocks("x", &sha, 0).is_empty());
        assert!(find_hashed_blocks("x", &sha, 5).is_empty());
        assert_eq!(find_hashed_blocks("x", &sha, 1), vec![(0, 1)]);
    }

    #[test]
    fn redact_rewrites_the_turn_and_drops_the_ledger_rows() {
        let db = open_mem();
        record(&db, "my token is xyz", &["m1"], "c");
        let t = add_turn(&db, "robbie", "c", "user", "hello\nmy token is xyz");
        let r = redact_inbound_message(
            &db,
            &RedactInboundMessageInput {
                persona: "robbie",
                sender: "alice",
                message_id: "m1",
                deleted_at_ms: Some(1_777_647_700_000.0),
            },
        )
        .unwrap();
        assert!(r.known);
        assert_eq!(r.conversation.as_deref(), Some("c"));
        assert_eq!(r.turn_ids, vec![t]);
        assert_eq!(r.facts_dropped, 0);
        let text: String = db
            .query_row("SELECT text FROM turns WHERE id = ?", params![t], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(text, format!("hello\n{DELETED_PLACEHOLDER}"));
        let left: i64 = db
            .query_row("SELECT COUNT(*) FROM inbound_messages", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 0);
    }

    #[test]
    fn redact_unknown_message_writes_only_the_tombstone() {
        let db = open_mem();
        let r = redact_inbound_message(
            &db,
            &RedactInboundMessageInput {
                persona: "robbie",
                sender: "alice",
                message_id: "nope",
                deleted_at_ms: Some(1_777_647_700_000.0),
            },
        )
        .unwrap();
        assert!(!r.known);
        assert!(r.turn_ids.is_empty());
        assert_eq!(r.facts_dropped, 0);
        assert!(
            is_inbound_message_deleted(&db, "robbie", "ALICE", &["nope".to_string()])
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn redact_leaves_rows_behind_when_the_turn_has_not_persisted_yet() {
        let db = open_mem();
        record(&db, "pending text", &["m1"], "c");
        let r = redact_inbound_message(
            &db,
            &RedactInboundMessageInput {
                persona: "robbie",
                sender: "alice",
                message_id: "m1",
                deleted_at_ms: Some(1_777_647_700_000.0),
            },
        )
        .unwrap();
        assert!(r.known);
        assert!(r.turn_ids.is_empty());
        let left: i64 = db
            .query_row("SELECT COUNT(*) FROM inbound_messages", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 1, "unmatched rendition keeps its rows");
    }

    #[test]
    fn redact_drops_durable_facts_and_records_cleanup() {
        let db = open_mem();
        record(&db, "the secret", &["m1"], "c");
        let t = add_turn(&db, "robbie", "c", "user", "the secret");
        db.execute(
            "INSERT INTO durable_facts (persona, conversation, fact, fact_norm, source_turn_id, created_at, last_seen_at)
             VALUES ('robbie', 'c', 'f', 'f', ?, 'x', 'x')",
            params![t],
        )
        .unwrap();
        let r = redact_inbound_message(
            &db,
            &RedactInboundMessageInput {
                persona: "robbie",
                sender: "alice",
                message_id: "m1",
                deleted_at_ms: Some(1_777_647_700_000.0),
            },
        )
        .unwrap();
        assert_eq!(r.turn_ids, vec![t]);
        assert_eq!(r.facts_dropped, 1);

        let (cleanup, gen_at) = list_redaction_cleanup(&db, "robbie").unwrap();
        assert_eq!(cleanup.turn_ids, vec![t]);
        assert_eq!(gen_at.turns.get(&t), Some(&1));

        clear_redaction_cleanup(&db, "robbie", &cleanup, Some(&gen_at)).unwrap();
        let (after, _) = list_redaction_cleanup(&db, "robbie").unwrap();
        assert!(after.turn_ids.is_empty());
    }

    #[test]
    fn a_second_redaction_bumps_the_generation_and_a_stale_clear_keeps_the_row() {
        let db = open_mem();
        record(&db, "first", &["m1"], "c");
        record(&db, "second", &["m2"], "c");
        let t = add_turn(&db, "robbie", "c", "user", "first\nsecond");
        let r1 = redact_inbound_message(
            &db,
            &RedactInboundMessageInput {
                persona: "robbie",
                sender: "alice",
                message_id: "m1",
                deleted_at_ms: Some(1_777_647_700_000.0),
            },
        )
        .unwrap();
        assert_eq!(r1.turn_ids, vec![t]);
        let (seen, gen_seen) = list_redaction_cleanup(&db, "robbie").unwrap();
        assert_eq!(gen_seen.turns.get(&t), Some(&1));
        // The second message in the SAME turn redacts it again: the owed row
        // is bumped to a new generation, so the first drain must not clear it.
        let r2 = redact_inbound_message(
            &db,
            &RedactInboundMessageInput {
                persona: "robbie",
                sender: "alice",
                message_id: "m2",
                deleted_at_ms: Some(1_777_647_700_001.0),
            },
        )
        .unwrap();
        assert_eq!(r2.turn_ids, vec![t]);
        clear_redaction_cleanup(&db, "robbie", &seen, Some(&gen_seen)).unwrap();
        let (still, gen_after) = list_redaction_cleanup(&db, "robbie").unwrap();
        assert_eq!(still.turn_ids, vec![t], "the bumped row is kept");
        assert_eq!(gen_after.turns.get(&t), Some(&2));
        // Clearing with the fresh generation removes it.
        clear_redaction_cleanup(&db, "robbie", &still, Some(&gen_after)).unwrap();
        let (left, _) = list_redaction_cleanup(&db, "robbie").unwrap();
        assert!(left.turn_ids.is_empty());
    }

    #[test]
    fn attachment_path_is_returned_and_queued_for_cleanup() {
        let db = open_mem();
        record_inbound_message(
            &db,
            &RecordInboundMessageInput {
                persona: "robbie",
                sender: "alice",
                message_ids: vec!["m1".into()],
                conversation: "c",
                text: "see attached",
                kind: None,
                attachment_path: Some("/tmp/inbox/a1.bin"),
                received_at_ms: Some(1_777_647_600_000.0),
            },
        )
        .unwrap();
        add_turn(&db, "robbie", "c", "user", "see attached");
        let r = redact_inbound_message(
            &db,
            &RedactInboundMessageInput {
                persona: "robbie",
                sender: "alice",
                message_id: "m1",
                deleted_at_ms: Some(1_777_647_700_000.0),
            },
        )
        .unwrap();
        assert_eq!(r.attachment_path.as_deref(), Some("/tmp/inbox/a1.bin"));
        let (cleanup, _) = list_redaction_cleanup(&db, "robbie").unwrap();
        assert_eq!(cleanup.files, vec!["/tmp/inbox/a1.bin".to_string()]);
    }

    #[test]
    fn the_context_rendition_is_redacted_in_a_later_turn() {
        let db = open_mem();
        add_turn(&db, "robbie", "c", "user", "first turn");
        record_inbound_message(
            &db,
            &RecordInboundMessageInput {
                persona: "robbie",
                sender: "alice",
                message_ids: vec!["m1".into()],
                conversation: "c",
                text: "Bob: hello from bob",
                kind: Some(LedgerKind::Context),
                attachment_path: None,
                received_at_ms: Some(1_777_647_600_000.0),
            },
        )
        .unwrap();
        let t2 = add_turn(&db, "robbie", "c", "user", "catch-up:\nBob: hello from bob");
        let r = redact_inbound_message(
            &db,
            &RedactInboundMessageInput {
                persona: "robbie",
                sender: "alice",
                message_id: "m1",
                deleted_at_ms: Some(1_777_647_700_000.0),
            },
        )
        .unwrap();
        assert_eq!(r.turn_ids, vec![t2]);
        let text: String = db
            .query_row("SELECT text FROM turns WHERE id = ?", params![t2], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(text, format!("catch-up:\n{DELETED_PLACEHOLDER}"));
    }

    #[test]
    fn only_the_first_matching_turn_is_rewritten() {
        let db = open_mem();
        record(&db, "dup", &["m1"], "c");
        let t1 = add_turn(&db, "robbie", "c", "user", "dup");
        let t2 = add_turn(&db, "robbie", "c", "user", "dup");
        let r = redact_inbound_message(
            &db,
            &RedactInboundMessageInput {
                persona: "robbie",
                sender: "alice",
                message_id: "m1",
                deleted_at_ms: Some(1_777_647_700_000.0),
            },
        )
        .unwrap();
        assert_eq!(r.turn_ids, vec![t1]);
        let t2_text: String = db
            .query_row("SELECT text FROM turns WHERE id = ?", params![t2], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(t2_text, "dup");
    }

    #[test]
    fn message_key_is_stable_across_id_order() {
        let a = message_key_of(&["b".into(), "a".into()]);
        let b = message_key_of(&["a".into(), "b".into()]);
        assert_eq!(a, b);
        assert_eq!(a, sha256_hex("a\nb"));
    }

    #[test]
    fn is_deleted_matches_sender_case_insensitively() {
        let db = open_mem();
        record(&db, "hi", &["m1"], "c");
        redact_inbound_message(
            &db,
            &RedactInboundMessageInput {
                persona: "robbie",
                sender: "alice",
                message_id: "m1",
                deleted_at_ms: Some(1_777_647_700_000.0),
            },
        )
        .unwrap();
        assert_eq!(
            is_inbound_message_deleted(&db, "robbie", "Alice", &["zz".into(), "m1".into()])
                .unwrap(),
            Some("m1".to_string())
        );
        assert_eq!(
            is_inbound_message_deleted(&db, "robbie", "bob", &["m1".into()]).unwrap(),
            None
        );
        assert_eq!(
            is_inbound_message_deleted(&db, "other", "alice", &["m1".into()]).unwrap(),
            None
        );
    }

    #[test]
    fn utf16_length_counts_astral_characters_as_two() {
        let db = open_mem();
        record(&db, "a😀b", &["m1"], "c");
        let len: i64 = db
            .query_row("SELECT text_len FROM inbound_messages LIMIT 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(len, 4);
    }
}

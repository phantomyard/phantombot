//! Sender-deleted PhantomChat messages (`src/channels/phantomchat/messageDelete.ts`).
//!
//! A delete from the app names the message ids a sender withdrew. The ledger
//! (`memory::ledger`) does the redaction itself in the same IMMEDIATE
//! transaction that drops its rows and records the owed cleanup. This module
//! is the caller that loops the ids, then DRAINS that cleanup: rewrite the
//! search-index rows of redacted turns (dropping their embeddings) and remove
//! the inbox attachments.
//!
//! Each item is cleared only after it succeeded, so a transient failure (a
//! locked index, a busy file) is retried by the next call — every delete, and
//! server start. A file outside the inbox root is never touched; its record is
//! cleared. Drains for one persona run strictly one after another: a per-persona
//! chain mutex serialises them so two deletes cannot rewrite the same index
//! rows twice.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::json;

use crate::log;
use crate::memory::api::{FactSource, Role, Turn, TurnOrigin};
use crate::memory::index_write::{self, IndexWriter};
use crate::memory::ledger::{
    clear_redaction_cleanup, list_redaction_cleanup, redact_inbound_message,
    RedactInboundMessageInput, RedactionCleanup,
};
use crate::memory::store::time_of;
use crate::paths;

/// `inboxRoot()`: the base directory every channel saves attachments under.
pub fn inbox_root() -> PathBuf {
    inbox_root_in(&paths::xdg_data_home())
}

fn inbox_root_in(data_home: &std::path::Path) -> PathBuf {
    data_home.join("phantombot").join("inbox")
}

/// `isInside(root, path)`: true when `path` is strictly inside `root` (no
/// traversal, not the root itself). Both sides are `path.resolve`d first, so
/// `..` cannot escape.
pub fn is_inside(root: &str, path: &str) -> bool {
    let r = paths::resolve(root);
    let p = paths::resolve(path);
    let sep = std::path::MAIN_SEPARATOR;
    p.starts_with(&format!("{r}{sep}"))
}

/// Test seam: rewrite the index rows of redacted turns.
pub type RedactIndexFn<'a> = &'a dyn Fn(&str, &[Turn]) -> Result<(), String>;
/// Test seam: remove one inbox file.
pub type RemoveFileFn<'a> = &'a dyn Fn(&str) -> Result<(), String>;

/// `DrainRedactionCleanupInput` seams (the memory store is `db` itself).
#[derive(Default, Clone, Copy)]
pub struct DrainSeams<'a> {
    pub redact_index: Option<RedactIndexFn<'a>>,
    pub remove_file: Option<RemoveFileFn<'a>>,
    /// Test seam: the inbox root attachment removal is confined to.
    pub inbox_root: Option<&'a str>,
}

/// `{ filesRemoved, pending }`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DrainResult {
    pub files_removed: u64,
    pub pending: u64,
}

/// `PurgeDeletedMessagesResult`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PurgeDeletedMessagesResult {
    /// Ids with a ledger row for this sender.
    pub known: u64,
    /// Turns whose text changed.
    pub turns_redacted: u64,
    pub facts_dropped: i64,
    pub files_removed: u64,
    /// Index rows / files whose cleanup failed and is kept for a retry.
    pub cleanup_pending: u64,
}

/// Tail of each persona's drain chain: drains run strictly one after another.
static DRAIN_CHAINS: LazyLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn persona_chain(persona: &str) -> Arc<Mutex<()>> {
    let mut map = DRAIN_CHAINS.lock().unwrap_or_else(|p| p.into_inner());
    map.entry(persona.to_string())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

fn default_remove_file(path: &str) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

/// `defaultRedactIndex`: open the persona's memory index and redact each turn.
fn default_redact_index(persona: &str, turns: &[Turn]) -> Result<(), String> {
    redact_index_at(&crate::memory::index_path(persona), turns)
}

fn redact_index_at(path: &std::path::Path, turns: &[Turn]) -> Result<(), String> {
    let ix: IndexWriter = index_write::open(path).map_err(|e| e.0)?;
    for turn in turns {
        ix.redact_turn(turn).map_err(|e| e.0)?;
    }
    Ok(())
}

const TURN_COLS: &str =
    "id, persona, conversation, role, text, created_at, embeddable, source, origin";

fn load_turn(db: &Connection, id: i64) -> Result<Option<Turn>, String> {
    db.query_row(
        &format!("SELECT {TURN_COLS} FROM turns WHERE id = ?"),
        params![id],
        |r| {
            let role: String = r.get(3)?;
            let origin: Option<String> = r.get(8)?;
            Ok(Turn {
                id: r.get(0)?,
                persona: r.get(1)?,
                conversation: r.get(2)?,
                role: if role == "assistant" {
                    Role::Assistant
                } else {
                    Role::User
                },
                text: r.get(4)?,
                created_at: time_of(&r.get::<_, String>(5)?),
                embeddable: r.get::<_, i64>(6)? != 0,
                source: FactSource::parse(&r.get::<_, String>(7)?),
                origin: TurnOrigin::parse(origin.as_deref().unwrap_or("")),
            })
        },
    )
    .optional()
    .map_err(|e| e.to_string())
}

fn load_turns(db: &Connection, ids: &[i64]) -> Result<Vec<Turn>, String> {
    let mut out = Vec::new();
    for id in ids {
        if let Some(t) = load_turn(db, *id)? {
            out.push(t);
        }
    }
    Ok(out)
}

/// Drain the cleanup redactions still owe for one persona.
///
/// Serialised per persona on the drain chain: a caller waits for the previous
/// drain of that persona to finish. Each item is cleared only after it
/// succeeded, so a transient failure is retried by the next call.
pub fn drain_redaction_cleanup(
    db: &Connection,
    persona: &str,
    seams: &DrainSeams<'_>,
) -> Result<DrainResult, String> {
    let chain = persona_chain(persona);
    let _guard = chain.lock().unwrap_or_else(|p| p.into_inner());
    drain_once(db, persona, seams)
}

fn drain_once(
    db: &Connection,
    persona: &str,
    seams: &DrainSeams<'_>,
) -> Result<DrainResult, String> {
    let root = match seams.inbox_root {
        Some(r) => r.to_string(),
        None => inbox_root().to_string_lossy().into_owned(),
    };
    let mut files_removed: u64 = 0;
    let mut pending: u64 = 0;
    let (owed, gen_at) = list_redaction_cleanup(db, persona).map_err(|e| e.0)?;

    if !owed.turn_ids.is_empty() {
        let run = (|| -> Result<(), String> {
            let turns = load_turns(db, &owed.turn_ids)?;
            match seams.redact_index {
                Some(f) => f(persona, &turns)?,
                None => default_redact_index(persona, &turns)?,
            }
            clear_redaction_cleanup(
                db,
                persona,
                &RedactionCleanup {
                    turn_ids: owed.turn_ids.clone(),
                    files: Vec::new(),
                },
                Some(&gen_at),
            )
            .map_err(|e| e.0)
        })();
        if let Err(e) = run {
            pending += owed.turn_ids.len() as u64;
            log::warn(
                "phantomchat: delete — index rewrite failed, kept for retry",
                &[("persona", json!(persona)), ("error", json!(e))],
            );
        }
    }

    for file in &owed.files {
        let mut remove_failed = false;
        if is_inside(&root, file) {
            let removed = match seams.remove_file {
                Some(f) => f(file),
                None => default_remove_file(file),
            };
            match removed {
                Ok(()) => files_removed += 1,
                Err(e) => {
                    remove_failed = true;
                    pending += 1;
                    log::warn(
                        "phantomchat: delete — attachment removal failed, kept for retry",
                        &[("persona", json!(persona)), ("error", json!(e))],
                    );
                }
            }
        }
        if remove_failed {
            continue;
        }
        let cleared = clear_redaction_cleanup(
            db,
            persona,
            &RedactionCleanup {
                turn_ids: Vec::new(),
                files: vec![file.clone()],
            },
            Some(&gen_at),
        );
        if let Err(e) = cleared {
            pending += 1;
            log::warn(
                "phantomchat: delete — attachment removal failed, kept for retry",
                &[("persona", json!(persona)), ("error", json!(e.0))],
            );
        }
    }

    Ok(DrainResult {
        files_removed,
        pending,
    })
}

/// `purgeDeletedMessages`: redact every withdrawn id for this sender, then
/// drain the cleanup (retrying whatever an earlier delete could not finish).
/// Failures are logged and counted, never thrown.
pub fn purge_deleted_messages(
    db: &Connection,
    persona: &str,
    sender: &str,
    message_ids: &[String],
    seams: &DrainSeams<'_>,
) -> PurgeDeletedMessagesResult {
    let mut out = PurgeDeletedMessagesResult::default();
    for message_id in message_ids {
        let r = redact_inbound_message(
            db,
            &RedactInboundMessageInput {
                persona,
                sender,
                message_id,
                deleted_at_ms: None,
            },
        );
        match r {
            Ok(r) => {
                if r.known {
                    out.known += 1;
                }
                out.turns_redacted += r.turn_ids.len() as u64;
                out.facts_dropped += r.facts_dropped;
            }
            Err(e) => {
                log::warn(
                    "phantomchat: delete — redaction failed",
                    &[("persona", json!(persona)), ("error", json!(e.0))],
                );
            }
        }
    }
    // The index and file work is recorded with each redaction above; this also
    // retries whatever an earlier delete could not finish.
    match drain_redaction_cleanup(db, persona, seams) {
        Ok(d) => {
            out.files_removed = d.files_removed;
            out.cleanup_pending = d.pending;
        }
        Err(e) => {
            log::warn(
                "phantomchat: delete — cleanup failed",
                &[("persona", json!(persona)), ("error", json!(e))],
            );
        }
    }
    let sender_prefix: String = {
        // JS slice(0, 12) is UTF-16 units; carve at the last char boundary
        // inside the first 12 units so the log never splits a code point.
        let units = sender.encode_utf16().take(12).collect::<Vec<_>>();
        let mut end = 0;
        let mut count = 0;
        for (i, c) in sender.char_indices() {
            let n = c.len_utf16();
            if count + n > units.len() {
                break;
            }
            count += n;
            end = i + c.len_utf8();
        }
        format!("{}…", &sender[..end])
    };
    log::info(
        "phantomchat: sender deleted messages",
        &[
            ("persona", json!(persona)),
            ("sender", json!(sender_prefix)),
            ("ids", json!(message_ids.len())),
            ("known", json!(out.known)),
            ("turnsRedacted", json!(out.turns_redacted)),
            ("factsDropped", json!(out.facts_dropped)),
            ("filesRemoved", json!(out.files_removed)),
            ("cleanupPending", json!(out.cleanup_pending)),
        ],
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::ledger::record_inbound_message;
    use crate::memory::ledger::RecordInboundMessageInput;
    use crate::memory::store::SCHEMA_V1;
    use std::sync::atomic::{AtomicU64, Ordering};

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

    fn record(db: &Connection, text: &str, ids: &[&str], conversation: &str, att: Option<&str>) {
        record_inbound_message(
            db,
            &RecordInboundMessageInput {
                persona: "robbie",
                sender: "Alice",
                message_ids: ids.iter().map(|s| s.to_string()).collect(),
                conversation,
                text,
                kind: None,
                attachment_path: att,
                received_at_ms: Some(1_777_647_600_000.0),
            },
        )
        .unwrap();
    }

    #[test]
    fn is_inside_is_strict_and_resolves_traversal() {
        let root = "/home/u/.local/share/phantombot/inbox";
        assert!(is_inside(
            root,
            "/home/u/.local/share/phantombot/inbox/x.ogg"
        ));
        assert!(is_inside(
            root,
            "/home/u/.local/share/phantombot/inbox/a/b/x.ogg"
        ));
        // Not the root itself.
        assert!(!is_inside(root, root));
        // A sibling whose name merely shares the prefix.
        assert!(!is_inside(
            root,
            "/home/u/.local/share/phantombot/inbox2/x.ogg"
        ));
        // Traversal out of the root.
        assert!(!is_inside(
            root,
            "/home/u/.local/share/phantombot/inbox/../x.ogg"
        ));
    }

    #[test]
    fn inbox_root_is_under_the_data_home() {
        assert_eq!(
            inbox_root_in(std::path::Path::new("/home/u/.local/share")),
            PathBuf::from("/home/u/.local/share/phantombot/inbox")
        );
    }

    #[test]
    fn purge_redacts_the_turn_and_removes_the_attachment() {
        let db = open_mem();
        let block = "my secret token";
        let text = format!("earlier\n{block}\nlate");
        let conv = "phantomchat:abc";
        record(&db, block, &["m1"], conv, Some("/tmp/inbox/file.ogg"));
        add_turn(&db, "robbie", conv, "user", &text);

        let removed: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let redacted: AtomicU64 = AtomicU64::new(0);
        let redact = |_p: &str, turns: &[Turn]| -> Result<(), String> {
            redacted.store(turns.len() as u64, Ordering::SeqCst);
            Ok(())
        };
        let remove = |p: &str| -> Result<(), String> {
            removed.lock().unwrap().push(p.to_string());
            Ok(())
        };
        let seams = DrainSeams {
            redact_index: Some(&redact),
            remove_file: Some(&remove),
            inbox_root: Some("/tmp/inbox"),
        };
        let out = purge_deleted_messages(&db, "robbie", "ALICE", &["m1".to_string()], &seams);
        assert_eq!(out.known, 1);
        assert_eq!(out.turns_redacted, 1);
        assert_eq!(out.files_removed, 1);
        assert_eq!(out.cleanup_pending, 0);
        assert_eq!(redacted.load(Ordering::SeqCst), 1);
        assert_eq!(removed.lock().unwrap().as_slice(), ["/tmp/inbox/file.ogg"]);
        let after: String = db
            .query_row("SELECT text FROM turns LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert!(after.contains("[message deleted by the sender]"));
        let owed: i64 = db
            .query_row("SELECT COUNT(*) FROM redaction_cleanup", [], |r| r.get(0))
            .unwrap();
        assert_eq!(owed, 0);
    }

    #[test]
    fn a_file_outside_the_inbox_is_not_removed_but_is_cleared() {
        let db = open_mem();
        record(&db, "secret", &["m1"], "c", Some("/etc/passwd"));
        add_turn(&db, "robbie", "c", "user", "secret");
        let redact = |_p: &str, _t: &[Turn]| -> Result<(), String> { Ok(()) };
        let remove = |_p: &str| -> Result<(), String> {
            panic!("must not remove a file outside the inbox root")
        };
        let seams = DrainSeams {
            redact_index: Some(&redact),
            remove_file: Some(&remove),
            inbox_root: Some("/tmp/inbox"),
        };
        let out = purge_deleted_messages(&db, "robbie", "alice", &["m1".into()], &seams);
        assert_eq!(out.files_removed, 0);
        assert_eq!(out.cleanup_pending, 0);
        let owed: i64 = db
            .query_row("SELECT COUNT(*) FROM redaction_cleanup", [], |r| r.get(0))
            .unwrap();
        assert_eq!(owed, 0);
    }

    #[test]
    fn a_failed_index_rewrite_stays_pending_and_is_retried() {
        let db = open_mem();
        record(&db, "secret", &["m1"], "c", None);
        add_turn(&db, "robbie", "c", "user", "secret");
        let fail = |_p: &str, _t: &[Turn]| -> Result<(), String> { Err("locked".into()) };
        let seams = DrainSeams {
            redact_index: Some(&fail),
            remove_file: None,
            inbox_root: Some("/tmp/inbox"),
        };
        let out = purge_deleted_messages(&db, "robbie", "alice", &["m1".into()], &seams);
        assert_eq!(out.turns_redacted, 1);
        assert_eq!(out.cleanup_pending, 1);
        let owed: i64 = db
            .query_row("SELECT COUNT(*) FROM redaction_cleanup", [], |r| r.get(0))
            .unwrap();
        assert_eq!(owed, 1);

        // Next call retries with a working seam and clears it.
        let ok = |_p: &str, _t: &[Turn]| -> Result<(), String> { Ok(()) };
        let seams_ok = DrainSeams {
            redact_index: Some(&ok),
            ..seams
        };
        let d = drain_redaction_cleanup(&db, "robbie", &seams_ok).unwrap();
        assert_eq!(d.pending, 0);
        let owed: i64 = db
            .query_row("SELECT COUNT(*) FROM redaction_cleanup", [], |r| r.get(0))
            .unwrap();
        assert_eq!(owed, 0);
    }

    #[test]
    fn a_failed_file_removal_keeps_the_record_and_retries() {
        let db = open_mem();
        record(&db, "secret", &["m1"], "c", Some("/tmp/inbox/a.ogg"));
        add_turn(&db, "robbie", "c", "user", "secret");
        let redact = |_p: &str, _t: &[Turn]| -> Result<(), String> { Ok(()) };
        let fail = |_p: &str| -> Result<(), String> { Err("busy".into()) };
        let seams = DrainSeams {
            redact_index: Some(&redact),
            remove_file: Some(&fail),
            inbox_root: Some("/tmp/inbox"),
        };
        let out = purge_deleted_messages(&db, "robbie", "alice", &["m1".into()], &seams);
        assert_eq!(out.files_removed, 0);
        assert_eq!(out.cleanup_pending, 1);
        let owed: i64 = db
            .query_row("SELECT COUNT(*) FROM redaction_cleanup", [], |r| r.get(0))
            .unwrap();
        assert_eq!(owed, 1);

        let ok = |_p: &str| -> Result<(), String> { Ok(()) };
        let seams_ok = DrainSeams {
            remove_file: Some(&ok),
            ..seams
        };
        let d = drain_redaction_cleanup(&db, "robbie", &seams_ok).unwrap();
        assert_eq!(d.files_removed, 1);
        assert_eq!(d.pending, 0);
        let owed: i64 = db
            .query_row("SELECT COUNT(*) FROM redaction_cleanup", [], |r| r.get(0))
            .unwrap();
        assert_eq!(owed, 0);
    }

    #[test]
    fn purge_of_an_unknown_sender_is_a_no_op() {
        let db = open_mem();
        record(&db, "secret", &["m1"], "c", None);
        add_turn(&db, "robbie", "c", "user", "secret");
        let seams = DrainSeams::default();
        let out = purge_deleted_messages(&db, "robbie", "bob", &["m1".into()], &seams);
        assert_eq!(out, PurgeDeletedMessagesResult::default());
        let text: String = db
            .query_row("SELECT text FROM turns LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(text, "secret");
    }

    #[test]
    fn redact_index_at_rewrites_the_index_row_and_drops_its_embedding() {
        let dir = std::env::temp_dir().join(format!(
            "pb-msgdelete-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(SCHEMA_V1).unwrap();
        let turn_id = add_turn(&db, "robbie", "c", "user", "secret token");
        let turn = load_turn(&db, turn_id).unwrap().unwrap();
        let ix_path = dir.join("robbie.sqlite");
        let ix = index_write::open(&ix_path).unwrap();
        ix.upsert_turn(&turn, Some((&[0.5_f32, 0.5], "sha1")), None)
            .unwrap();
        let path = index_write::turn_path(&turn.persona, &turn.conversation, turn.id);
        let emb_before: i64 = ix
            .db
            .query_row(
                "SELECT COUNT(*) FROM turn_embeddings WHERE path = ?",
                params![path],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(emb_before, 1);
        drop(ix);
        redact_index_at(&ix_path, std::slice::from_ref(&turn)).unwrap();
        let ix = index_write::open(&ix_path).unwrap();
        let emb_after: i64 = ix
            .db
            .query_row(
                "SELECT COUNT(*) FROM turn_embeddings WHERE path = ?",
                params![path],
                |r| r.get(0),
            )
            .unwrap();
        let row_after: i64 = ix
            .db
            .query_row(
                "SELECT COUNT(*) FROM turn_docs WHERE path = ?",
                params![path],
                |r| r.get(0),
            )
            .unwrap();
        drop(ix);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(emb_after, 0);
        assert_eq!(row_after, 1);
    }
}

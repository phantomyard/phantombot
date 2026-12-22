//! The Rust turn indexer against goldens recorded from the TypeScript one
//! (tests/contract/record-turnindex-goldens.ts).

use super::*;
use crate::memory::api::{AppendTurn, Role, TurnStore};
use crate::memory::config::Embeddings;
use crate::memory::embed_job::Embedder;
use crate::memory::index_write::open as open_index;
use crate::memory::store;
use rusqlite::types::ValueRef;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::time::UNIX_EPOCH;

fn fixture() -> Value {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/turnindex/turns.json");
    serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
}

fn space() -> Space {
    Embeddings::OpenAi {
        base_url: "http://x".into(),
        model: "m".into(),
        api_key: "k".into(),
        dims: 3,
        query_prefix: "q: ".into(),
        document_prefix: "d: ".into(),
        max_chunk_chars: None,
    }
    .space()
    .unwrap()
}

struct Stub {
    mode: String,
}

impl Embedder for Stub {
    fn embed(&self, text: &str) -> Result<Vec<f32>, String> {
        match self.mode.as_str() {
            "fail" => return Err("provider down".into()),
            "text" => {
                if text.contains("REJECTME") {
                    return Err("HTTP 413 payload too large".into());
                }
                if text.contains("FAILME") {
                    return Err("provider down".into());
                }
            }
            _ => {}
        }
        Ok(vec![text.encode_utf16().count() as f32, 1.0, -2.5])
    }
}

fn norm(v: Value) -> Value {
    if let Value::String(s) = &v {
        let b = s.as_bytes();
        let iso = b.len() == 24
            && b[4] == b'-'
            && b[10] == b'T'
            && b[19] == b'.'
            && b[23] == b'Z'
            && !s.starts_with("2001-");
        if iso {
            return Value::from("<now>");
        }
    }
    v
}

fn col(r: &rusqlite::Row, i: usize) -> Value {
    match r.get_ref(i).unwrap() {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(v) => Value::from(v),
        ValueRef::Real(v) => Value::from(v),
        ValueRef::Text(t) => Value::from(String::from_utf8(t.to_vec()).unwrap()),
        ValueRef::Blob(_) => panic!("blob in snapshot"),
    }
}

fn snapshot(db: &Connection) -> Value {
    let tables = [
        (
            "turn_docs",
            "SELECT path, persona, conversation, role, turn_id, source, audience, origin, content FROM turn_docs ORDER BY path",
        ),
        (
            "turn_embeddings",
            "SELECT path, hex(vec), text_sha, space_fingerprint, embedded_at FROM turn_embeddings ORDER BY path",
        ),
        (
            "turn_index_state",
            "SELECT persona, conversation, last_turn_id, user_turns_indexed, indexed_at FROM turn_index_state ORDER BY persona, conversation",
        ),
    ];
    let mut out = serde_json::Map::new();
    for (t, sql) in tables {
        let mut q = db.prepare(sql).unwrap();
        let n = q.column_count();
        let mut rows = q.query([]).unwrap();
        let mut list = vec![];
        while let Some(r) = rows.next().unwrap() {
            list.push(Value::from(
                (0..n).map(|i| norm(col(r, i))).collect::<Vec<_>>(),
            ));
        }
        out.insert(t.into(), Value::from(list));
    }
    Value::Object(out)
}

fn settings_of(v: &Value) -> TurnIndexingSettings {
    TurnIndexingSettings {
        enabled: v["enabled"].as_bool().unwrap(),
        interval: v["interval"].as_i64().unwrap(),
        batch_size: v["batchSize"].as_u64().unwrap() as usize,
        flush_after_hours: v["flushAfterHours"].as_f64().unwrap(),
        repair_batch_size: v["repairBatchSize"].as_i64().unwrap(),
    }
}

fn index_json(r: &IndexConversationTurnsResult) -> Value {
    json!({
        "triggered": r.triggered,
        "indexed": r.indexed,
        "embedded": r.embedded,
        "reused": r.reused,
        "embeddingFailures": r.embedding_failures,
        "userTurns": r.user_turns,
        "previousUserTurnsIndexed": r.previous_user_turns_indexed,
        "lastTurnId": r.last_turn_id,
    })
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn iso_of(ms: i64) -> String {
    // ISO 8601 UTC with milliseconds — what the store writes.
    crate::js::iso(ms as f64)
}

#[test]
fn content_rejection_and_max_chars_match_typescript() {
    let f = fixture();
    for c in f["reject"].as_array().unwrap() {
        let e = c["error"].as_str().unwrap();
        assert_eq!(
            is_content_rejection(Some(e)),
            c["rejected"].as_bool().unwrap(),
            "isContentRejection({e:?})"
        );
    }
    for c in f["maxChars"].as_array().unwrap() {
        let chunk = c["chunkChars"].as_i64();
        assert_eq!(
            turn_embed_max_chars(chunk),
            c["value"].as_i64().unwrap(),
            "turnEmbedMaxChars({chunk:?})"
        );
    }
}

#[test]
fn turn_indexer_replays_typescript_scenarios() {
    let f = fixture();
    let sp = space();
    assert_eq!(
        sp.fingerprint,
        f["space"].as_str().unwrap(),
        "space fingerprint"
    );

    for sc in f["scenarios"].as_array().unwrap().iter() {
        let name = sc["name"].as_str().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mem_path = dir.path().join("memory.sqlite");
        let index_path = dir.path().join("idx/p.sqlite");
        let memory = store::open(&mem_path).unwrap();
        let mut snap_db: Option<Connection> = None;
        let base = settings_of(&sc["settings"]);

        for (i, o) in sc["ops"].as_array().unwrap().iter().enumerate() {
            let s = |k: &str| o[k].as_str().unwrap();
            let mut settings = base.clone();
            if let Some(over) = o.get("settings") {
                let v = over.as_object().unwrap();
                if let Some(x) = v.get("enabled") {
                    settings.enabled = x.as_bool().unwrap();
                }
                if let Some(x) = v.get("interval") {
                    settings.interval = x.as_i64().unwrap();
                }
                if let Some(x) = v.get("batchSize") {
                    settings.batch_size = x.as_u64().unwrap() as usize;
                }
                if let Some(x) = v.get("flushAfterHours") {
                    settings.flush_after_hours = x.as_f64().unwrap();
                }
                if let Some(x) = v.get("repairBatchSize") {
                    settings.repair_batch_size = x.as_i64().unwrap();
                }
            }
            let embedder: Option<Stub> = o
                .get("embedder")
                .and_then(|e| e.as_str())
                .map(|m| Stub { mode: m.into() });
            let use_space = o["space"] != false
                && o.get("embedder").and_then(|e| e.as_str()) != Some("ok-nospace");
            let space_ref = if use_space { Some(&sp) } else { None };

            let result = match s("op") {
                "turn" => {
                    memory
                        .append_turn(&AppendTurn {
                            persona: "p".into(),
                            conversation: s("conversation").into(),
                            role: if s("role") == "user" {
                                Role::User
                            } else {
                                Role::Assistant
                            },
                            text: s("text").into(),
                            source: None,
                            origin: None,
                            embeddable: o["embeddable"].as_bool(),
                        })
                        .unwrap();
                    Value::Null
                }
                "setCreated" => {
                    let c = Connection::open(&mem_path).unwrap();
                    c.execute(
                        "UPDATE turns SET created_at = ? WHERE persona = 'p' AND conversation = ?",
                        rusqlite::params![s("iso"), s("conversation")],
                    )
                    .unwrap();
                    Value::Null
                }
                "setCreatedAgo" => {
                    let hours = o["hoursAgo"].as_f64().unwrap();
                    let iso = iso_of(now_ms() - (hours * 3_600_000.0) as i64);
                    let c = Connection::open(&mem_path).unwrap();
                    c.execute(
                        "UPDATE turns SET created_at = ? WHERE persona = 'p' AND conversation = ?",
                        rusqlite::params![iso, s("conversation")],
                    )
                    .unwrap();
                    Value::Null
                }
                "index" => {
                    let r = index_conversation_turns_if_due(&IndexConversationTurnsInput {
                        persona: "p",
                        conversation: s("conversation"),
                        memory: &memory,
                        settings: &settings,
                        index_path: &index_path,
                        force: o["force"].as_bool().unwrap_or(false),
                        embedder: embedder.as_ref().map(|e| e as &dyn Embedder),
                        space: space_ref,
                        turn_embed_max_chars: turn_embed_max_chars(None),
                        now_ms: now_ms(),
                    });
                    match r {
                        Some(r) => index_json(&r),
                        None => Value::Null,
                    }
                }
                "flush" => {
                    let r = flush_due_conversation_turns(&FlushDueConversationsInput {
                        persona: "p",
                        memory: &memory,
                        settings: &settings,
                        index_path: &index_path,
                        force: o["force"].as_bool().unwrap_or(false),
                        embedder: embedder.as_ref().map(|e| e as &dyn Embedder),
                        space: space_ref,
                        turn_embed_max_chars: turn_embed_max_chars(None),
                        now_ms: now_ms(),
                    });
                    json!({
                        "conversations": r.conversations,
                        "triggered": r.triggered,
                        "indexed": r.indexed,
                        "embedded": r.embedded,
                        "embeddingFailures": r.embedding_failures,
                        "repaired": r.repaired,
                        "repairFailures": r.repair_failures,
                        "quarantined": r.quarantined,
                    })
                }
                "repair" => {
                    let r = repair_missing_turn_embeddings(&RepairMissingTurnEmbeddingsInput {
                        persona: "p",
                        settings: &settings,
                        index_path: &index_path,
                        embedder: embedder.as_ref().map(|e| e as &dyn Embedder),
                        space: space_ref,
                        turn_embed_max_chars: turn_embed_max_chars(None),
                    });
                    json!({
                        "repaired": r.repaired,
                        "failures": r.failures,
                        "quarantined": r.quarantined,
                    })
                }
                "listConversations" => Value::from(memory.list_conversations("p").unwrap()),
                "setState" => {
                    let ix = open_index(&index_path).unwrap();
                    ix.update_turn_index_state(
                        "p",
                        s("conversation"),
                        o["last"].as_i64().unwrap(),
                        o["users"].as_i64().unwrap(),
                    )
                    .unwrap();
                    Value::Null
                }
                "snapshot" => {
                    if snap_db.is_none() {
                        snap_db = Some(Connection::open(&index_path).unwrap());
                    }
                    snapshot(snap_db.as_ref().unwrap())
                }
                other => panic!("unknown op {other}"),
            };
            let want = &sc["results"][i];
            assert_eq!(result, *want, "scenario {name} op {i} ({})", s("op"));
            if s("op") == "snapshot" {
                // The snapshot itself is the result; read it back once more so
                // a stale reader connection cannot hide a missing write.
                assert_eq!(snapshot(snap_db.as_ref().unwrap()), *want);
            }
        }
    }
}

#[test]
fn turn_indexing_from_retrieval_matches_make_turn_indexer_gates() {
    let none: fn(&str) -> Option<String> = |_| None;
    let no_env = |v: Option<&Value>| turn_indexing_from_retrieval_with(v, none);

    // DEFAULT_RETRIEVAL.enabled and DEFAULT_TURN_INDEXING.enabled are both
    // true in TypeScript, and loadConfig always resolves them — so an absent
    // [retrieval] table (or one without the keys) is indexing ON.
    assert_eq!(no_env(None), Some(TurnIndexingSettings::default()));
    assert_eq!(
        no_env(Some(&json!({ "enabled": true }))),
        Some(TurnIndexingSettings::default())
    );

    // Resolved camelCase shape with only `enabled`: DEFAULT_TURN_INDEXING.
    let s = no_env(Some(&json!({
        "enabled": true,
        "turnIndexing": { "enabled": true }
    })))
    .unwrap();
    assert_eq!(s, TurnIndexingSettings::default());

    // Explicit off on either level → undefined (makeTurnIndexer: `!retrieval?.enabled
    // || !turnIndexing?.enabled`).
    assert!(no_env(Some(&json!({
        "enabled": false,
        "turnIndexing": { "enabled": true }
    })))
    .is_none());
    assert!(no_env(Some(&json!({
        "enabled": true,
        "turnIndexing": { "enabled": false }
    })))
    .is_none());
    assert!(no_env(Some(&json!({ "enabled": "off" }))).is_none());

    // asBool("yes") is true (src/config.ts).
    assert_eq!(
        no_env(Some(&json!({ "enabled": "yes" }))),
        Some(TurnIndexingSettings::default())
    );

    // Raw TOML spelling + snake_case keys.
    let s = no_env(Some(&json!({
        "enabled": true,
        "turn_indexing": {
            "enabled": true,
            "interval": 7,
            "batch_size": 50,
            "flush_after_hours": 2.5,
            "repair_batch_size": 4
        }
    })))
    .unwrap();
    assert_eq!(
        s,
        TurnIndexingSettings {
            enabled: true,
            interval: 7,
            batch_size: 50,
            flush_after_hours: 2.5,
            repair_batch_size: 4,
        }
    );

    // Clamps mirror buildTurnIndexingConfig (1..10_000 / 1..5_000 / 0..8_760 / 0..1_000).
    let s = no_env(Some(&json!({
        "enabled": true,
        "turnIndexing": {
            "enabled": true,
            "interval": 0,
            "batchSize": 99_999,
            "flushAfterHours": -1,
            "repairBatchSize": 5_000
        }
    })))
    .unwrap();
    assert_eq!(
        s,
        TurnIndexingSettings {
            enabled: true,
            interval: 1,
            batch_size: 5_000,
            flush_after_hours: 0.0,
            repair_batch_size: 1_000,
        }
    );

    // String numbers are read the way asInt/asNumber read env strings.
    let s = no_env(Some(&json!({
        "enabled": true,
        "turnIndexing": {
            "enabled": "true",
            "interval": "12",
            "flushAfterHours": "1.5"
        }
    })))
    .unwrap();
    assert_eq!(s.interval, 12);
    assert_eq!(s.flush_after_hours, 1.5);
    assert_eq!(s.batch_size, 200);
}

#[test]
fn turn_indexing_env_overrides_win_over_the_table() {
    // buildRetrievalConfig / buildTurnIndexingConfig: env ?? toml ?? default.
    let env = |k: &str| match k {
        "PHANTOMBOT_RETRIEVAL_ENABLED" => Some("0".to_string()),
        _ => None,
    };
    assert!(turn_indexing_from_retrieval_with(None, env).is_none());
    let env = |k: &str| match k {
        "PHANTOMBOT_RETRIEVAL_TURN_INDEXING_ENABLED" => Some("off".to_string()),
        _ => None,
    };
    assert!(turn_indexing_from_retrieval_with(
        Some(&json!({ "enabled": true, "turnIndexing": { "enabled": true } })),
        env
    )
    .is_none());

    let env = |k: &str| match k {
        "PHANTOMBOT_RETRIEVAL_ENABLED" => Some("true".to_string()),
        "PHANTOMBOT_RETRIEVAL_TURN_INDEXING_ENABLED" => Some("on".to_string()),
        "PHANTOMBOT_RETRIEVAL_TURN_INDEXING_INTERVAL" => Some("9".to_string()),
        "PHANTOMBOT_RETRIEVAL_TURN_INDEXING_BATCH_SIZE" => Some("40".to_string()),
        "PHANTOMBOT_RETRIEVAL_TURN_INDEXING_FLUSH_AFTER_HOURS" => Some("3.5".to_string()),
        "PHANTOMBOT_RETRIEVAL_TURN_INDEXING_REPAIR_BATCH_SIZE" => Some("8".to_string()),
        _ => None,
    };
    let s = turn_indexing_from_retrieval_with(
        Some(&json!({
            "enabled": false,
            "turnIndexing": { "enabled": false, "interval": 2 }
        })),
        env,
    )
    .unwrap();
    assert_eq!(
        s,
        TurnIndexingSettings {
            enabled: true,
            interval: 9,
            batch_size: 40,
            flush_after_hours: 3.5,
            repair_batch_size: 8,
        }
    );
}

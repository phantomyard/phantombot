//! The Rust index writer against goldens recorded from the TypeScript one
//! (tests/contract/record-index-goldens.ts).

use super::*;
use crate::memory::api::{FactSource, Role, TurnOrigin};
use crate::memory::okf::{extract_links, parse_okf, OkfDoc};
use rusqlite::types::ValueRef;
use serde_json::{json, Value};
use std::time::{Duration, UNIX_EPOCH};

fn fixture(name: &str) -> Value {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/index")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
}

fn doc_json(d: &OkfDoc) -> Value {
    json!({
        "title": d.title,
        "type": d.kind,
        "description": d.description,
        "tags": d.tags,
        "aliases": d.aliases,
        "headings": d.headings,
        "body": d.body,
        "links": d.links.iter().map(|l| json!({"target": l.target, "kind": l.kind()})).collect::<Vec<_>>(),
    })
}

#[test]
fn parser_matches_typescript() {
    let f = fixture("okf.json");
    for c in f["okf"].as_array().unwrap() {
        let raw = c["raw"].as_str().unwrap();
        assert_eq!(doc_json(&parse_okf(raw)), c["doc"], "parseOkf({raw:?})");
    }
    for c in f["types"].as_array().unwrap() {
        let raw = c["raw"].as_str().unwrap();
        assert_eq!(
            indexed_note_type(raw),
            c["indexed"].as_str().unwrap(),
            "indexedNoteType({raw:?})"
        );
    }
    for c in f["links"].as_array().unwrap() {
        let (s, t) = (c["src"].as_str().unwrap(), c["target"].as_str().unwrap());
        assert_eq!(
            resolve_md_link(s, t)
                .map(Value::from)
                .unwrap_or(Value::Null),
            c["resolved"],
            "resolveMdLink({s:?}, {t:?})"
        );
    }
    for c in f["audiences"].as_array().unwrap() {
        let conv = c["conversation"].as_str().unwrap();
        let classified = classify_conversation_audience(conv).map(|a| Value::from(a.as_str()));
        assert_eq!(
            classified.unwrap_or(Value::Null),
            c["classified"],
            "classify({conv:?})"
        );
        assert_eq!(turn_audience(conv).as_str(), c["turn"].as_str().unwrap());
    }
    // extract_links is also reached on its own by the parser cases above.
    assert!(extract_links("").is_empty());
}

#[test]
fn schema_asset_is_the_typescript_literal() {
    // The drift guard (tests/index-rust-goldens.test.ts) re-extracts it from
    // memoryIndex.ts; here only that it is the asset the writer runs.
    assert!(SCHEMA.contains("CREATE VIRTUAL TABLE IF NOT EXISTS turn_docs USING fts5("));
}

/// `norm` in the recorder: wall-clock ISO stamps -> "<now>", 2001 inputs kept.
fn norm(v: Value) -> Value {
    if let Value::String(s) = &v {
        let b = s.as_bytes();
        let iso = b.len() == 24
            && b[4] == b'-'
            && b[10] == b'T'
            && b[19] == b'.'
            && b[23] == b'Z'
            && js::parse_iso(s).is_some();
        if iso && !s.starts_with("2001-") {
            return Value::from("<now>");
        }
    }
    v
}

fn snapshot(db: &Connection) -> Value {
    let tables = [
        ("meta", "SELECT key, value FROM meta ORDER BY key"),
        ("files", "SELECT path, scope, mtime_ms, size, title, aliases, indexed_at, virtual FROM files ORDER BY path"),
        ("notes", "SELECT path, scope, type, title, tags, aliases, headings, body FROM notes ORDER BY path, body"),
        ("note_links", "SELECT src_path, target_raw, kind, target_path FROM note_links ORDER BY src_path, kind, target_raw"),
        ("note_embeddings", "SELECT path, chunk_idx, hex(vec), text_sha, space_fingerprint, embedded_at FROM note_embeddings ORDER BY path, chunk_idx"),
        ("turn_docs", "SELECT path, persona, conversation, role, turn_id, source, audience, origin, content FROM turn_docs ORDER BY path"),
        ("turn_embeddings", "SELECT path, hex(vec), text_sha, space_fingerprint, embedded_at FROM turn_embeddings ORDER BY path"),
        ("turn_index_state", "SELECT persona, conversation, last_turn_id, user_turns_indexed, indexed_at FROM turn_index_state ORDER BY persona, conversation"),
    ];
    let mut out = serde_json::Map::new();
    for (t, sql) in tables {
        let mut q = db.prepare(sql).unwrap();
        let n = q.column_count();
        let mut rows = q.query([]).unwrap();
        let mut list = vec![];
        while let Some(r) = rows.next().unwrap() {
            let row: Vec<Value> = (0..n)
                .map(|i| {
                    norm(match r.get_ref(i).unwrap() {
                        ValueRef::Null => Value::Null,
                        ValueRef::Integer(v) => Value::from(v),
                        ValueRef::Real(v) => Value::from(v),
                        ValueRef::Text(t) => Value::from(String::from_utf8(t.to_vec()).unwrap()),
                        ValueRef::Blob(_) => panic!("blob in snapshot"),
                    })
                })
                .collect();
            list.push(Value::from(row));
        }
        out.insert(t.into(), Value::from(list));
    }
    let uv: i64 = db
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    out.insert("user_version".into(), json!([uv]));
    Value::Object(out)
}

fn turn_of(v: &Value) -> Turn {
    Turn {
        id: v["id"].as_i64().unwrap(),
        persona: v["persona"].as_str().unwrap().into(),
        conversation: v["conversation"].as_str().unwrap().into(),
        role: if v["role"] == "user" {
            Role::User
        } else {
            Role::Assistant
        },
        text: v["text"].as_str().unwrap().into(),
        created_at: UNIX_EPOCH
            + Duration::from_millis(js::parse_iso(v["createdAt"].as_str().unwrap()).unwrap() as u64),
        embeddable: true,
        source: FactSource::parse(v["source"].as_str().unwrap()),
        origin: TurnOrigin::parse(v["origin"].as_str().unwrap()),
    }
}

fn floats(v: &Value) -> Vec<f32> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_f64().unwrap() as f32)
        .collect()
}

fn pairs(v: Vec<(String, String)>) -> Value {
    Value::from(
        v.into_iter()
            .map(|(a, b)| json!([a, b]))
            .collect::<Vec<_>>(),
    )
}

fn refreshed(r: Refreshed) -> Value {
    json!({"indexed": r.indexed, "removed": r.removed})
}

fn utf16_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

#[test]
fn writer_replays_typescript_step_for_step() {
    let f = fixture("writer.json");
    let spaces: HashMap<String, Space> = f["spaces"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| {
            (
                k.clone(),
                Space {
                    fingerprint: v["fingerprint"].as_str().unwrap().into(),
                    legacy_gemini: v["legacy"].as_bool().unwrap(),
                },
            )
        })
        .collect();
    let sp = |o: &Value| o["space"].as_str().map(|k| &spaces[k]);
    let dir = tempfile::tempdir().unwrap();
    let persona = dir.path().join("persona");
    std::fs::create_dir(&persona).unwrap();
    let ix = open(&dir.path().join("idx/p.sqlite")).unwrap();
    let mut expected = Value::Null;
    let steps = f["steps"].as_array().unwrap();
    for (i, (o, step)) in f["ops"].as_array().unwrap().iter().zip(steps).enumerate() {
        let s = |k: &str| o[k].as_str().unwrap();
        let result = match s("op") {
            "write" => {
                let p = persona.join(s("path"));
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                let bytes = match o["hex"].as_str() {
                    Some(h) => (0..h.len())
                        .step_by(2)
                        .map(|j| u8::from_str_radix(&h[j..j + 2], 16).unwrap())
                        .collect(),
                    None => s("content").as_bytes().to_vec(),
                };
                std::fs::write(&p, bytes).unwrap();
                let ms = o["mtimeMs"].as_u64().unwrap();
                std::fs::File::options()
                    .write(true)
                    .open(&p)
                    .unwrap()
                    .set_modified(UNIX_EPOCH + Duration::from_millis(ms))
                    .unwrap();
                Value::Null
            }
            "delete" => {
                std::fs::remove_file(persona.join(s("path"))).unwrap();
                Value::Null
            }
            "refresh" => refreshed(
                ix.refresh_stale(&persona, o["force"].as_bool().unwrap())
                    .unwrap(),
            ),
            "rebuild" => refreshed(ix.rebuild(&persona).unwrap()),
            "upsertVirtual" => {
                let note = VirtualNote {
                    scope: s("scope").into(),
                    title: s("title").into(),
                    body: s("body").into(),
                };
                ix.upsert_virtual_note(s("path"), &note, o["indexedAt"].as_str())
                    .unwrap();
                Value::Null
            }
            "removeVirtual" => {
                ix.remove_virtual_note(s("path")).unwrap();
                Value::Null
            }
            "virtualText" => ix
                .virtual_text(s("path"))
                .unwrap()
                .map(Value::from)
                .unwrap_or(Value::Null),
            "virtualBodies" => {
                let mut v: Vec<(String, String)> = ix
                    .virtual_bodies(o["prefix"].as_str())
                    .unwrap()
                    .into_iter()
                    .collect();
                v.sort_by(|a, b| {
                    utf16_cmp(&format!("{},{}", a.0, a.1), &format!("{},{}", b.0, b.1))
                });
                pairs(v)
            }
            "sync" => {
                let desired: Vec<(String, VirtualNote)> = o["desired"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|d| {
                        (
                            d[0].as_str().unwrap().into(),
                            VirtualNote {
                                scope: d[1]["scope"].as_str().unwrap().into(),
                                title: d[1]["title"].as_str().unwrap().into(),
                                body: d[1]["body"].as_str().unwrap().into(),
                            },
                        )
                    })
                    .collect();
                let r = ix.sync_virtual_notes_under(s("prefix"), &desired).unwrap();
                json!({"upserted": r.upserted, "removed": r.removed})
            }
            "upsertTurn" => {
                let t = turn_of(&o["turn"]);
                let vec = o.get("vec").map(floats);
                let emb = match (&vec, o["sha"].as_str()) {
                    (Some(v), Some(sha)) => Some((v.as_slice(), sha)),
                    _ => None,
                };
                ix.upsert_turn(&t, emb, sp(o)).unwrap();
                json!({"path": turn_path(&t.persona, &t.conversation, t.id), "rendered": render_turn_for_index(&t)})
            }
            "redact" => Value::from(ix.redact_turn(&turn_of(&o["turn"])).unwrap()),
            "deleteConversation" => {
                ix.delete_conversation_turns(s("persona"), s("conversation"))
                    .unwrap();
                Value::Null
            }
            "turnSha" => ix
                .turn_embedding_sha(s("path"), sp(o))
                .unwrap()
                .map(Value::from)
                .unwrap_or(Value::Null),
            "quarantine" => {
                ix.quarantine_turn_embedding(s("path"), sp(o)).unwrap();
                Value::Null
            }
            "missing" => pairs(
                ix.turns_missing_embeddings(
                    s("persona"),
                    o["limit"].as_f64().unwrap().floor() as i64,
                    sp(o),
                )
                .unwrap(),
            ),
            "state" => match ix
                .turn_index_state(s("persona"), s("conversation"))
                .unwrap()
            {
                Some(st) => json!({
                    "persona": st.persona,
                    "conversation": st.conversation,
                    "lastTurnId": st.last_turn_id,
                    "userTurnsIndexed": st.user_turns_indexed,
                    "indexedAt": "<now>",
                }),
                None => Value::Null,
            },
            "setState" => {
                ix.update_turn_index_state(
                    s("persona"),
                    s("conversation"),
                    o["last"].as_f64().unwrap().floor() as i64,
                    o["users"].as_f64().unwrap().floor() as i64,
                )
                .unwrap();
                Value::Null
            }
            "upsertEmbedding" => {
                ix.upsert_embedding(
                    s("path"),
                    o["chunk"].as_i64().unwrap(),
                    &floats(&o["vec"]),
                    s("sha"),
                    sp(o),
                )
                .unwrap();
                Value::Null
            }
            "embeddingSha" => ix
                .embedding_sha(s("path"), o["chunk"].as_i64().unwrap(), sp(o))
                .unwrap()
                .map(Value::from)
                .unwrap_or(Value::Null),
            "count" => Value::from(ix.embedding_count(sp(o)).unwrap()),
            "prune" => {
                ix.prune_note_embedding_chunks(s("path"), o["count"].as_i64().unwrap())
                    .unwrap();
                Value::Null
            }
            "removeObsolete" => {
                ix.remove_obsolete_embedding_spaces(&spaces[s("space")])
                    .unwrap();
                Value::Null
            }
            "clear" => {
                ix.clear_embeddings().unwrap();
                Value::Null
            }
            "paths" => Value::from(ix.all_note_paths().unwrap()),
            "turnDocs" => pairs(ix.all_turn_documents().unwrap()),
            other => panic!("unknown op {other}"),
        };
        assert_eq!(result, step["result"], "step {i} ({}) result", s("op"));
        if !step["tables"].is_null() {
            expected = step["tables"].clone();
        }
        let got = snapshot(&ix.db);
        for (t, v) in expected.as_object().unwrap() {
            assert_eq!(got[t], *v, "step {i} ({}) table {t}", s("op"));
        }
        assert_eq!(got, expected, "step {i} ({}) tables", s("op"));
    }
}

#[test]
fn self_heals_match_typescript() {
    let f = fixture("writer.json");
    let dir = tempfile::tempdir().unwrap();
    for (i, h) in f["heals"].as_array().unwrap().iter().enumerate() {
        let p = dir.path().join(format!("{i}.sqlite"));
        let setup = h["setup"].as_str().unwrap();
        if !setup.is_empty() {
            Connection::open(&p).unwrap().execute_batch(setup).unwrap();
        }
        let ix = open(&p).unwrap();
        let name = h["name"].as_str().unwrap();
        assert_eq!(snapshot(&ix.db), h["tables"], "heal {name}: tables");
        for (t, cols) in h["columns"].as_object().unwrap() {
            assert_eq!(
                Value::from(ix.columns(t).unwrap()),
                *cols,
                "heal {name}: {t} columns"
            );
        }
    }
}

#[test]
fn the_rust_reader_takes_a_rust_written_index_as_fresh() {
    let dir = tempfile::tempdir().unwrap();
    let persona = dir.path().join("persona");
    std::fs::create_dir_all(persona.join("kb")).unwrap();
    std::fs::write(persona.join("kb/a.md"), "---\ntitle: A\n---\n[[b]]").unwrap();
    std::fs::write(persona.join("kb/b.md"), "b").unwrap();
    let path = dir.path().join("idx/p.sqlite");
    let ix = open(&path).unwrap();
    // Before indexing, the reader must hand the refresh back to a writer.
    assert_eq!(
        crate::memory::index::open(&path)
            .unwrap()
            .files_fresh(&persona),
        Some(false)
    );
    assert_eq!(
        ix.refresh_stale(&persona, false).unwrap(),
        Refreshed {
            indexed: 2,
            removed: 0
        }
    );
    let reader = crate::memory::index::open(&path).expect("reader accepts the stamp");
    assert_eq!(reader.files_fresh(&persona), Some(true));
}

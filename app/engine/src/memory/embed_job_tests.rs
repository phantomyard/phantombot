//! The Rust embedding job against goldens recorded from the TypeScript one
//! (tests/contract/record-embed-goldens.ts).

use super::*;
use crate::memory::api::{FactSource, Role, Turn, TurnOrigin};
use crate::memory::config::Embeddings;
use crate::memory::index_write::{
    open as open_index, render_turn_for_index, turn_path, VirtualNote,
};
use rusqlite::types::ValueRef;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::time::{Duration, UNIX_EPOCH};

fn fixture() -> Value {
    let p =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/embed/embed.json");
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

/// The recorder's stub embedder: text length (UTF-16), 1, -2.5 — or a
/// scripted failure by mode.
struct Stub {
    mode: String,
}

impl Embedder for Stub {
    fn embed(&self, text: &str) -> Result<Vec<f32>, String> {
        match self.mode.as_str() {
            "fail" => return Err("provider down".into()),
            "reject" => {
                return Err("HTTP 400: maximum context length exceeded".into());
            }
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
        Ok(vec![len_utf16(text) as f32, 1.0, -2.5])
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
            "note_embeddings",
            "SELECT path, chunk_idx, hex(vec), text_sha, space_fingerprint, embedded_at FROM note_embeddings ORDER BY path, chunk_idx",
        ),
        (
            "turn_embeddings",
            "SELECT path, hex(vec), text_sha, space_fingerprint, embedded_at FROM turn_embeddings ORDER BY path",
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

fn floats(v: &Value) -> Vec<f32> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_f64().unwrap() as f32)
        .collect()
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
            + Duration::from_millis(
                crate::js::parse_iso(v["createdAt"].as_str().unwrap()).unwrap() as u64,
            ),
        embeddable: true,
        source: FactSource::parse(v["source"].as_str().unwrap()),
        origin: TurnOrigin::parse(v["origin"].as_str().unwrap()),
    }
}

fn progress_json(p: &[EmbedProgress]) -> Value {
    Value::from(
        p.iter()
            .map(|x| json!({"done": x.done, "total": x.total, "path": x.path}))
            .collect::<Vec<_>>(),
    )
}

#[test]
fn chunk_text_and_sha256_match_typescript() {
    let f = fixture();
    for c in f["chunks"].as_array().unwrap() {
        let text = c["text"].as_str().unwrap();
        let max = c["maxChars"].as_f64().unwrap().floor() as i64;
        let got = chunk_text(text, max);
        match c.get("error") {
            Some(err) => {
                assert_eq!(
                    got.as_ref().err().map(String::as_str),
                    Some(err.as_str().unwrap()),
                    "chunkText({text:?}, {max}) error"
                );
            }
            None => {
                let want: Vec<String> = c["chunks"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|x| x.as_str().unwrap().to_string())
                    .collect();
                assert_eq!(got.unwrap(), want, "chunkText({text:?}, {max})");
            }
        }
    }
    for c in f["shas"].as_array().unwrap() {
        assert_eq!(
            sha256(c["s"].as_str().unwrap()),
            c["sha"].as_str().unwrap(),
            "sha256({:?})",
            c["s"].as_str().unwrap()
        );
    }
}

#[test]
fn embed_job_replays_typescript_step_for_step() {
    let f = fixture();
    let sp = space();
    assert_eq!(
        sp.fingerprint,
        f["space"].as_str().unwrap(),
        "space fingerprint"
    );

    let dir = tempfile::tempdir().unwrap();
    let persona = dir.path().join("persona");
    std::fs::create_dir(&persona).unwrap();
    let index_path = dir.path().join("idx/p.sqlite");
    let ix = open_index(&index_path).unwrap();
    let db = Connection::open(&index_path).unwrap();
    let mut expected = Value::Null;

    let ops = f["ops"].as_array().unwrap();
    let steps = f["steps"].as_array().unwrap();
    for (i, (o, step)) in ops.iter().zip(steps).enumerate() {
        let s = |k: &str| o[k].as_str().unwrap();
        let result = match s("op") {
            "write" => {
                let p = persona.join(s("path"));
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(&p, s("content")).unwrap();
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
            "refresh" => {
                ix.refresh_stale(&persona, false).unwrap();
                Value::Null
            }
            "upsertVirtual" => {
                let note = VirtualNote {
                    scope: "memory".into(),
                    title: s("title").into(),
                    body: s("body").into(),
                };
                ix.upsert_virtual_note(s("path"), &note, None).unwrap();
                Value::Null
            }
            "upsertEmbedding" => {
                ix.upsert_embedding(
                    s("path"),
                    o["chunk"].as_i64().unwrap(),
                    &floats(&o["vec"]),
                    s("sha"),
                    Some(&sp),
                )
                .unwrap();
                Value::Null
            }
            "upsertTurn" => {
                let t = turn_of(&o["turn"]);
                let vec = o.get("vec").map(floats);
                let sha = o["sha"].as_str();
                let emb = match (&vec, sha) {
                    (Some(v), Some(sha)) => Some((v.as_slice(), sha)),
                    _ => None,
                };
                ix.upsert_turn(&t, emb, Some(&sp)).unwrap();
                json!({
                    "path": turn_path(&t.persona, &t.conversation, t.id),
                    "rendered": render_turn_for_index(&t),
                })
            }
            "embedJob" => {
                let mode = s("embedder");
                let stub = Stub { mode: mode.into() };
                let space_ref = if o["space"] == false { None } else { Some(&sp) };
                let mut progress: Vec<EmbedProgress> = vec![];
                let mut sink = |p: &EmbedProgress| progress.push(p.clone());
                let r = run_embed_job(RunEmbedJobInput {
                    persona_dir: &persona,
                    index: &ix,
                    embedder: &stub,
                    max_chunk_chars: o["maxChunkChars"].as_i64().unwrap(),
                    force: o["force"].as_bool().unwrap_or(false),
                    space: space_ref,
                    on_progress: Some(&mut sink),
                })
                .unwrap();
                json!({
                    "totalFiles": r.total_files,
                    "totalChunks": r.total_chunks,
                    "embeddedChunks": r.embedded_chunks,
                    "skippedChunks": r.skipped_chunks,
                    "failedChunks": r.failed_chunks,
                    "totalNotes": r.total_notes,
                    "embedded": r.embedded,
                    "skipped": r.skipped,
                    "failed": r.failed,
                    "errors": r.errors.iter().map(|e| json!({"path": e.path, "chunkIdx": e.chunk_idx, "error": e.error})).collect::<Vec<_>>(),
                    "progress": progress_json(&progress),
                })
            }
            "turnEmbedJob" => {
                let stub = Stub {
                    mode: s("embedder").into(),
                };
                let space_ref = if o["space"] == false { None } else { Some(&sp) };
                let mut progress: Vec<EmbedProgress> = vec![];
                let mut sink = |p: &EmbedProgress| progress.push(p.clone());
                let r = run_turn_embed_job(RunTurnEmbedJobInput {
                    index: &ix,
                    embedder: &stub,
                    space: space_ref,
                    on_progress: Some(&mut sink),
                })
                .unwrap();
                json!({
                    "totalTurns": r.total_turns,
                    "embedded": r.embedded,
                    "failed": r.failed,
                    "errors": r.errors.iter().map(|e| json!({"path": e.path, "error": e.error})).collect::<Vec<_>>(),
                    "progress": progress_json(&progress),
                })
            }
            "preflight" => {
                let stub = Stub {
                    mode: s("embedder").into(),
                };
                let r = run_embedding_preflight(
                    &persona,
                    &ix,
                    &stub,
                    o["maxChunkChars"].as_i64().unwrap(),
                )
                .unwrap();
                let mut m = serde_json::Map::new();
                m.insert("ok".into(), Value::from(r.ok));
                if let Some(p) = r.path {
                    m.insert("path".into(), Value::from(p));
                }
                if let Some(e) = r.error {
                    m.insert("error".into(), Value::from(e));
                }
                Value::Object(m)
            }
            other => panic!("unknown op {other}"),
        };
        assert_eq!(result, step["result"], "step {i} ({}) result", s("op"));
        if !step["tables"].is_null() {
            expected = step["tables"].clone();
        }
        let got = snapshot(&db);
        assert_eq!(got, expected, "step {i} ({}) tables", s("op"));
    }
}

#[test]
fn preflight_cases_match_typescript() {
    let f = fixture();
    for (i, c) in f["preflightCases"].as_array().unwrap().iter().enumerate() {
        let dir = tempfile::tempdir().unwrap();
        let persona = dir.path().join("persona");
        std::fs::create_dir(&persona).unwrap();
        for n in c["notes"].as_array().unwrap() {
            let p = persona.join(n.as_str().unwrap());
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            let name = n.as_str().unwrap();
            std::fs::write(&p, format!("---\ntitle: {name}\n---\n{name} body\n")).unwrap();
        }
        let ix = open_index(&dir.path().join("idx/p.sqlite")).unwrap();
        if !c["indexed"].as_array().unwrap().is_empty() {
            ix.refresh_stale(&persona, false).unwrap();
        }
        if let Some(t) = c.get("turn") {
            ix.upsert_turn(&turn_of(t), None, None).unwrap();
        }
        let stub = Stub {
            mode: c["embedder"].as_str().unwrap().into(),
        };
        let r = run_embedding_preflight(&persona, &ix, &stub, 10).unwrap();
        let mut m = serde_json::Map::new();
        m.insert("ok".into(), Value::from(r.ok));
        if let Some(p) = r.path {
            m.insert("path".into(), Value::from(p));
        }
        if let Some(e) = r.error {
            m.insert("error".into(), Value::from(e));
        }
        assert_eq!(
            Value::Object(m),
            c["result"],
            "preflight case {i} ({})",
            c["name"].as_str().unwrap()
        );
    }
}

//! The Rust heartbeat/nightly mechanical steps against goldens recorded from
//! the TypeScript (tests/contract/record-heartbeat-goldens.ts).

use super::api::{AppendJournal, DrawerKind, FactSource, Journal, JournalSource, Result};
use super::drawer_export::{
    export_drawer_markdown, render_entry_markdown, verify_drawer_round_trip, ExportOptions,
};
use super::drawer_index::sync_drawer_index;
use super::drawer_ingest::{parse_drawer, IngestResult};
use super::drawer_retire::retire_drawers;
use super::drawer_sync::{drawer_section, render_drawer, sync_drawers, DrawerSyncResult};
use super::drawers::{FileDrawerEntry, DRAWER_KINDS};
use super::heartbeat::{
    check_staleness, expire_scheduler_commitments, extract_recent_section, promote_tagged_lines,
    Promoted,
};
use super::index_write;
use super::journal_ingest::{absorb_day, ingest_journal_markdown, parse_journal_line};
use super::journal_render::{index_open_day, render_closed_days, JournalRenderResult};
use super::nightly_maintenance::expire_junk_commitments;
use super::nightly_maintenance::normalise_commitment;
use super::store;
use rusqlite::types::ValueRef;
use rusqlite::Connection;
use serde_json::{json, Map, Value};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const PERSONA: &str = "p";

fn fixture(name: &str) -> Value {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/heartbeat")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
}

fn at(iso: &str) -> SystemTime {
    let ms = crate::js::parse_iso(iso).unwrap();
    UNIX_EPOCH + Duration::from_millis(ms as u64)
}

fn now_of(f: &Value) -> SystemTime {
    at(f["now"].as_str().unwrap())
}

fn s(v: &Value) -> String {
    v.as_str().unwrap().to_string()
}

fn kind_of(v: &Value) -> DrawerKind {
    DrawerKind::parse(v.as_str().unwrap()).unwrap()
}

/// A deterministic mtime for seeded files.
fn set_mtime(path: &Path, t: SystemTime) {
    let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    f.set_modified(t).unwrap();
}

fn write_file(path: &Path, text: &str, mtime: SystemTime) {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(path, text).unwrap();
    set_mtime(path, mtime);
}

/// Dump a query as JSON rows (column order from the statement; NULL → null,
/// integral reals as integers so a JS JSON number compares equal).
fn dump(db: &Connection, sql: &str) -> Vec<Value> {
    let mut st = db.prepare(sql).unwrap();
    let cols: Vec<String> = st.column_names().iter().map(|s| s.to_string()).collect();
    let mut rows = st.query([]).unwrap();
    let mut out = Vec::new();
    while let Some(r) = rows.next().unwrap() {
        let mut m = Map::new();
        for (i, name) in cols.iter().enumerate() {
            let v = match r.get_ref(i).unwrap() {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(n) => json!(n),
                ValueRef::Real(f) => {
                    if f.fract() == 0.0 && f.abs() < 9e15 {
                        json!(f as i64)
                    } else {
                        json!(f)
                    }
                }
                ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
                ValueRef::Blob(_) => Value::Null,
            };
            m.insert(name.clone(), v);
        }
        out.push(Value::Object(m));
    }
    out
}

fn ingest_json(r: &IngestResult) -> Value {
    json!({
        "kind": r.kind.as_str(),
        "path": r.path,
        "parsed": r.parsed,
        "inserted": r.inserted,
        "reaffirmed": r.reaffirmed,
    })
}

fn sync_json(r: &DrawerSyncResult) -> Value {
    json!({
        "ingested": r.ingested.iter().map(ingest_json).collect::<Vec<_>>(),
        "unchanged": r.unchanged.iter().map(|k| k.as_str()).collect::<Vec<_>>(),
        "missing": r.missing.iter().map(|k| k.as_str()).collect::<Vec<_>>(),
    })
}

fn parsed_json(p: &super::drawer_ingest::ParsedDrawerEntry) -> Value {
    let mut m = Map::new();
    m.insert("content".into(), json!(p.content));
    if let Some(d) = &p.date {
        m.insert("date".into(), json!(d));
    }
    if let Some((k, id)) = &p.id_marker {
        m.insert("idMarker".into(), json!({"kind": k, "id": id}));
    }
    Value::Object(m)
}

fn promoted_json(p: &Promoted) -> Value {
    json!({"drawer": p.drawer, "line": p.line})
}

fn journal_entry_json(p: &super::journal_ingest::ParsedJournalLine) -> Value {
    let mut m = Map::new();
    m.insert("content".into(), json!(p.content));
    m.insert("tags".into(), json!(p.tags));
    if let Some(min) = p.minutes {
        m.insert("minutes".into(), json!(min));
    }
    m.insert("source".into(), json!(p.source.as_str()));
    Value::Object(m)
}

fn absorb_json(r: &super::journal_ingest::JournalIngestResult) -> Value {
    json!({"date": r.date, "parsed": r.parsed, "inserted": r.inserted, "merged": r.merged})
}

fn render_json(r: &JournalRenderResult) -> Value {
    json!({
        "rendered": r.rendered,
        "failed": r.failed,
        "pruned": r.pruned,
        "backlogDays": r.backlog_days,
    })
}

fn seed_drawer_files(dir: &Path, files: &Value, mtime: SystemTime) {
    for (kind, text) in files.as_object().unwrap() {
        write_file(
            &dir.join("memory").join(format!("{kind}.md")),
            text.as_str().unwrap(),
            mtime,
        );
    }
}

#[test]
fn drawer_parse_sync_export_index_match_typescript() {
    let f = fixture("drawer.json");
    let now = now_of(&f);
    let mtime = at(f["mtime"].as_str().unwrap());

    // Pure parser samples.
    for s in f["parseSamples"].as_array().unwrap() {
        let got: Vec<Value> = parse_drawer(s["text"].as_str().unwrap())
            .iter()
            .map(parsed_json)
            .collect();
        assert_eq!(Value::Array(got), s["entries"], "sample {}", s["name"]);
    }

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("personas").join(PERSONA);
    seed_drawer_files(&dir, &f["drawerFiles"], mtime);
    let db_path = tmp.path().join("memory.sqlite");
    let store = store::open(&db_path).unwrap();

    let first = sync_drawers(&store, &dir, PERSONA, false, now).unwrap();
    assert_eq!(sync_json(&first), f["sync"]["first"]);
    let second = sync_drawers(&store, &dir, PERSONA, false, now).unwrap();
    assert_eq!(sync_json(&second), f["sync"]["second"]);
    let forced = sync_drawers(&store, &dir, PERSONA, true, now).unwrap();
    assert_eq!(sync_json(&forced), f["sync"]["forced"]);

    assert_eq!(
        Value::Array(dump(
            &store.db,
            "SELECT * FROM drawer_entries ORDER BY kind, id"
        )),
        f["rowsAfterSync"]
    );
    assert_eq!(
        Value::Array(dump(
            &store.db,
            "SELECT * FROM drawer_sync_state ORDER BY path"
        )),
        f["syncState"]
    );

    // Exports + round trips.
    for kind in DRAWER_KINDS {
        let got = &f["exports"][kind.as_str()];
        let opts = ExportOptions::default();
        assert_eq!(
            export_drawer_markdown(&store, PERSONA, kind, &opts).unwrap(),
            s(&got["markdown"])
        );
        let with_id = ExportOptions {
            with_id: true,
            ..Default::default()
        };
        assert_eq!(
            export_drawer_markdown(&store, PERSONA, kind, &with_id).unwrap(),
            s(&got["withId"])
        );
        let trip = verify_drawer_round_trip(&store, PERSONA, kind, &opts).unwrap();
        assert_eq!(
            json!({
                "rows": trip.rows, "parsed": trip.parsed, "missing": trip.missing,
                "extra": trip.extra, "ok": trip.ok, "markdown": trip.markdown,
            }),
            got["roundTrip"]
        );
    }

    // renderEntryMarkdown on the first six rows of `list(persona)`.
    let listed = store.drawer_list(PERSONA, None).unwrap();
    let got_entries: Vec<Value> = listed
        .iter()
        .take(6)
        .map(|e| {
            json!({
                "id": e.id,
                "one": render_entry_markdown(e, false),
                "withId": render_entry_markdown(e, true),
            })
        })
        .collect();
    assert_eq!(Value::Array(got_entries), f["renderedEntries"]);

    // renderDrawer + drawerSection.
    let decisions = render_drawer(&store, PERSONA, DrawerKind::Decisions, None, now).unwrap();
    assert_eq!(json!(decisions), f["renderDrawer"]["decisions"]);
    let one = render_drawer(&store, PERSONA, DrawerKind::Commitments, Some(1), now).unwrap();
    assert_eq!(json!(one), f["renderDrawer"]["empty"]);
    let index_path = tmp.path().join("index.sqlite");
    let section = drawer_section(
        &store,
        &dir,
        PERSONA,
        DrawerKind::Decisions,
        None,
        now,
        None,
        &index_path,
    )
    .unwrap();
    assert_eq!(
        json!({"kind": section.kind.as_str(), "text": section.text, "from": section.from}),
        f["section"]
    );

    // Drawer rows into the search index.
    let w = index_write::open(&index_path).unwrap();
    let sync = sync_drawer_index(&w, &store, PERSONA).unwrap();
    let again = sync_drawer_index(&w, &store, PERSONA).unwrap();
    assert_eq!(
        json!({"upserted": sync.upserted, "removed": sync.removed,
               "again": {"upserted": again.upserted, "removed": again.removed}}),
        f["drawerIndex"]
    );
    drop(w);
    let idx = Connection::open(&index_path).unwrap();
    let notes = dump(
        &idx,
        "SELECT f.path AS path, f.scope AS scope, f.title AS title, n.title AS noteTitle, n.body AS body, f.virtual AS virtual FROM files f JOIN notes n ON n.path = f.path ORDER BY f.path",
    );
    assert_eq!(Value::Array(notes), f["virtualNotes"]);

    // Retirement on a fresh copy.
    let rdir = tmp.path().join("retire").join("personas").join(PERSONA);
    seed_drawer_files(&rdir, &f["drawerFiles"], mtime);
    let rstore = store::open(&tmp.path().join("retire.sqlite")).unwrap();
    sync_drawers(&rstore, &rdir, PERSONA, false, now).unwrap();
    let retired = retire_drawers(&rstore, &rdir, PERSONA, None, now).unwrap();
    let got: Vec<Value> = retired
        .iter()
        .map(|r| {
            let archived = r.archived_to.as_ref().map(|p| {
                let norm = p.replace('\\', "/");
                let parts: Vec<&str> = norm.split('/').collect();
                parts[parts.len().saturating_sub(2)..].join("/")
            });
            json!({"kind": r.kind.as_str(), "path": r.path, "status": r.status,
                   "entries": r.entries, "archivedTo": archived})
        })
        .collect();
    assert_eq!(Value::Array(got), f["retire"]["first"]);
    let again = retire_drawers(&rstore, &rdir, PERSONA, None, now).unwrap();
    let got: Vec<Value> = again
        .iter()
        .map(|r| json!({"kind": r.kind.as_str(), "path": r.path, "status": r.status}))
        .collect();
    assert_eq!(Value::Array(got), f["retire"]["again"]);

    // Archive file list (relative, sorted).
    fn walk(root: &Path, rel: &str, out: &mut Vec<String>) {
        let abs = if rel.is_empty() {
            root.to_path_buf()
        } else {
            root.join(rel)
        };
        let mut names: Vec<String> = std::fs::read_dir(&abs)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        names.sort();
        for n in names {
            let child = if rel.is_empty() {
                n.clone()
            } else {
                format!("{rel}/{n}")
            };
            if abs.join(&n).is_dir() {
                walk(root, &child, out);
            } else {
                out.push(child);
            }
        }
    }
    let mut files = Vec::new();
    walk(&rdir, "", &mut files);
    let files: Vec<String> = files
        .into_iter()
        .map(|f| {
            f.replace('\\', "/")
                .replace(&rdir.display().to_string().replace('\\', "/"), "")
                .trim_start_matches('/')
                .to_string()
        })
        .collect();
    // The walk already collected paths relative to `rdir`; build the archive
    // comparison from the relative tree only.
    let mut files: Vec<String> = files;
    files.sort();
    files.dedup();
    assert_eq!(json!(files), f["retire"]["files"]);
    assert_eq!(
        Value::Array(dump(
            &rstore.db,
            "SELECT * FROM drawer_hold_state ORDER BY path"
        )),
        f["retire"]["holds"]
    );
}

#[test]
fn journal_ingest_and_render_match_typescript() {
    let f = fixture("journal.json");
    let df = fixture("drawer.json");
    let now = now_of(&df);
    let mtime = at(df["mtime"].as_str().unwrap());

    // Parser samples.
    for case in f["lines"].as_array().unwrap() {
        let parsed = parse_journal_line(case["line"].as_str().unwrap());
        let got = match &parsed {
            Some(p) => journal_entry_json(p),
            None => Value::Null,
        };
        let want = case.get("parsed").cloned().unwrap_or(Value::Null);
        assert_eq!(got, want, "line {:?}", case["line"]);
    }

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("personas").join(PERSONA);
    let db_path = tmp.path().join("journal.sqlite");
    let store = store::open(&db_path).unwrap();

    let lines: Vec<String> = f["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| s(&c["line"]))
        .collect();
    let text = lines.join("\n");
    let first = ingest_journal_markdown(&store, PERSONA, "2026-12-21", &text).unwrap();
    assert_eq!(absorb_json(&first), f["ingest"]["first"]);
    let again = ingest_journal_markdown(&store, PERSONA, "2026-12-21", &text).unwrap();
    assert_eq!(absorb_json(&again), f["ingest"]["again"]);

    // Daily file for absorb.
    write_file(
        &dir.join("memory").join("2026-12-20.md"),
        f["dailyFiles"]["2026-12-20"].as_str().unwrap(),
        mtime,
    );
    let opt_json = |o: &Option<super::journal_ingest::JournalIngestResult>| match o {
        Some(r) => absorb_json(r),
        None => Value::Null,
    };
    let absorbed = absorb_day(&store, &dir, PERSONA, "2026-12-20").unwrap();
    assert_eq!(opt_json(&absorbed), f["absorb"]["absorbed"]);
    let absorbed_again = absorb_day(&store, &dir, PERSONA, "2026-12-20").unwrap();
    assert_eq!(opt_json(&absorbed_again), f["absorb"]["absorbedAgain"]);
    let missing = absorb_day(&store, &dir, PERSONA, "1999-01-01").unwrap();
    assert_eq!(opt_json(&missing), f["absorb"]["absorbMissing"]);

    // indexOpenDay.
    let index_path = tmp.path().join("index.sqlite");
    index_open_day(&store, PERSONA, "2026-12-21", Some(&index_path));
    let idx = Connection::open(&index_path).unwrap();
    let notes = dump(
        &idx,
        "SELECT f.path AS path, f.title AS title, f.virtual AS virtual, n.body AS body FROM files f JOIN notes n ON n.path = f.path WHERE f.path = 'memory/2026-12-21.md'",
    );
    assert_eq!(Value::Array(notes), f["openDayNote"]);

    assert_eq!(
        Value::Array(dump(&store.db, "SELECT id, persona, date, content, content_norm, tags, source, conversation, created_at FROM journal_entries ORDER BY date, created_at, id")),
        f["rowsAfterIngest"]
    );

    // renderClosedDays sequence: seeds, first pass, back-date, mismatched day.
    let today = "2026-12-21";
    let seed = |date: &str| {
        let seeds = f["seedRender"].as_array().unwrap();
        let seed = seeds.iter().find(|s| s["date"] == date).unwrap();
        let append = AppendJournal {
            persona: PERSONA.to_string(),
            date: date.to_string(),
            content: s(&seed["content"]),
            tags: seed["tags"].as_array().unwrap().iter().map(s).collect(),
            source: JournalSource::parse(&s(&seed["source"])),
            conversation: None,
            created_at: Some(at(&s(&seed["at"]))),
        };
        store.append(&append).unwrap();
    };
    seed("2026-12-18");
    let first_pass = render_closed_days(
        &store,
        &dir,
        PERSONA,
        today,
        at("2026-12-21T01:00:00.000Z"),
        Some(&index_path),
    )
    .unwrap();
    assert_eq!(render_json(&first_pass), f["render"]["firstPass"]);
    store
        .db
        .execute(
            "UPDATE journal_days SET rendered_at = ? WHERE persona = ? AND date = ?",
            rusqlite::params!["2026-12-20T01:00:00.000Z", PERSONA, "2026-12-18"],
        )
        .unwrap();
    // 2026-12-17: a recorded fingerprint that no longer matches the disk file.
    seed("2026-12-17");
    store
        .db
        .execute(
            "INSERT INTO journal_days (persona, date, rendered_at, fingerprint, entry_count) VALUES (?, ?, ?, ?, ?)",
            rusqlite::params![PERSONA, "2026-12-17", "2026-12-20T01:00:00.000Z", "deadbeef".repeat(8), 1],
        )
        .unwrap();
    write_file(
        &dir.join("memory").join("2026-12-17.md"),
        f["dailyFiles"]["2026-12-17"].as_str().unwrap(),
        mtime,
    );
    seed("2026-12-16");
    let render1 = render_closed_days(&store, &dir, PERSONA, today, now, Some(&index_path)).unwrap();
    assert_eq!(render_json(&render1), f["render"]["first"]);
    let render2 = render_closed_days(&store, &dir, PERSONA, today, now, Some(&index_path)).unwrap();
    assert_eq!(render_json(&render2), f["render"]["second"]);

    assert_eq!(
        Value::Array(dump(&store.db, "SELECT * FROM journal_days ORDER BY date")),
        f["render"]["days"]
    );
    let mut files = Map::new();
    for date in [
        "2026-12-16",
        "2026-12-17",
        "2026-12-18",
        "2026-12-19",
        "2026-12-20",
        "2026-12-21",
    ] {
        let p = dir.join("memory").join(format!("{date}.md"));
        files.insert(
            date.to_string(),
            match std::fs::read_to_string(&p) {
                Ok(t) => json!(t),
                Err(_) => Value::Null,
            },
        );
    }
    assert_eq!(Value::Object(files), f["render"]["files"]);
    assert_eq!(
        Value::Array(dump(&store.db, "SELECT id, persona, date, content, tags, source, conversation, created_at FROM journal_entries ORDER BY date, created_at, id")),
        f["render"]["rowsAfter"]
    );
}

#[test]
fn heartbeat_promote_and_hygiene_match_typescript() {
    let f = fixture("heartbeat.json");
    let df = fixture("drawer.json");
    let now = now_of(&df);
    let mtime = at(df["mtime"].as_str().unwrap());
    let tmp = tempfile::tempdir().unwrap();

    // Commitment hygiene + scheduler expiry.
    let hb = store::open(&tmp.path().join("hb.sqlite")).unwrap();
    for seed in f["seedCommitments"].as_array().unwrap() {
        let input = FileDrawerEntry {
            persona: PERSONA.to_string(),
            kind: Some(kind_of(&seed["kind"])),
            content: s(&seed["content"]),
            weight: None,
            supersedes: None,
            source: Some(FactSource::SelfObserved),
            origin: Some("seed".to_string()),
            asserted_at_ms: Some(crate::js::ms_of(at(&s(&seed["at"])))),
        };
        hb.drawer_file_entry(&input).unwrap();
    }
    let expired = expire_scheduler_commitments(&hb, PERSONA).unwrap();
    assert_eq!(json!(expired), f["expireScheduler"]);
    let h = expire_junk_commitments(&hb, PERSONA).unwrap();
    assert_eq!(
        json!({"empty": h.empty, "scheduler": h.scheduler, "duplicate": h.duplicate}),
        f["hygiene"]
    );
    let h2 = expire_junk_commitments(&hb, PERSONA).unwrap();
    assert_eq!(
        json!({"empty": h2.empty, "scheduler": h2.scheduler, "duplicate": h2.duplicate}),
        f["hygieneAgain"]
    );
    assert_eq!(
        Value::Array(dump(
            &hb.db,
            "SELECT id, kind, content, status FROM drawer_entries ORDER BY kind, id"
        )),
        f["hbRows"]
    );

    // Normalisation pairs.
    for pair in f["normalise"].as_array().unwrap() {
        let input = s(&pair[0]);
        assert_eq!(json!(normalise_commitment(&input)), pair[1]);
    }

    // promoteTaggedLines.
    let dbj = store::open(&tmp.path().join("promote.sqlite")).unwrap();
    for app in f["promoteAppends"].as_array().unwrap() {
        let append = AppendJournal {
            persona: PERSONA.to_string(),
            date: "2026-12-21".to_string(),
            content: s(&app["content"]),
            tags: app["tags"].as_array().unwrap().iter().map(s).collect(),
            source: JournalSource::parse(&s(&app["source"])),
            conversation: app.get("conversation").map(s),
            created_at: Some(at(&s(&app["at"]))),
        };
        dbj.append(&append).unwrap();
    }
    let promoted = promote_tagged_lines(&dbj, PERSONA, "2026-12-21", now).unwrap();
    assert_eq!(
        Value::Array(promoted.iter().map(promoted_json).collect()),
        f["promoted"]
    );
    let again = promote_tagged_lines(&dbj, PERSONA, "2026-12-21", now).unwrap();
    assert_eq!(
        Value::Array(again.iter().map(promoted_json).collect()),
        f["promotedAgain"]
    );
    assert_eq!(
        Value::Array(dump(&dbj.db, "SELECT id, kind, content, source, origin, asserted_at, last_reaffirmed_at, status FROM drawer_entries ORDER BY kind, id")),
        f["promotedRows"]
    );

    // Staleness + recent section.
    let dir = tmp.path().join("personas").join(PERSONA);
    write_file(
        &dir.join("MEMORY.md"),
        df["memoryMd"].as_str().unwrap(),
        mtime,
    );
    assert_eq!(
        json!(extract_recent_section(df["memoryMd"].as_str().unwrap())),
        f["recentSection"]
    );
    let stale: Vec<Value> = check_staleness(&dir, now, 48.0)
        .iter()
        .map(|s| json!({"line": s.line, "ageHours": s.age_hours}))
        .collect();
    assert_eq!(Value::Array(stale), f["stale"]);
    let stale2: Vec<Value> = check_staleness(&dir, now, 24.0)
        .iter()
        .map(|s| json!({"line": s.line, "ageHours": s.age_hours}))
        .collect();
    assert_eq!(Value::Array(stale2), f["staleCustom"]);
}

// Silence the unused import warning for the trait only used via method calls.
#[allow(unused)]
fn _keep(_: &dyn Fn() -> Result<()>) {}

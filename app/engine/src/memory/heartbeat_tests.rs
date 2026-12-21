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

use super::drawer_retire::{uncovered_file_entries, DrawerRetirement};
use super::heartbeat::run_heartbeat;
use super::nightly_maintenance::run_memory_maintenance;

fn retirement_json(r: &DrawerRetirement) -> Value {
    let mut m = Map::new();
    m.insert("kind".into(), json!(r.kind.as_str()));
    m.insert("path".into(), json!(r.path));
    m.insert("status".into(), json!(r.status));
    if let Some(e) = r.entries {
        m.insert("entries".into(), json!(e));
    }
    if let Some(a) = &r.archived_to {
        let norm = a.replace('\\', "/");
        let parts: Vec<&str> = norm.split('/').collect();
        m.insert(
            "archivedTo".into(),
            json!(parts[parts.len().saturating_sub(2)..].join("/")),
        );
    }
    if let Some(reason) = &r.reason {
        m.insert("reason".into(), json!(reason));
    }
    if let Some(f) = r.first_hold {
        m.insert("firstHold".into(), json!(f));
    }
    if let Some(s) = &r.held_since {
        m.insert("heldSince".into(), json!(s));
    }
    Value::Object(m)
}

#[test]
fn retire_held_roundtrip_gate_and_hold_state_match_typescript() {
    let f = fixture("drawer.json");
    let now = now_of(&f);
    let mtime = at(f["mtime"].as_str().unwrap());
    let tmp = tempfile::tempdir().unwrap();

    let dir = tmp.path().join("held").join("personas").join(PERSONA);
    seed_drawer_files(&dir, &f["drawerFiles"], mtime);
    let store = store::open(&tmp.path().join("held.sqlite")).unwrap();
    sync_drawers(&store, &dir, PERSONA, false, now).unwrap();

    // The marker-in-body row: exporting indents the marker and the parser
    // still reads it as one, so the round trip loses that line -> GATE 2.
    let bad_content = s(&f["retireHeld"]["badContent"]);
    let outcome = store
        .drawer_file_entry(&FileDrawerEntry {
            persona: PERSONA.to_string(),
            kind: Some(DrawerKind::Lessons),
            content: bad_content.clone(),
            weight: None,
            supersedes: None,
            source: Some(FactSource::SelfObserved),
            origin: Some("seed".to_string()),
            asserted_at_ms: Some(crate::js::ms_of(now)),
        })
        .unwrap();
    assert_eq!(json!(outcome.entry.id), f["retireHeld"]["badId"]);

    let held1 = retire_drawers(&store, &dir, PERSONA, None, now).unwrap();
    assert_eq!(
        Value::Array(held1.iter().map(retirement_json).collect()),
        f["retireHeld"]["first"]
    );
    assert_eq!(
        Value::Array(dump(
            &store.db,
            "SELECT * FROM drawer_hold_state ORDER BY path"
        )),
        f["retireHeld"]["holdsAfterFirst"]
    );
    // The file is still on disk while held.
    assert!(dir.join("memory/lessons.md").exists());

    let held2 = retire_drawers(&store, &dir, PERSONA, None, now).unwrap();
    assert_eq!(
        Value::Array(held2.iter().map(retirement_json).collect()),
        f["retireHeld"]["again"]
    );
    assert_eq!(
        Value::Array(dump(
            &store.db,
            "SELECT * FROM drawer_hold_state ORDER BY path"
        )),
        f["retireHeld"]["holdsAfterAgain"]
    );

    // Fix the row; the hold clears and the file retires.
    store
        .db
        .execute(
            "DELETE FROM drawer_entries WHERE id = ?",
            [s(&f["retireHeld"]["badId"])],
        )
        .unwrap();
    let held3 = retire_drawers(&store, &dir, PERSONA, None, now).unwrap();
    assert_eq!(
        Value::Array(held3.iter().map(retirement_json).collect()),
        f["retireHeld"]["cleared"]
    );
    assert_eq!(
        Value::Array(dump(
            &store.db,
            "SELECT * FROM drawer_hold_state ORDER BY path"
        )),
        f["retireHeld"]["holdsAfterClear"]
    );

    // GATE 1 helper: ids in the file with no row are reported, deduped.
    let text = f["drawerFiles"]["decisions"].as_str().unwrap();
    let cdir = tmp.path().join("coverage").join("personas").join(PERSONA);
    write_file(&cdir.join("memory/decisions.md"), text, mtime);
    let cstore = store::open(&tmp.path().join("coverage.sqlite")).unwrap();
    let before = uncovered_file_entries(&cstore, PERSONA, DrawerKind::Decisions, text).unwrap();
    assert!(!before.is_empty());
    sync_drawers(&cstore, &cdir, PERSONA, false, now).unwrap();
    let after = uncovered_file_entries(&cstore, PERSONA, DrawerKind::Decisions, text).unwrap();
    assert!(after.is_empty());
}

#[test]
fn run_heartbeat_matches_typescript() {
    let f = fixture("drawer.json");
    let h = fixture("heartbeat.json");
    let df = fixture("drawer.json");
    let now = now_of(&f);
    let mtime = at(f["mtime"].as_str().unwrap());
    let tmp = tempfile::tempdir().unwrap();

    let dir = tmp
        .path()
        .join("heartbeat-run")
        .join("personas")
        .join(PERSONA);
    seed_drawer_files(&dir, &f["drawerFiles"], mtime);
    write_file(
        &dir.join("MEMORY.md"),
        f["memoryMd"].as_str().unwrap(),
        mtime,
    );
    write_file(
        &dir.join("memory/2026-12-21.md"),
        "# 2026-12-21\n- [decision] shipped the port · 09:05Z\n- [lesson] brand new from a file · 12:30Z\n",
        mtime,
    );
    let run_db = tmp.path().join("run.sqlite");
    let store = store::open(&run_db).unwrap();
    for (content, tags, source, at_ms, conv) in [
        (
            "shipped the port",
            vec!["decision"],
            "self",
            "2026-12-21T09:05:00.000Z",
            None,
        ),
        (
            "machine commitment",
            vec!["commitment"],
            "task",
            "2026-12-21T08:00:00.000Z",
            None,
        ),
        (
            "tick norm",
            vec!["norm"],
            "self",
            "2026-12-21T11:00:00.000Z",
            Some("tick:7"),
        ),
    ] {
        store
            .append(&AppendJournal {
                persona: PERSONA.to_string(),
                date: "2026-12-21".to_string(),
                content: content.to_string(),
                tags: tags.iter().map(|s| s.to_string()).collect(),
                source: JournalSource::parse(source),
                conversation: conv.map(|c| c.to_string()),
                created_at: Some(at(at_ms)),
            })
            .unwrap();
    }

    let index_path = tmp.path().join("run-index.sqlite");
    let res = run_heartbeat(&store, &dir, PERSONA, "2026-12-21", now, Some(&index_path));
    let want = &f["run"];
    assert_eq!(
        Value::Array(res.promoted.iter().map(promoted_json).collect()),
        want["promoted"]
    );
    assert_eq!(
        sync_json(res.drawer_sync.as_ref().unwrap()),
        want["drawerSync"]
    );
    assert_eq!(
        Value::Array(
            res.drawer_retirement
                .as_ref()
                .unwrap()
                .iter()
                .map(retirement_json)
                .collect()
        ),
        want["drawerRetirement"]
    );
    assert_eq!(
        Value::Array(
            res.journal_ingest
                .as_ref()
                .unwrap()
                .iter()
                .map(absorb_json)
                .collect()
        ),
        want["journalIngest"]
    );
    assert_eq!(
        Value::Array(
            res.stale_recent
                .iter()
                .map(|s| json!({"line": s.line, "ageHours": s.age_hours}))
                .collect()
        ),
        want["staleRecent"]
    );
    assert_eq!(json!(res.indexed_files), want["indexedFiles"]);
    assert_eq!(
        Value::Array(dump(&store.db, "SELECT id, kind, content, status, origin, source, asserted_at, last_reaffirmed_at FROM drawer_entries ORDER BY kind, id")),
        want["rows"]
    );
    assert_eq!(
        Value::Array(dump(&store.db, "SELECT id, date, content, tags, source, conversation, created_at FROM journal_entries ORDER BY date, created_at, id")),
        want["journalRows"]
    );
    let idx = Connection::open(&index_path).unwrap();
    assert_eq!(
        Value::Array(dump(
            &idx,
            "SELECT f.path AS path, f.virtual AS virtual, f.title AS title, n.body AS body FROM files f JOIN notes n ON n.path = f.path ORDER BY f.path"
        )),
        want["notes"]
    );
    drop(idx);

    // `indexPath: None` skips the refresh and the drawer index (TS guard),
    // and still publishes the open journal day under the default index path.
    let xdg = tmp.path().join("xdg");
    let dir2 = tmp.path().join("noindex").join("personas").join(PERSONA);
    seed_drawer_files(&dir2, &f["drawerFiles"], mtime);
    write_file(
        &dir2.join("MEMORY.md"),
        f["memoryMd"].as_str().unwrap(),
        mtime,
    );
    let store2 = store::open(&tmp.path().join("noindex.sqlite")).unwrap();
    store2
        .append(&AppendJournal {
            persona: PERSONA.to_string(),
            date: "2026-12-21".to_string(),
            content: "an open day row".to_string(),
            tags: vec!["decision".to_string()],
            source: JournalSource::SelfWritten,
            conversation: None,
            created_at: Some(at("2026-12-21T09:00:00.000Z")),
        })
        .unwrap();
    let prev = std::env::var_os("XDG_DATA_HOME");
    std::env::set_var("XDG_DATA_HOME", &xdg);
    let res2 = run_heartbeat(&store2, &dir2, PERSONA, "2026-12-21", now, None);
    match prev {
        Some(v) => std::env::set_var("XDG_DATA_HOME", v),
        None => std::env::remove_var("XDG_DATA_HOME"),
    }
    assert_eq!(res2.indexed_files, 0);
    assert!(!tmp.path().join("run-index2.sqlite").exists());
    let default_ix = xdg.join("phantombot").join("memory-index").join("p.sqlite");
    let dix = Connection::open(&default_ix).unwrap();
    let notes = dump(
        &dix,
        "SELECT n.path AS path FROM files f JOIN notes n ON n.path = f.path ORDER BY f.path",
    );
    assert_eq!(
        Value::Array(notes),
        json!([{"path": "memory/2026-12-21.md"}])
    );
    let _ = h;
    let _ = df;
}

#[test]
fn run_memory_maintenance_matches_typescript_and_collects_stage_errors() {
    let df = fixture("drawer.json");
    let h = fixture("heartbeat.json");
    let now = now_of(&df);
    let mtime = at(df["mtime"].as_str().unwrap());
    let tmp = tempfile::tempdir().unwrap();

    let dir = tmp.path().join("maint").join("personas").join(PERSONA);
    write_file(
        &dir.join("MEMORY.md"),
        df["memoryMd"].as_str().unwrap(),
        mtime,
    );
    let db_path = tmp.path().join("maint.sqlite");
    {
        let store = store::open(&db_path).unwrap();
        store
            .db
            .execute(
                "INSERT INTO drawer_entries (id, persona, kind, content, content_norm, weight, status, source, asserted_at, last_reaffirmed_at) VALUES (?, ?, 'lessons', ?, ?, 0, 'active', 'self', ?, ?)",
                rusqlite::params!["0000000000000001", PERSONA, "an old lesson", "an old lesson", "2024-01-01T00:00:00.000Z", "2024-01-01T00:00:00.000Z"],
            )
            .unwrap();
        store
            .db
            .execute(
                "INSERT INTO drawer_entries (id, persona, kind, content, content_norm, weight, status, source, asserted_at, last_reaffirmed_at) VALUES (?, ?, 'commitments', ?, ?, 1, 'active', 'self', ?, ?)",
                rusqlite::params!["0000000000000002", PERSONA, "[commitment] task 9: x — fires 2026-12-22", "[commitment] task 9: x — fires 2026-12-22", "2024-01-01T00:00:00.000Z", "2024-01-01T00:00:00.000Z"],
            )
            .unwrap();
        store
            .append(&AppendJournal {
                persona: PERSONA.to_string(),
                date: "2026-12-19".to_string(),
                content: "closed day row".to_string(),
                tags: vec!["decision".to_string()],
                source: JournalSource::SelfWritten,
                conversation: None,
                created_at: Some(at("2026-12-19T06:30:00.000Z")),
            })
            .unwrap();
    }
    let idx_path = tmp.path().join("maint-index.sqlite");
    let r = run_memory_maintenance(&db_path, PERSONA, Some(&dir), now, false, Some(&idx_path));
    let want = &h["maintenance"];
    assert_eq!(json!(r.dormant), want["dormant"]);
    let ch = r.commitment_hygiene.unwrap();
    assert_eq!(
        json!({"empty": ch.empty, "scheduler": ch.scheduler, "duplicate": ch.duplicate}),
        want["commitmentHygiene"]
    );
    assert_eq!(render_json(r.journal.as_ref().unwrap()), want["journal"]);
    assert_eq!(json!(r.errors), want["errors"]);
    let store = store::open(&db_path).unwrap();
    assert_eq!(
        Value::Array(dump(&store.db, "SELECT * FROM journal_days ORDER BY date")),
        want["days"]
    );
    assert_eq!(
        Value::Array(dump(
            &store.db,
            "SELECT id, kind, status FROM drawer_entries ORDER BY kind, id"
        )),
        want["rows"]
    );

    // A database that cannot be opened yields one error PER STAGE and still
    // runs the journal stage (TS: independent try/catch blocks).
    let bad_path = tmp.path().join("not-a-db");
    std::fs::create_dir_all(&bad_path).unwrap();
    let bad = run_memory_maintenance(&bad_path, PERSONA, Some(&dir), now, false, None);
    assert_eq!(bad.errors.len(), 3, "{:?}", bad.errors);
    assert!(bad.errors[0].starts_with("dormancy sweep: "));
    assert!(bad.errors[1].starts_with("commitment hygiene: "));
    assert!(bad.errors[2].starts_with("journal render: "));
    assert_eq!(bad.dormant, 0);
    assert!(bad.commitment_hygiene.is_none());
    assert!(bad.journal.is_none());
    // skip_render drops only the journal stage.
    let bad2 = run_memory_maintenance(&bad_path, PERSONA, Some(&dir), now, true, None);
    assert_eq!(bad2.errors.len(), 2);
}

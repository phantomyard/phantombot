//! The search index WRITER (R1e part 1): the write half of `MemoryIndex`
//! in src/lib/memoryIndex.ts.
//!
//! Same file, same SQL, same self-heals and the same `user_version` stamp as
//! TypeScript, so either engine can open what the other wrote. Unrouted until
//! R9 (app/PLAN.md); until then the TypeScript writer is the one that runs and
//! this is held to it by tests/contract/record-index-goldens.ts.
//!
//! The read side (freshness checks and search) stays in index.rs/search.rs.

use super::api::{MemError, Result, Turn};
use super::config::Space;
use super::embed::encode_uri_component;
use super::index::{walk_markdown, MEMORY_INDEX_SCHEMA_VERSION};
use super::okf::{indexed_note_type, parse_okf};
use crate::js;
use regex::Regex;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::LazyLock;

/// `NOTES_SCHEMA_VERSION`.
pub const NOTES_SCHEMA_VERSION: i64 = 5;
/// `TURN_SCHEMA_VERSION`.
pub const TURN_SCHEMA_VERSION: i64 = 3;
/// `FS_CLOCK_GRACE_MS`.
const FS_CLOCK_GRACE_MS: f64 = 50.0;
/// `QUARANTINE_SHA` (orchestrator/turnIndexer.ts).
pub const QUARANTINE_SHA: &str = "quarantined:content-rejected";

/// `SCHEMA`, byte for byte.
pub const SCHEMA: &str = include_str!("index_schema.sql");

/// `TurnAudience`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Audience {
    Private,
    MultiParty,
    Public,
}

impl Audience {
    pub fn as_str(self) -> &'static str {
        match self {
            Audience::Private => "private",
            Audience::MultiParty => "multi-party",
            Audience::Public => "public",
        }
    }
}

static TG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\Atelegram:(-?[0-9]+)(?::|\z)").expect("static regex"));
static PC_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\Aphantomchat:[0-9a-fA-F]+(?::|\z)").expect("static regex"));
static CLI_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A(cli|acp)(?::|\z)").expect("static regex"));
static SYS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A(tick|system):").expect("static regex"));

/// `classifyConversationAudience`.
pub fn classify_conversation_audience(conversation: &str) -> Option<Audience> {
    if conversation.contains(":group:") {
        return Some(Audience::MultiParty);
    }
    if let Some(c) = TG_RE.captures(conversation) {
        return Some(if c[1].starts_with('-') {
            Audience::MultiParty
        } else {
            Audience::Private
        });
    }
    if PC_RE.is_match(conversation)
        || CLI_RE.is_match(conversation)
        || SYS_RE.is_match(conversation)
    {
        return Some(Audience::Private);
    }
    None
}

/// `turnAudience`: unknown shapes stamp `private`.
pub fn turn_audience(conversation: &str) -> Audience {
    classify_conversation_audience(conversation).unwrap_or(Audience::Private)
}

/// `turnPath`.
pub fn turn_path(persona: &str, conversation: &str, id: i64) -> String {
    format!(
        "turns/{persona}/{}/{id}",
        encode_uri_component(conversation)
    )
}

/// `renderTurnForIndex`.
pub fn render_turn_for_index(turn: &Turn) -> String {
    format!(
        "[{} {}]\n{}",
        turn.role.as_str(),
        js::iso(js::ms_of(turn.created_at)),
        turn.text
    )
}

static URL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\A[a-z][a-z0-9+.-]*://").expect("static regex"));

/// `posix.normalize`.
fn posix_normalize(path: &str) -> String {
    if path.is_empty() {
        return ".".into();
    }
    let absolute = path.starts_with('/');
    let trailing = path.ends_with('/');
    let mut out: Vec<&str> = vec![];
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if out.last().is_some_and(|l| *l != "..") {
                    out.pop();
                } else if !absolute {
                    out.push("..");
                }
            }
            s => out.push(s),
        }
    }
    let mut res = out.join("/");
    if res.is_empty() && !absolute {
        res = ".".into();
    }
    if !res.is_empty() && trailing {
        res.push('/');
    }
    if absolute {
        format!("/{res}")
    } else {
        res
    }
}

/// `posix.dirname`.
fn posix_dirname(path: &str) -> &str {
    if path.is_empty() {
        return ".";
    }
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/";
    }
    match trimmed.rfind('/') {
        None => ".",
        Some(0) => "/",
        Some(i) => &trimmed[..i],
    }
}

/// `resolveMdLink`.
pub fn resolve_md_link(src_path: &str, target: &str) -> Option<String> {
    if URL_RE.is_match(target) || target.starts_with('/') {
        return None;
    }
    let src = src_path.replace('\\', "/");
    let dir = posix_dirname(&src);
    let joined = format!("{dir}/{}", target.replace('\\', "/"));
    let mut rel = posix_normalize(&joined);
    if !rel.to_ascii_lowercase().ends_with(".md") {
        rel.push_str(".md");
    }
    let rel = rel.strip_prefix("./").map(str::to_string).unwrap_or(rel);
    if rel.starts_with("..") {
        return None;
    }
    Some(rel)
}

/// `prefixUpperBound`: the prefix with its last UTF-16 unit bumped by one.
fn prefix_upper_bound(prefix: &str) -> String {
    let mut units: Vec<u16> = prefix.encode_utf16().collect();
    match units.last_mut() {
        None => "\u{FFFF}".into(),
        Some(u) => {
            *u += 1;
            String::from_utf16_lossy(&units)
        }
    }
}

fn now_iso() -> String {
    js::iso(js::now_ms())
}

fn vec_blob(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

/// `embeddingRowMatchesSpace`.
fn row_matches_space(fp: Option<&str>, space: &Space) -> bool {
    fp == Some(space.fingerprint.as_str()) || (fp.is_none() && space.legacy_gemini)
}

/// `embeddingSpaceSqlPredicate`.
fn space_predicate(space: &Space, column: &str) -> String {
    if space.legacy_gemini {
        format!("({column} = ? OR {column} IS NULL)")
    } else {
        format!("{column} = ?")
    }
}

/// `TurnIndexState`.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnIndexState {
    pub persona: String,
    pub conversation: String,
    pub last_turn_id: i64,
    pub user_turns_indexed: i64,
    pub indexed_at: String,
}

/// One virtual note to publish (`upsertVirtualNote` input).
#[derive(Debug, Clone, PartialEq)]
pub struct VirtualNote {
    pub scope: String,
    pub title: String,
    pub body: String,
}

/// `{ indexed, removed }`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Refreshed {
    pub indexed: usize,
    pub removed: usize,
}

/// `{ upserted, removed }`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Synced {
    pub upserted: usize,
    pub removed: usize,
}

/// `MemoryIndex`, write side.
pub struct IndexWriter {
    pub db: Connection,
}

/// `MemoryIndex.open`: creates the file and its directory, WAL, busy
/// timeout, then the schema, the three self-heals and the file stamp.
pub fn open(path: &Path) -> Result<IndexWriter> {
    crate::test_guard::assert_test_writable(&path.to_string_lossy(), "memory index")
        .map_err(MemError)?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| MemError(format!("index dir: {e}")))?;
    }
    let db = Connection::open(path)?;
    db.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))?;
    db.busy_timeout(std::time::Duration::from_millis(5000))?;
    IndexWriter::new(db)
}

impl IndexWriter {
    /// `new MemoryIndex(db)`: pragmas must already be set on `db`.
    pub fn new(db: Connection) -> Result<IndexWriter> {
        let w = IndexWriter { db };
        w.db.execute_batch(SCHEMA)?;
        w.self_heal_embedding_schema()?;
        w.self_heal_notes_schema()?;
        w.self_heal_turn_schema()?;
        w.stamp_index_schema_version()?;
        Ok(w)
    }

    /// `inWriteTx`: one IMMEDIATE transaction, a SAVEPOINT when nested.
    fn in_write_tx<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        let nested = !self.db.is_autocommit();
        self.db.execute_batch(if nested {
            "SAVEPOINT pbot_index_tx"
        } else {
            "BEGIN IMMEDIATE"
        })?;
        match f() {
            Ok(v) => {
                self.db.execute_batch(if nested {
                    "RELEASE pbot_index_tx"
                } else {
                    "COMMIT"
                })?;
                Ok(v)
            }
            Err(e) => {
                let _ = self.db.execute_batch(if nested {
                    "ROLLBACK TO pbot_index_tx; RELEASE pbot_index_tx"
                } else {
                    "ROLLBACK"
                });
                Err(e)
            }
        }
    }

    fn columns(&self, table: &str) -> Result<Vec<String>> {
        let mut q = self.db.prepare(&format!("PRAGMA table_info({table})"))?;
        let cols = q
            .query_map([], |r| r.get::<_, String>("name"))?
            .collect::<std::result::Result<_, _>>()?;
        Ok(cols)
    }

    fn meta_version(&self, key: &str) -> Result<f64> {
        let v: Option<String> = self
            .db
            .query_row("SELECT value FROM meta WHERE key = ?", [key], |r| r.get(0))
            .optional()?;
        // `row?.value ? Number(row.value) : 0`.
        Ok(match v {
            Some(s) if !s.is_empty() => js_number(&s),
            _ => 0.0,
        })
    }

    fn stamp_meta(&self, key: &str, value: i64) -> Result<()> {
        self.db.execute(
            "INSERT INTO meta (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value.to_string()],
        )?;
        Ok(())
    }

    /// `selfHealEmbeddingSchema`.
    fn self_heal_embedding_schema(&self) -> Result<()> {
        for table in ["note_embeddings", "turn_embeddings"] {
            if !self
                .columns(table)?
                .iter()
                .any(|c| c == "space_fingerprint")
            {
                self.db.execute_batch(&format!(
                    "ALTER TABLE {table} ADD COLUMN space_fingerprint TEXT;"
                ))?;
            }
        }
        self.db.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_note_embeddings_space ON note_embeddings(space_fingerprint);\
             CREATE INDEX IF NOT EXISTS idx_turn_embeddings_space ON turn_embeddings(space_fingerprint);",
        )?;
        Ok(())
    }

    fn notes_columns_are_current(&self) -> Result<bool> {
        let cols = self.columns("notes")?;
        Ok(["type", "title", "tags", "aliases", "headings", "body"]
            .iter()
            .all(|c| cols.iter().any(|x| x == c)))
    }

    /// `selfHealNotesSchema`.
    fn self_heal_notes_schema(&self) -> Result<()> {
        let have = self.meta_version("notes_schema_version")?;
        let empty: i64 = self
            .db
            .query_row("SELECT COUNT(*) FROM files", [], |r| r.get(0))?;
        if have == NOTES_SCHEMA_VERSION as f64 && self.notes_columns_are_current()? {
            return Ok(());
        }
        if have == 0.0 && empty == 0 && self.notes_columns_are_current()? {
            return self.stamp_meta("notes_schema_version", NOTES_SCHEMA_VERSION);
        }
        self.db.execute_batch(
            "DROP TABLE IF EXISTS notes;DROP TABLE IF EXISTS files;DROP TABLE IF EXISTS note_links;",
        )?;
        self.db.execute_batch(SCHEMA)?;
        self.stamp_meta("notes_schema_version", NOTES_SCHEMA_VERSION)
    }

    /// `selfHealTurnSchema`.
    fn self_heal_turn_schema(&self) -> Result<()> {
        let have = self.meta_version("turn_schema_version")?;
        if have >= TURN_SCHEMA_VERSION as f64 {
            return Ok(());
        }
        if self.columns("turn_docs")?.iter().any(|c| c == "origin") {
            return self.stamp_meta("turn_schema_version", TURN_SCHEMA_VERSION);
        }
        self.db.execute_batch("DROP TABLE IF EXISTS turn_docs;")?;
        self.db.execute_batch(SCHEMA)?;
        self.db.execute_batch("DELETE FROM turn_index_state;")?;
        self.stamp_meta("turn_schema_version", TURN_SCHEMA_VERSION)
    }

    /// `stampIndexSchemaVersion`: never lowers the stamp.
    fn stamp_index_schema_version(&self) -> Result<()> {
        let v: i64 = self.db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if v < MEMORY_INDEX_SCHEMA_VERSION {
            self.db.execute_batch(&format!(
                "PRAGMA user_version = {MEMORY_INDEX_SCHEMA_VERSION}"
            ))?;
        }
        Ok(())
    }

    /// `rebuild`: virtual notes carried across the delete in one IMMEDIATE
    /// transaction, then a forced refresh outside it.
    pub fn rebuild(&self, persona_dir: &Path) -> Result<Refreshed> {
        self.in_write_tx(|| {
            let virtuals: Vec<(String, String, String, String, String)> = {
                let mut q = self.db.prepare(
                    "SELECT n.path AS path, f.scope AS scope, n.title AS title, n.body AS body, \
                     f.indexed_at AS indexedAt FROM files f JOIN notes n ON n.path = f.path WHERE f.virtual = 1",
                )?;
                let rows = q
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
                    .collect::<std::result::Result<_, _>>()?;
                rows
            };
            self.db.execute_batch("DELETE FROM notes; DELETE FROM files;")?;
            for (path, scope, title, body, indexed_at) in virtuals {
                self.upsert_virtual_note(
                    &path,
                    &VirtualNote { scope, title, body },
                    Some(&indexed_at),
                )?;
            }
            Ok(())
        })?;
        self.refresh_stale(persona_dir, true)
    }

    /// `refreshStale`.
    pub fn refresh_stale(&self, persona_dir: &Path, force_all: bool) -> Result<Refreshed> {
        let live = walk_markdown(persona_dir)
            .ok_or_else(|| MemError("walking memory/ and kb/ failed".into()))?;
        let mut out = Refreshed::default();
        struct Rec {
            mtime_ms: i64,
            is_virtual: bool,
            indexed_at_ms: f64,
        }
        let mut recorded: Vec<(String, Rec)> = vec![];
        {
            let mut q = self
                .db
                .prepare("SELECT path, mtime_ms, virtual, indexed_at FROM files")?;
            let mut rows = q.query([])?;
            while let Some(r) = rows.next()? {
                let indexed_at: String = r.get(3)?;
                recorded.push((
                    r.get(0)?,
                    Rec {
                        mtime_ms: r.get(1)?,
                        is_virtual: r.get::<_, i64>(2)? == 1,
                        indexed_at_ms: js::parse_iso(&indexed_at).unwrap_or(f64::NEG_INFINITY),
                    },
                ));
            }
        }
        let live_paths: HashSet<&str> = live.iter().map(|f| f.path.as_str()).collect();
        for (path, rec) in &recorded {
            if rec.is_virtual {
                continue;
            }
            if !live_paths.contains(path.as_str()) {
                self.delete_path(path)?;
                out.removed += 1;
            }
        }
        let recorded: HashMap<String, Rec> = recorded.into_iter().collect();
        for f in &live {
            let prev = recorded.get(&f.path);
            if let Some(p) = prev {
                if p.is_virtual && (f.mtime_ms as f64) < p.indexed_at_ms - FS_CLOCK_GRACE_MS {
                    continue;
                }
                if !force_all && p.mtime_ms == f.mtime_ms {
                    continue;
                }
            }
            let bytes = std::fs::read(persona_dir.join(&f.path))
                .map_err(|e| MemError(format!("read {}: {e}", f.path)))?;
            let content = String::from_utf8_lossy(&bytes);
            let doc = parse_okf(&content);
            self.delete_path(&f.path)?;
            let body = [
                doc.title.as_str(),
                doc.description.as_str(),
                doc.body.as_str(),
            ]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
            self.db.execute(
                "INSERT INTO notes (path, scope, type, title, tags, aliases, headings, body) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                params![
                    f.path,
                    f.scope,
                    indexed_note_type(&doc.kind),
                    doc.title,
                    doc.tags.join(" "),
                    doc.aliases.join(" "),
                    doc.headings.join(" \n "),
                    body
                ],
            )?;
            self.db.execute(
                "INSERT INTO files (path, scope, mtime_ms, size, title, aliases, indexed_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
                params![
                    f.path,
                    f.scope,
                    f.mtime_ms,
                    f.size as i64,
                    doc.title,
                    doc.aliases.join("\n").to_lowercase(),
                    now_iso()
                ],
            )?;
            for link in &doc.links {
                let target_path = if link.wiki {
                    None
                } else {
                    resolve_md_link(&f.path, &link.target)
                };
                self.db.execute(
                    "INSERT INTO note_links (src_path, target_raw, kind, target_path) VALUES (?, ?, ?, ?)",
                    params![f.path, link.target, link.kind(), target_path],
                )?;
            }
            out.indexed += 1;
        }
        if out.indexed > 0 || out.removed > 0 {
            self.resolve_wiki_links()?;
        }
        Ok(out)
    }

    /// `resolveWikiLinks`.
    fn resolve_wiki_links(&self) -> Result<()> {
        let names = self.build_name_index()?;
        let rows: Vec<(i64, String)> = {
            let mut q = self
                .db
                .prepare("SELECT rowid, target_raw FROM note_links WHERE kind = 'wiki'")?;
            let rows = q
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<std::result::Result<_, _>>()?;
            rows
        };
        let mut upd = self
            .db
            .prepare("UPDATE note_links SET target_path = ? WHERE rowid = ?")?;
        for (rowid, raw) in rows {
            let key = js_trim(&raw).to_lowercase();
            let key = key.strip_suffix(".md").unwrap_or(&key);
            let target = if key.is_empty() {
                None
            } else {
                names.get(key).cloned()
            };
            upd.execute(params![target, rowid])?;
        }
        Ok(())
    }

    /// `buildNameIndex`: basename > title > alias, first writer wins.
    fn build_name_index(&self) -> Result<HashMap<String, String>> {
        let rows: Vec<(String, String, String)> = {
            let mut q = self.db.prepare("SELECT path, title, aliases FROM files")?;
            let rows = q
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<std::result::Result<_, _>>()?;
            rows
        };
        let mut map = HashMap::new();
        let mut add = |key: &str, path: &str| {
            let k = js_trim(key).to_lowercase();
            if !k.is_empty() && !map.contains_key(&k) {
                map.insert(k, path.to_string());
            }
        };
        for (path, _, _) in &rows {
            add(&strip_md_ci(posix_basename(&path.replace('\\', "/"))), path);
        }
        for (path, title, _) in &rows {
            if !title.is_empty() {
                add(title, path);
            }
        }
        for (path, _, aliases) in &rows {
            for a in aliases.split('\n') {
                if !a.is_empty() {
                    add(a, path);
                }
            }
        }
        Ok(map)
    }

    // --- embedding storage -------------------------------------------------

    /// `upsertEmbedding`.
    pub fn upsert_embedding(
        &self,
        path: &str,
        chunk_idx: i64,
        vec: &[f32],
        text_sha: &str,
        space: Option<&Space>,
    ) -> Result<()> {
        self.db.execute(
            "INSERT OR REPLACE INTO note_embeddings (path, chunk_idx, vec, text_sha, space_fingerprint, embedded_at) VALUES (?, ?, ?, ?, ?, ?)",
            params![path, chunk_idx, vec_blob(vec), text_sha, space.map(|s| &s.fingerprint), now_iso()],
        )?;
        Ok(())
    }

    /// `upsertTurn`: replaces only the turn_docs row; an embedding row is
    /// written when both `vec` and `text_sha` are given.
    pub fn upsert_turn(
        &self,
        turn: &Turn,
        embedding: Option<(&[f32], &str)>,
        space: Option<&Space>,
    ) -> Result<()> {
        let path = turn_path(&turn.persona, &turn.conversation, turn.id);
        self.db
            .execute("DELETE FROM turn_docs WHERE path = ?", [&path])?;
        self.db.execute(
            "INSERT INTO turn_docs (path, persona, conversation, role, turn_id, source, audience, origin, content) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                path,
                turn.persona,
                turn.conversation,
                turn.role.as_str(),
                turn.id,
                turn.source.as_str(),
                turn_audience(&turn.conversation).as_str(),
                turn.origin.as_str(),
                render_turn_for_index(turn)
            ],
        )?;
        if let Some((vec, sha)) = embedding.filter(|(_, sha)| !sha.is_empty()) {
            self.upsert_turn_embedding(&path, vec, sha, space)?;
        }
        Ok(())
    }

    /// `turnEmbeddingSha`.
    pub fn turn_embedding_sha(&self, path: &str, space: Option<&Space>) -> Result<Option<String>> {
        let row: Option<(String, Option<String>)> = self
            .db
            .query_row(
                "SELECT text_sha, space_fingerprint FROM turn_embeddings WHERE path = ?",
                [path],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        Ok(match (row, space) {
            (Some((sha, fp)), Some(s)) => row_matches_space(fp.as_deref(), s).then_some(sha),
            (row, _) => row.map(|r| r.0),
        })
    }

    /// `quarantineTurnEmbedding`.
    pub fn quarantine_turn_embedding(&self, path: &str, space: Option<&Space>) -> Result<()> {
        self.upsert_turn_embedding(path, &[], QUARANTINE_SHA, space)
    }

    /// `upsertTurnEmbedding`.
    pub fn upsert_turn_embedding(
        &self,
        path: &str,
        vec: &[f32],
        text_sha: &str,
        space: Option<&Space>,
    ) -> Result<()> {
        self.db.execute(
            "INSERT OR REPLACE INTO turn_embeddings (path, vec, text_sha, space_fingerprint, embedded_at) VALUES (?, ?, ?, ?, ?)",
            params![path, vec_blob(vec), text_sha, space.map(|s| &s.fingerprint), now_iso()],
        )?;
        Ok(())
    }

    /// `turnsMissingEmbeddings`.
    pub fn turns_missing_embeddings(
        &self,
        persona: &str,
        limit: i64,
        space: Option<&Space>,
    ) -> Result<Vec<(String, String)>> {
        if limit <= 0 {
            return Ok(vec![]);
        }
        let join = match space {
            Some(s) => format!(
                "LEFT JOIN turn_embeddings e ON e.path = d.path AND {}",
                space_predicate(s, "e.space_fingerprint")
            ),
            None => "LEFT JOIN turn_embeddings e ON e.path = d.path".into(),
        };
        let sql = format!(
            "SELECT d.path AS path, d.content AS content FROM turn_docs d {join} WHERE d.persona = ? AND e.path IS NULL LIMIT ?"
        );
        let mut q = self.db.prepare(&sql)?;
        let map = |r: &rusqlite::Row| Ok((r.get(0)?, r.get(1)?));
        let rows = match space {
            Some(s) => q.query_map(params![s.fingerprint, persona, limit], map)?,
            None => q.query_map(params![persona, limit], map)?,
        }
        .collect::<std::result::Result<_, _>>()?;
        Ok(rows)
    }

    /// `turnIndexState`.
    pub fn turn_index_state(
        &self,
        persona: &str,
        conversation: &str,
    ) -> Result<Option<TurnIndexState>> {
        Ok(self
            .db
            .query_row(
                "SELECT persona, conversation, last_turn_id, user_turns_indexed, indexed_at FROM turn_index_state WHERE persona = ? AND conversation = ?",
                [persona, conversation],
                |r| {
                    Ok(TurnIndexState {
                        persona: r.get(0)?,
                        conversation: r.get(1)?,
                        last_turn_id: r.get(2)?,
                        user_turns_indexed: r.get(3)?,
                        indexed_at: r.get(4)?,
                    })
                },
            )
            .optional()?)
    }

    /// `updateTurnIndexState`: both counters clamped to >= 0.
    pub fn update_turn_index_state(
        &self,
        persona: &str,
        conversation: &str,
        last_turn_id: i64,
        user_turns_indexed: i64,
    ) -> Result<()> {
        self.db.execute(
            "INSERT INTO turn_index_state (persona, conversation, last_turn_id, user_turns_indexed, indexed_at) VALUES (?, ?, ?, ?, ?) \
             ON CONFLICT(persona, conversation) DO UPDATE SET last_turn_id = excluded.last_turn_id, \
             user_turns_indexed = excluded.user_turns_indexed, indexed_at = excluded.indexed_at",
            params![persona, conversation, last_turn_id.max(0), user_turns_indexed.max(0), now_iso()],
        )?;
        Ok(())
    }

    /// `redactTurn`: drops the embedding; rewrites the FTS row only when
    /// one existed. True when a row was rewritten.
    pub fn redact_turn(&self, turn: &Turn) -> Result<bool> {
        let path = turn_path(&turn.persona, &turn.conversation, turn.id);
        let had = self
            .db
            .query_row(
                "SELECT 1 FROM turn_docs WHERE path = ?",
                [&path],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        self.db
            .execute("DELETE FROM turn_embeddings WHERE path = ?", [&path])?;
        if !had {
            return Ok(false);
        }
        self.upsert_turn(turn, None, None)?;
        Ok(true)
    }

    /// `deleteConversationTurns`.
    pub fn delete_conversation_turns(&self, persona: &str, conversation: &str) -> Result<()> {
        let paths: Vec<String> = {
            let mut q = self
                .db
                .prepare("SELECT path FROM turn_docs WHERE persona = ? AND conversation = ?")?;
            let rows = q
                .query_map([persona, conversation], |r| r.get(0))?
                .collect::<std::result::Result<_, _>>()?;
            rows
        };
        for p in paths {
            self.delete_turn_path(&p)?;
        }
        self.db.execute(
            "DELETE FROM turn_index_state WHERE persona = ? AND conversation = ?",
            [persona, conversation],
        )?;
        Ok(())
    }

    /// `embeddingSha`.
    pub fn embedding_sha(
        &self,
        path: &str,
        chunk_idx: i64,
        space: Option<&Space>,
    ) -> Result<Option<String>> {
        let row: Option<(String, Option<String>)> = self
            .db
            .query_row(
                "SELECT text_sha, space_fingerprint FROM note_embeddings WHERE path = ? AND chunk_idx = ?",
                params![path, chunk_idx],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        Ok(match (row, space) {
            (Some((sha, fp)), Some(s)) => row_matches_space(fp.as_deref(), s).then_some(sha),
            (row, _) => row.map(|r| r.0),
        })
    }

    /// `embeddingCount`.
    pub fn embedding_count(&self, space: Option<&Space>) -> Result<i64> {
        let mut total = 0;
        for table in ["note_embeddings", "turn_embeddings"] {
            total += match space {
                Some(s) => self.db.query_row(
                    &format!(
                        "SELECT COUNT(*) AS c FROM {table} WHERE {}",
                        space_predicate(s, "space_fingerprint")
                    ),
                    [&s.fingerprint],
                    |r| r.get::<_, i64>(0),
                )?,
                None => {
                    self.db
                        .query_row(&format!("SELECT COUNT(*) AS c FROM {table}"), [], |r| {
                            r.get::<_, i64>(0)
                        })?
                }
            };
        }
        Ok(total)
    }

    /// `clearEmbeddings`.
    pub fn clear_embeddings(&self) -> Result<()> {
        self.db
            .execute_batch("DELETE FROM note_embeddings; DELETE FROM turn_embeddings;")?;
        Ok(())
    }

    /// `removeObsoleteEmbeddingSpaces`.
    pub fn remove_obsolete_embedding_spaces(&self, space: &Space) -> Result<()> {
        for table in ["note_embeddings", "turn_embeddings"] {
            self.db.execute(
                &format!(
                    "DELETE FROM {table} WHERE space_fingerprint IS NULL OR space_fingerprint <> ?"
                ),
                [&space.fingerprint],
            )?;
        }
        Ok(())
    }

    /// `pruneNoteEmbeddingChunks`.
    pub fn prune_note_embedding_chunks(&self, path: &str, current_chunk_count: i64) -> Result<()> {
        self.db.execute(
            "DELETE FROM note_embeddings WHERE path = ? AND chunk_idx >= ?",
            params![path, current_chunk_count.max(0)],
        )?;
        Ok(())
    }

    /// `allNotePaths`.
    pub fn all_note_paths(&self) -> Result<Vec<String>> {
        let mut q = self.db.prepare("SELECT path FROM files ORDER BY path")?;
        let rows = q
            .query_map([], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        Ok(rows)
    }

    /// `allTurnDocuments`.
    pub fn all_turn_documents(&self) -> Result<Vec<(String, String)>> {
        let mut q = self
            .db
            .prepare("SELECT path, content FROM turn_docs ORDER BY path")?;
        let rows = q
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<_, _>>()?;
        Ok(rows)
    }

    // --- virtual notes -----------------------------------------------------

    /// `upsertVirtualNote`: delete-then-insert in one write transaction.
    /// `indexed_at` overrides the publish time (rebuild's carry-over only).
    pub fn upsert_virtual_note(
        &self,
        path: &str,
        note: &VirtualNote,
        indexed_at: Option<&str>,
    ) -> Result<()> {
        self.in_write_tx(|| {
            self.delete_path(path)?;
            self.db.execute(
                "INSERT INTO notes (path, scope, type, title, tags, aliases, headings, body) VALUES (?, ?, ?, ?, '', '', '', ?)",
                params![path, note.scope, "journal", note.title, note.body],
            )?;
            self.db.execute(
                "INSERT INTO files (path, scope, mtime_ms, size, title, aliases, indexed_at, virtual) VALUES (?, ?, -1, ?, ?, '', ?, 1)",
                params![
                    path,
                    note.scope,
                    note.body.len() as i64,
                    note.title,
                    indexed_at.map(str::to_string).unwrap_or_else(now_iso)
                ],
            )?;
            Ok(())
        })
    }

    /// `removeVirtualNote`: no-op for a real note.
    pub fn remove_virtual_note(&self, path: &str) -> Result<()> {
        let v: Option<i64> = self
            .db
            .query_row("SELECT virtual FROM files WHERE path = ?", [path], |r| {
                r.get(0)
            })
            .optional()?;
        if v == Some(1) {
            self.delete_path(path)?;
        }
        Ok(())
    }

    /// `virtualText`.
    pub fn virtual_text(&self, path: &str) -> Result<Option<String>> {
        Ok(self
            .db
            .query_row(
                "SELECT n.body AS body FROM notes n JOIN files f ON f.path = n.path WHERE n.path = ? AND f.virtual = 1 LIMIT 1",
                [path],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    /// `virtualBodies`.
    pub fn virtual_bodies(&self, prefix: Option<&str>) -> Result<HashMap<String, String>> {
        let map = |r: &rusqlite::Row| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?));
        let rows: Vec<(String, String)> = match prefix {
            None => {
                let mut q = self.db.prepare(
                    "SELECT n.path AS path, n.body AS body FROM files f JOIN notes n ON n.path = f.path WHERE f.virtual = 1",
                )?;
                let r = q
                    .query_map([], map)?
                    .collect::<std::result::Result<_, _>>()?;
                r
            }
            Some(p) => {
                let mut q = self.db.prepare(
                    "SELECT n.path AS path, n.body AS body FROM files f JOIN notes n ON n.path = f.path \
                     WHERE f.virtual = 1 AND f.path >= ? AND f.path < ?",
                )?;
                let r = q
                    .query_map(params![p, prefix_upper_bound(p)], map)?
                    .collect::<std::result::Result<_, _>>()?;
                r
            }
        };
        Ok(rows.into_iter().collect())
    }

    /// `syncVirtualNotesUnder`: converge the virtual notes under `prefix` on
    /// `desired` in one write transaction. Real notes are left alone.
    /// `desired` is iterated in the order given (TypeScript's Map order).
    pub fn sync_virtual_notes_under(
        &self,
        prefix: &str,
        desired: &[(String, VirtualNote)],
    ) -> Result<Synced> {
        let mut out = Synced::default();
        let upper = prefix_upper_bound(prefix);
        let mut virtual_paths: Vec<String> = vec![];
        let mut real_paths = HashSet::new();
        {
            let mut q = self
                .db
                .prepare("SELECT path, virtual FROM files WHERE path >= ? AND path < ?")?;
            let mut rows = q.query(params![prefix, upper])?;
            while let Some(r) = rows.next()? {
                let path: String = r.get(0)?;
                if r.get::<_, i64>(1)? == 1 {
                    virtual_paths.push(path);
                } else {
                    real_paths.insert(path);
                }
            }
        }
        let virtual_set: HashSet<&str> = virtual_paths.iter().map(String::as_str).collect();
        let mut rowids: HashMap<String, Vec<i64>> = HashMap::new();
        let mut bodies: HashMap<String, String> = HashMap::new();
        {
            let mut q = self.db.prepare(
                "SELECT rowid AS rowid, path, body FROM notes WHERE path >= ? AND path < ?",
            )?;
            let mut rows = q.query(params![prefix, upper])?;
            while let Some(r) = rows.next()? {
                let path: String = r.get(1)?;
                rowids.entry(path.clone()).or_default().push(r.get(0)?);
                if virtual_set.contains(path.as_str()) {
                    bodies.insert(path, r.get(2)?);
                }
            }
        }
        let desired_paths: HashSet<&str> = desired.iter().map(|(p, _)| p.as_str()).collect();
        let upserts: Vec<&(String, VirtualNote)> = desired
            .iter()
            .filter(|(p, n)| {
                p.starts_with(prefix) && !real_paths.contains(p) && bodies.get(p) != Some(&n.body)
            })
            .collect();
        // A JS Set iterates in insertion order (= the files query's order).
        let mut seen = HashSet::new();
        let removes: Vec<&String> = virtual_paths
            .iter()
            .filter(|p| seen.insert(p.as_str()) && !desired_paths.contains(p.as_str()))
            .collect();
        if upserts.is_empty() && removes.is_empty() {
            return Ok(out);
        }
        let now = now_iso();
        self.in_write_tx(|| {
            let drop = |path: &str| -> Result<()> {
                for id in rowids.get(path).into_iter().flatten() {
                    self.db.execute("DELETE FROM notes WHERE rowid = ?", [id])?;
                }
                self.db.execute("DELETE FROM files WHERE path = ?", [path])?;
                self.db.execute("DELETE FROM note_links WHERE src_path = ?", [path])?;
                self.db.execute("DELETE FROM note_embeddings WHERE path = ?", [path])?;
                Ok(())
            };
            for (path, note) in &upserts {
                drop(path)?;
                self.db.execute(
                    "INSERT INTO notes (path, scope, type, title, tags, aliases, headings, body) VALUES (?, ?, ?, ?, '', '', '', ?)",
                    params![path, note.scope, "journal", note.title, note.body],
                )?;
                self.db.execute(
                    "INSERT INTO files (path, scope, mtime_ms, size, title, aliases, indexed_at, virtual) VALUES (?, ?, -1, ?, ?, '', ?, 1)",
                    params![path, note.scope, note.body.len() as i64, note.title, now],
                )?;
                out.upserted += 1;
            }
            for path in &removes {
                drop(path)?;
                out.removed += 1;
            }
            Ok(())
        })?;
        Ok(out)
    }

    fn delete_path(&self, path: &str) -> Result<()> {
        self.db
            .execute("DELETE FROM notes WHERE path = ?", [path])?;
        self.db
            .execute("DELETE FROM files WHERE path = ?", [path])?;
        self.db
            .execute("DELETE FROM note_links WHERE src_path = ?", [path])?;
        self.db
            .execute("DELETE FROM note_embeddings WHERE path = ?", [path])?;
        Ok(())
    }

    fn delete_turn_path(&self, path: &str) -> Result<()> {
        self.db
            .execute("DELETE FROM turn_docs WHERE path = ?", [path])?;
        self.db
            .execute("DELETE FROM turn_embeddings WHERE path = ?", [path])?;
        Ok(())
    }
}

fn js_trim(s: &str) -> &str {
    s.trim_matches(super::store::js_space)
}

/// `Number(s)` for a meta value: decimal (with JS whitespace trimmed), NaN
/// otherwise. NaN compares unequal to every version, as in TypeScript.
fn js_number(s: &str) -> f64 {
    let t = js_trim(s);
    if t.is_empty() {
        return 0.0;
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

/// `posix.basename`.
fn posix_basename(path: &str) -> &str {
    let t = path.trim_end_matches('/');
    t.rsplit('/').next().unwrap_or("")
}

/// `.replace(/\.md$/i, "")`.
fn strip_md_ci(s: &str) -> String {
    if s.len() >= 3 && s[s.len() - 3..].eq_ignore_ascii_case(".md") {
        s[..s.len() - 3].to_string()
    } else {
        s.to_string()
    }
}

#[cfg(test)]
#[path = "index_write_tests.rs"]
mod tests;

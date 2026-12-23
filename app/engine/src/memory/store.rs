//! `SqliteMemoryStore` (src/memory/store.ts), the turn and durable-fact half
//! of memory.sqlite, ported for R1c (#861). Implements [`TurnStore`].
//!
//! Same file, same rows: every statement is the TypeScript one, the
//! timestamps are `toISOString()` text, and multi-statement writes run in
//! the same IMMEDIATE transactions. Not routed yet: the TypeScript engine
//! stays the live writer until R9 switches the turn path over.
//!
//! [`open`] builds a fresh file from `schema_v1.sql` (recorded from
//! dbSchema.ts, drift-guarded by tests/memory-schema-rust-asset.test.ts) and
//! refuses any file it cannot vouch for: an unstamped file that already has
//! tables (a pre-stamp install the TypeScript migrations would upgrade) or a
//! stamp other than [`MEMORY_DB_SCHEMA_VERSION`].

use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection, OptionalExtension, Row, TransactionBehavior};

use super::api::{
    AppendTurn, ClaimedExtraction, DurableFact, ExtractedFactWrite, FactExtractionRequest,
    FactPruneCutoffs, FactSource, MemError, Result, Role, Turn, TurnOrigin, TurnStore,
};
use crate::js;
use crate::memdb::{schema_version, MEMORY_DB_SCHEMA_VERSION};

/// The v1 schema exactly as dbSchema.ts creates it, ending in the stamp.
pub const SCHEMA_V1: &str = include_str!("schema_v1.sql");

pub struct SqliteMemoryStore {
    pub(crate) db: Connection,
}

/// `openMemoryStore`: busy_timeout first, WAL (retried: the switch ignores
/// busy_timeout), foreign keys on, then the schema gate.
pub fn open(path: &Path) -> Result<SqliteMemoryStore> {
    crate::test_guard::assert_test_writable(&path.to_string_lossy(), "the memory store")
        .map_err(MemError)?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| MemError(e.to_string()))?;
    }
    let db = Connection::open(path)?;
    db.busy_timeout(Duration::from_millis(5000))?;
    enable_wal(&db, Duration::from_millis(5000))?;
    db.execute_batch("PRAGMA foreign_keys = ON")?;
    ensure_schema(&db)?;
    Ok(SqliteMemoryStore { db })
}

/// `enableWalMode`.
fn enable_wal(db: &Connection, deadline: Duration) -> Result<()> {
    let until = Instant::now() + deadline;
    loop {
        match db.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get::<_, String>(0)) {
            Ok(_) => return Ok(()),
            Err(e) if is_busy(&e) && Instant::now() < until => {
                std::thread::sleep(Duration::from_millis(50))
            }
            Err(e) => return Err(e.into()),
        }
    }
}

fn is_busy(e: &rusqlite::Error) -> bool {
    matches!(
        e.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseBusy)
    )
}

/// The Rust side of `ensureMemoryDbSchema`. The version is read as the first
/// statement INSIDE the IMMEDIATE transaction, so two openers of a new file
/// cannot both decide to create it.
fn ensure_schema(db: &Connection) -> Result<()> {
    if schema_version(db)? == MEMORY_DB_SCHEMA_VERSION {
        return Ok(());
    }
    let tx = rusqlite::Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
    match schema_version(&tx)? {
        MEMORY_DB_SCHEMA_VERSION => {}
        0 => {
            let tables: i64 = tx.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name NOT LIKE 'sqlite_%'",
                [],
                |r| r.get(0),
            )?;
            if tables > 0 {
                return Err(MemError(
                    "memory.sqlite predates the schema stamp; the TypeScript engine migrates it"
                        .into(),
                ));
            }
            tx.execute_batch(SCHEMA_V1)?;
        }
        v => {
            return Err(MemError(format!(
                "memory.sqlite schema {v} is not {MEMORY_DB_SCHEMA_VERSION}"
            )))
        }
    }
    tx.commit()?;
    Ok(())
}

fn now_iso() -> String {
    js::iso(js::now_ms())
}

pub(crate) fn time_of(iso: &str) -> SystemTime {
    match js::parse_iso(iso) {
        Some(ms) if ms >= 0.0 => UNIX_EPOCH + Duration::from_millis(ms as u64),
        Some(ms) => UNIX_EPOCH - Duration::from_millis((-ms) as u64),
        None => UNIX_EPOCH,
    }
}

/// `normalizeFact` (expected values in the tests come from running the
/// TypeScript one): lowercase, collapse whitespace, strip surrounding quotes
/// and trailing sentence punctuation. JS `\s` and `toLowerCase` semantics.
pub fn normalize_fact(fact: &str) -> String {
    let lower = fact.to_lowercase();
    let mut collapsed = String::with_capacity(lower.len());
    let mut in_ws = false;
    for c in lower.chars() {
        if js_space(c) {
            if !in_ws {
                collapsed.push(' ');
            }
            in_ws = true;
        } else {
            collapsed.push(c);
            in_ws = false;
        }
    }
    let t = collapsed.trim_matches(js_space);
    let t = t
        .trim_start_matches(['"', '\'', '`'])
        .trim_end_matches(['"', '\'', '`']);
    let t = t.trim_end_matches(['.', ',', ';', ':', '!', '?']);
    t.trim_matches(js_space).to_string()
}

/// JavaScript `\s` (and `String.prototype.trim`): WhiteSpace + LineTerminator.
pub(crate) fn js_space(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'..='\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200A}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202F}'
            | '\u{205F}'
            | '\u{3000}'
            | '\u{FEFF}'
    )
}

/// `clampConfidence`: 0..1, NaN/infinite -> 0.5.
fn clamp_confidence(c: f64) -> f64 {
    if !c.is_finite() {
        return 0.5;
    }
    c.clamp(0.0, 1.0)
}

/// `randomUUID()`: RFC 4122 v4, lowercase.
pub(crate) fn random_uuid() -> String {
    let mut b: [u8; 16] = rand::random();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

const TURN_COLS: &str =
    "id, persona, conversation, role, text, created_at, embeddable, source, origin";

/// `mapDisplayRows` for one row of [`TURN_COLS`].
fn turn_row(r: &Row) -> rusqlite::Result<Turn> {
    let origin: Option<String> = r.get(8)?;
    Ok(Turn {
        id: r.get(0)?,
        persona: r.get(1)?,
        conversation: r.get(2)?,
        role: role_of(&r.get::<_, String>(3)?),
        text: r.get(4)?,
        created_at: time_of(&r.get::<_, String>(5)?),
        embeddable: r.get::<_, i64>(6)? != 0,
        source: FactSource::parse(&r.get::<_, String>(7)?),
        origin: TurnOrigin::parse(origin.as_deref().unwrap_or("")),
    })
}

fn role_of(v: &str) -> Role {
    if v == "assistant" {
        Role::Assistant
    } else {
        Role::User
    }
}

const APPEND_SQL: &str = "INSERT INTO turns (persona, conversation, role, text, created_at, embeddable, source, origin) VALUES (?, ?, ?, ?, ?, ?, ?, ?)";

const UPSERT_FACT_SQL: &str = "INSERT INTO durable_facts
     (persona, conversation, fact, fact_norm, confidence, source, source_turn_id, created_at, last_seen_at)
   VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
   ON CONFLICT (persona, fact_norm) DO UPDATE SET
     confidence     = MAX(confidence, excluded.confidence),
     last_seen_at   = excluded.last_seen_at,
     source_turn_id = excluded.source_turn_id,
     conversation   = excluded.conversation,
     source = CASE
       WHEN (CASE excluded.source WHEN 'principal' THEN 3 WHEN 'self' THEN 2 WHEN 'other' THEN 1 ELSE 0 END)
          >  (CASE source          WHEN 'principal' THEN 3 WHEN 'self' THEN 2 WHEN 'other' THEN 1 ELSE 0 END)
       THEN excluded.source ELSE source END";

const SET_CURSOR_SQL: &str = "INSERT INTO durable_fact_cursor
     (persona, conversation, last_extracted_turn_id, updated_at)
   VALUES (?, ?, ?, ?)
   ON CONFLICT (persona, conversation) DO UPDATE SET
     last_extracted_turn_id = MAX(last_extracted_turn_id, excluded.last_extracted_turn_id),
     updated_at             = excluded.updated_at";

const COMMIT_PENDING_SQL: &str = "DELETE FROM durable_fact_pending
   WHERE persona = ? AND conversation = ? AND turn_id = ? AND lease_token = ?";

fn insert_turn(db: &Connection, t: &AppendTurn, ts: &str) -> rusqlite::Result<usize> {
    db.prepare_cached(APPEND_SQL)?.execute(params![
        t.persona,
        t.conversation,
        t.role.as_str(),
        t.text,
        ts,
        if t.embeddable == Some(false) { 0 } else { 1 },
        t.effective_source().as_str(),
        t.origin.unwrap_or(TurnOrigin::Channel).as_str(),
    ])
}

fn upsert_fact(
    db: &Connection,
    persona: &str,
    conversation: &str,
    f: &ExtractedFactWrite,
    now: &str,
) -> rusqlite::Result<usize> {
    db.prepare_cached(UPSERT_FACT_SQL)?.execute(params![
        persona,
        conversation,
        f.fact,
        normalize_fact(&f.fact),
        clamp_confidence(f.confidence),
        f.source.as_str(),
        f.source_turn_id,
        now,
        now,
    ])
}

fn cursor(db: &Connection, persona: &str, conversation: &str) -> rusqlite::Result<i64> {
    Ok(db
        .prepare_cached(
            "SELECT last_extracted_turn_id AS id FROM durable_fact_cursor WHERE persona = ? AND conversation = ?",
        )?
        .query_row(params![persona, conversation], |r| r.get(0))
        .optional()?
        .unwrap_or(0))
}

fn i64_of(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

impl SqliteMemoryStore {
    fn immediate(&self) -> rusqlite::Result<rusqlite::Transaction<'_>> {
        rusqlite::Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)
    }

    /// `upsertDurableFact`.
    pub fn upsert_durable_fact(
        &self,
        persona: &str,
        conversation: &str,
        fact: &ExtractedFactWrite,
    ) -> Result<()> {
        upsert_fact(&self.db, persona, conversation, fact, &now_iso())?;
        Ok(())
    }

    /// `recentTurnsForConversationDisplay`: the newest `n` turns of one
    /// conversation after its reset watermark, oldest first, FULL rows — the
    /// chat screen seeds its transcript from them and keeps the clock each
    /// turn actually happened at (`createdAt`), not 0.
    pub fn recent_turns_for_conversation_display(
        &self,
        persona: &str,
        conversation: &str,
        n: usize,
    ) -> Result<Vec<Turn>> {
        let mut st = self.db.prepare_cached(&format!(
            "SELECT {TURN_COLS} FROM (
               SELECT id, persona, conversation, role, text, created_at,
                      embeddable, source, origin
               FROM turns
               WHERE persona = ? AND conversation = ?
                 AND id > COALESCE((SELECT reset_turn_id FROM conversation_reset
                                    WHERE persona = ? AND conversation = ?), 0)
               ORDER BY created_at DESC, id DESC
               LIMIT ?
             ) ORDER BY created_at ASC, id ASC"
        ))?;
        let rows = st.query_map(
            params![persona, conversation, persona, conversation, i64_of(n)],
            turn_row,
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// `durableFactCursor`.
    pub fn durable_fact_cursor(&self, persona: &str, conversation: &str) -> Result<i64> {
        Ok(cursor(&self.db, persona, conversation)?)
    }

    /// `setDurableFactCursor`: monotonic (MAX in SQL).
    pub fn set_durable_fact_cursor(
        &self,
        persona: &str,
        conversation: &str,
        turn_id: i64,
    ) -> Result<()> {
        self.db.prepare_cached(SET_CURSOR_SQL)?.execute(params![
            persona,
            conversation,
            turn_id.max(0),
            now_iso()
        ])?;
        Ok(())
    }

    /// `countDurableFacts`.
    pub fn count_durable_facts(&self, persona: &str) -> Result<i64> {
        Ok(self.db.query_row(
            "SELECT COUNT(*) AS n FROM durable_facts WHERE persona = ?",
            [persona],
            |r| r.get(0),
        )?)
    }

    /// `countUserTurnsSince`: user-role turns strictly after `since`.
    pub fn count_user_turns_since(
        &self,
        persona: &str,
        conversation: &str,
        since: &str,
    ) -> Result<i64> {
        Ok(self.db.query_row(
            "SELECT COUNT(*) AS n FROM turns WHERE persona = ? AND conversation = ? AND role = 'user' AND created_at > ?",
            params![persona, conversation, since],
            |r| r.get(0),
        )?)
    }

    /// `countUserTurnsForPersonaSince`: user turns of one persona across every
    /// conversation starting with `prefix` (LIKE wildcards in it are literal).
    pub fn count_user_turns_for_persona_since(
        &self,
        persona: &str,
        prefix: &str,
        since: &str,
    ) -> Result<i64> {
        let mut like = String::with_capacity(prefix.len() + 1);
        for c in prefix.chars() {
            if matches!(c, '\\' | '%' | '_') {
                like.push('\\');
            }
            like.push(c);
        }
        like.push('%');
        Ok(self.db.query_row(
            "SELECT COUNT(*) AS n FROM turns
             WHERE persona = ? AND role = 'user' AND created_at >= ?
               AND conversation LIKE ? ESCAPE '\\'",
            params![persona, since, like],
            |r| r.get(0),
        )?)
    }

    /// `countCapturesSince`.
    pub fn count_captures_since(&self, persona: &str, since: &str) -> Result<i64> {
        Ok(self.db.query_row(
            "SELECT COUNT(*) AS n FROM capture_log WHERE persona = ? AND created_at >= ?",
            params![persona, since],
            |r| r.get(0),
        )?)
    }

    /// `lastCaptureAt`.
    pub fn last_capture_at(&self, persona: &str, conversation: &str) -> Result<Option<String>> {
        Ok(self
            .db
            .query_row(
                "SELECT created_at FROM capture_log WHERE persona = ? AND conversation = ? ORDER BY created_at DESC, id DESC LIMIT 1",
                params![persona, conversation],
                |r| r.get(0),
            )
            .optional()?)
    }
}

impl TurnStore for SqliteMemoryStore {
    fn append_turn(&self, turn: &AppendTurn) -> Result<()> {
        insert_turn(&self.db, turn, &now_iso())?;
        Ok(())
    }

    fn append_turn_pair(&self, user: &AppendTurn, assistant: &AppendTurn) -> Result<()> {
        let ts = now_iso();
        let tx = self.immediate()?;
        insert_turn(&tx, user, &ts)?;
        insert_turn(&tx, assistant, &ts)?;
        tx.commit()?;
        Ok(())
    }

    fn recent_turns(
        &self,
        persona: &str,
        conversation: &str,
        n: usize,
    ) -> Result<Vec<(Role, String)>> {
        let mut st = self.db.prepare_cached(
            "SELECT role, text FROM (
               SELECT id, role, text, created_at
               FROM turns
               WHERE persona = ? AND conversation = ?
                 AND id > COALESCE((SELECT reset_turn_id FROM conversation_reset
                                    WHERE persona = ? AND conversation = ?), 0)
               ORDER BY created_at DESC, id DESC
               LIMIT ?
             ) ORDER BY created_at ASC, id ASC",
        )?;
        let rows = st.query_map(
            params![persona, conversation, persona, conversation, i64_of(n)],
            |r| Ok((role_of(&r.get::<_, String>(0)?), r.get(1)?)),
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn recent_turns_for_conversation_prefix(
        &self,
        persona: &str,
        prefix: &str,
        n: usize,
        exclude: Option<&str>,
    ) -> Result<Vec<(String, Role, String)>> {
        // `exclude` is compared with `IS NOT`, not `<>`: a NULL exclude then
        // matches nothing (`<> NULL` is NULL, which would drop every row), so
        // binding NULL keeps the whole window. The reset watermark is
        // CORRELATED, not bound: this spans many sibling conversations, each
        // with its own watermark, and a sibling that was /reset must not leak
        // its pre-reset turns back in through the cross-thread briefing.
        let mut st = self.db.prepare_cached(
            "SELECT conversation, role, text FROM (
               SELECT id, conversation, role, text, created_at
               FROM turns
               WHERE persona = ?
                 AND conversation LIKE ? || '%'
                 AND conversation IS NOT ?
                 AND id > COALESCE((SELECT r.reset_turn_id FROM conversation_reset r
                                    WHERE r.persona = turns.persona
                                      AND r.conversation = turns.conversation), 0)
               ORDER BY created_at DESC, id DESC
               LIMIT ?
             ) ORDER BY created_at ASC, id ASC",
        )?;
        let rows = st.query_map(params![persona, prefix, exclude, i64_of(n)], |r| {
            Ok((
                r.get::<_, String>(0)?,
                role_of(&r.get::<_, String>(1)?),
                r.get::<_, String>(2)?,
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn count_user_turns(&self, persona: &str, conversation: &str) -> Result<i64> {
        Ok(self.db.query_row(
            "SELECT COUNT(*) AS n FROM turns WHERE persona = ? AND conversation = ? AND role = 'user'",
            params![persona, conversation],
            |r| r.get(0),
        )?)
    }

    fn list_conversations(&self, persona: &str) -> Result<Vec<String>> {
        let mut st = self.db.prepare_cached(
            "SELECT DISTINCT conversation FROM turns WHERE persona = ? ORDER BY conversation",
        )?;
        let rows = st.query_map(params![persona], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn purge_quarantined(&self, persona: &str, conversation: &str) -> Result<i64> {
        let n = self.db.execute(
            "DELETE FROM turns WHERE persona = ? AND conversation = ? AND embeddable = 0",
            params![persona, conversation],
        )?;
        Ok(i64_of(n))
    }

    fn reset_conversation_context(&self, persona: &str, conversation: &str) -> Result<i64> {
        let ts = now_iso();
        let tx = self.immediate()?;
        let prev: i64 = tx
            .query_row(
                "SELECT reset_turn_id AS mark FROM conversation_reset WHERE persona = ? AND conversation = ?",
                params![persona, conversation],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);
        let max: i64 = tx.query_row(
            "SELECT COALESCE(MAX(id), 0) AS maxId FROM turns WHERE persona = ? AND conversation = ?",
            params![persona, conversation],
            |r| r.get(0),
        )?;
        let hidden: i64 = tx.query_row(
            "SELECT COUNT(*) AS n FROM turns WHERE persona = ? AND conversation = ? AND id > ?",
            params![persona, conversation, prev],
            |r| r.get(0),
        )?;
        tx.execute(
            "INSERT INTO conversation_reset (persona, conversation, reset_turn_id, updated_at)
             VALUES (?, ?, ?, ?)
             ON CONFLICT (persona, conversation) DO UPDATE SET
               reset_turn_id = MAX(conversation_reset.reset_turn_id, excluded.reset_turn_id),
               updated_at    = excluded.updated_at",
            params![persona, conversation, prev.max(max), ts],
        )?;
        tx.commit()?;
        Ok(hidden)
    }

    fn top_durable_facts(
        &self,
        persona: &str,
        limit: usize,
        min_confidence: f64,
    ) -> Result<Vec<DurableFact>> {
        let mut st = self.db.prepare_cached(
            "SELECT id, persona, conversation, fact, confidence, source, source_turn_id,
                    created_at, last_seen_at
             FROM durable_facts
             WHERE persona = ? AND confidence >= ?
             ORDER BY confidence DESC, last_seen_at DESC, id DESC
             LIMIT ?",
        )?;
        let rows = st.query_map(
            params![persona, min_confidence, i64_of(limit.max(1))],
            |r| {
                Ok(DurableFact {
                    id: r.get(0)?,
                    persona: r.get(1)?,
                    conversation: r.get(2)?,
                    fact: r.get(3)?,
                    confidence: r.get(4)?,
                    source: FactSource::parse(&r.get::<_, String>(5)?),
                    source_turn_id: r.get(6)?,
                    created_at: time_of(&r.get::<_, String>(7)?),
                    last_seen_at: time_of(&r.get::<_, String>(8)?),
                })
            },
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn touch_durable_facts(&self, ids: &[i64]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let list = ids
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        self.db.execute(
            &format!("UPDATE durable_facts SET last_seen_at = ? WHERE persona IS NOT NULL AND id IN ({list})"),
            [now_iso()],
        )?;
        Ok(())
    }

    fn append_capture(&self, persona: &str, conversation: &str, tags: &[String]) -> Result<()> {
        self.db.execute(
            "INSERT INTO capture_log (persona, conversation, tags, created_at) VALUES (?, ?, ?, ?)",
            params![persona, conversation, tags.join(","), now_iso()],
        )?;
        Ok(())
    }

    fn request_fact_extraction(&self, persona: &str, conversation: &str) -> Result<()> {
        self.db.execute(
            "INSERT INTO durable_fact_extract_requests (persona, conversation, requested_at, generation)
             VALUES (?, ?, ?, 1)
             ON CONFLICT (persona, conversation) DO UPDATE SET
               requested_at = excluded.requested_at,
               generation   = durable_fact_extract_requests.generation + 1",
            params![persona, conversation, now_iso()],
        )?;
        Ok(())
    }

    fn turns_after_id(
        &self,
        persona: &str,
        conversation: &str,
        after_id: i64,
        limit: Option<usize>,
    ) -> Result<Vec<Turn>> {
        let mut st = self.db.prepare_cached(&format!(
            "SELECT {TURN_COLS} FROM turns WHERE persona = ? AND conversation = ? AND id > ? ORDER BY id ASC LIMIT ?"
        ))?;
        let rows = st.query_map(
            params![
                persona,
                conversation,
                after_id.max(0),
                i64_of(limit.unwrap_or(1000).max(1))
            ],
            turn_row,
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn list_fact_extraction_requests(&self) -> Result<Vec<FactExtractionRequest>> {
        let mut st = self.db.prepare_cached(
            "SELECT persona, conversation, requested_at, generation FROM durable_fact_extract_requests ORDER BY requested_at ASC",
        )?;
        let rows = st.query_map([], |r| {
            Ok(FactExtractionRequest {
                persona: r.get(0)?,
                conversation: r.get(1)?,
                requested_at: time_of(&r.get::<_, String>(2)?),
                generation: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn clear_fact_extraction_request(
        &self,
        persona: &str,
        conversation: &str,
        snapshot_generation: i64,
    ) -> Result<bool> {
        let n = self.db.execute(
            "DELETE FROM durable_fact_extract_requests WHERE persona = ? AND conversation = ? AND generation = ?",
            params![persona, conversation, snapshot_generation],
        )?;
        Ok(n > 0)
    }

    fn claim_evicted_for_extraction(
        &self,
        persona: &str,
        conversation: &str,
        window_size: usize,
        limit: usize,
        lease_ms: u64,
    ) -> Result<ClaimedExtraction> {
        let token = random_uuid();
        // IMMEDIATE (TypeScript runs this DEFERRED): the write lock is taken
        // at BEGIN, so a concurrent writer waits on busy_timeout instead of
        // failing the read-to-write upgrade. Same rows either way.
        let tx = self.immediate()?;
        let cur = cursor(&tx, persona, conversation)?;
        let now = js::now_ms() as i64;
        let turns: Vec<Turn> = {
            let mut st = tx.prepare_cached(
                "SELECT t.id, t.persona, t.conversation, t.role, t.text, t.created_at, t.embeddable, t.source, NULL
                 FROM turns t
                 WHERE t.persona = ? AND t.conversation = ?
                   AND t.id NOT IN (
                     SELECT id FROM turns
                     WHERE persona = ? AND conversation = ?
                     ORDER BY created_at DESC, id DESC
                     LIMIT ?
                   )
                   AND (
                     t.id > ?
                     OR EXISTS (
                       SELECT 1 FROM durable_fact_pending p
                       WHERE p.persona = t.persona AND p.conversation = t.conversation
                         AND p.turn_id = t.id AND p.lease_expires_at <= ?
                     )
                   )
                   AND NOT EXISTS (
                     SELECT 1 FROM durable_fact_pending p2
                     WHERE p2.persona = t.persona AND p2.conversation = t.conversation
                       AND p2.turn_id = t.id AND p2.lease_expires_at > ?
                   )
                 ORDER BY t.id ASC
                 LIMIT ?",
            )?;
            let rows = st.query_map(
                params![
                    persona,
                    conversation,
                    persona,
                    conversation,
                    i64_of(window_size),
                    cur,
                    now,
                    now,
                    i64_of(limit.max(1))
                ],
                turn_row,
            )?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        if !turns.is_empty() {
            let iso = now_iso();
            let expiry = now.saturating_add(i64::try_from(lease_ms).unwrap_or(i64::MAX));
            let mut max_id = cur;
            for t in &turns {
                tx.prepare_cached(
                    "INSERT INTO durable_fact_pending
                       (persona, conversation, turn_id, lease_expires_at, lease_token, updated_at)
                     VALUES (?, ?, ?, ?, ?, ?)
                     ON CONFLICT (persona, conversation, turn_id) DO UPDATE SET
                       lease_expires_at = excluded.lease_expires_at,
                       lease_token      = excluded.lease_token,
                       updated_at       = excluded.updated_at",
                )?
                .execute(params![
                    persona,
                    conversation,
                    t.id,
                    expiry,
                    token,
                    iso
                ])?;
                max_id = max_id.max(t.id);
            }
            tx.prepare_cached(SET_CURSOR_SQL)?.execute(params![
                persona,
                conversation,
                max_id,
                iso
            ])?;
        }
        tx.commit()?;
        Ok(ClaimedExtraction { token, turns })
    }

    fn release_extraction_lease(
        &self,
        persona: &str,
        conversation: &str,
        turn_ids: &[i64],
        token: &str,
    ) -> Result<()> {
        if turn_ids.is_empty() {
            return Ok(());
        }
        let iso = now_iso();
        let mut st = self.db.prepare_cached(
            "UPDATE durable_fact_pending SET lease_expires_at = 0, updated_at = ?
             WHERE persona = ? AND conversation = ? AND turn_id = ? AND lease_token = ?",
        )?;
        for id in turn_ids {
            st.execute(params![iso, persona, conversation, id, token])?;
        }
        Ok(())
    }

    fn commit_extraction(
        &self,
        persona: &str,
        conversation: &str,
        turn_id: i64,
        token: &str,
        facts: &[ExtractedFactWrite],
    ) -> Result<bool> {
        let tx = self.immediate()?;
        let held: Option<String> = tx
            .query_row(
                "SELECT lease_token FROM durable_fact_pending WHERE persona = ? AND conversation = ? AND turn_id = ?",
                params![persona, conversation, turn_id],
                |r| r.get(0),
            )
            .optional()?;
        if held.as_deref() != Some(token) {
            return Ok(false);
        }
        let now = now_iso();
        for f in facts {
            upsert_fact(&tx, persona, conversation, f, &now)?;
        }
        tx.prepare_cached(COMMIT_PENDING_SQL)?.execute(params![
            persona,
            conversation,
            turn_id,
            token
        ])?;
        tx.commit()?;
        Ok(true)
    }

    fn commit_extracted_turn(
        &self,
        persona: &str,
        conversation: &str,
        turn_id: i64,
        token: &str,
    ) -> Result<()> {
        self.db
            .prepare_cached(COMMIT_PENDING_SQL)?
            .execute(params![persona, conversation, turn_id, token])?;
        Ok(())
    }

    fn prune_expired_durable_facts(&self, persona: &str, c: &FactPruneCutoffs) -> Result<i64> {
        let n = self.db.execute(
            "DELETE FROM durable_facts
             WHERE persona = ?
               AND ( (source = 'principal'  AND last_seen_at < ?)
                  OR (source = 'self'       AND last_seen_at < ?)
                  OR (source = 'other'      AND last_seen_at < ?)
                  OR (source = 'unverified' AND last_seen_at < ?) )",
            params![persona, c.principal, c.self_observed, c.other, c.unverified],
        )?;
        Ok(i64_of(n))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, SqliteMemoryStore) {
        let dir = tempfile::tempdir().unwrap();
        let s = open(&dir.path().join("memory.sqlite")).unwrap();
        (dir, s)
    }

    fn turn(role: Role, text: &str) -> AppendTurn {
        AppendTurn {
            persona: "p".into(),
            conversation: "c".into(),
            role,
            text: text.into(),
            source: None,
            origin: None,
            embeddable: None,
        }
    }

    fn fact(text: &str, conf: f64, source: FactSource) -> ExtractedFactWrite {
        ExtractedFactWrite {
            fact: text.into(),
            confidence: conf,
            source,
            source_turn_id: None,
        }
    }

    #[test]
    fn a_fresh_file_gets_the_v1_schema_and_stamp() {
        let (dir, s) = store();
        assert_eq!(schema_version(&s.db).unwrap(), MEMORY_DB_SCHEMA_VERSION);
        let mode: String =
            s.db.query_row("PRAGMA journal_mode", [], |r| r.get(0))
                .unwrap();
        assert_eq!(mode, "wal");
        drop(s);
        // Reopening a current file is a read, not a second create.
        open(&dir.path().join("memory.sqlite")).unwrap();
    }

    #[test]
    fn refuses_files_it_cannot_vouch_for() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old.sqlite");
        Connection::open(&old)
            .unwrap()
            .execute_batch("CREATE TABLE turns (id INTEGER)")
            .unwrap();
        assert!(open(&old).is_err());
        let newer = dir.path().join("newer.sqlite");
        Connection::open(&newer)
            .unwrap()
            .execute_batch(&format!(
                "PRAGMA user_version = {}",
                MEMORY_DB_SCHEMA_VERSION + 1,
            ))
            .unwrap();
        assert!(open(&newer).is_err());
    }

    #[test]
    fn append_defaults_source_origin_and_embeddable() {
        let (_d, s) = store();
        s.append_turn(&turn(Role::User, "hi")).unwrap();
        let mut a = turn(Role::Assistant, "yo");
        a.embeddable = Some(false);
        s.append_turn(&a).unwrap();
        let t = s.turns_after_id("p", "c", 0, None).unwrap();
        assert_eq!(t.len(), 2);
        assert_eq!(
            (t[0].source, t[0].origin, t[0].embeddable),
            (FactSource::Principal, TurnOrigin::Channel, true)
        );
        assert_eq!(
            (t[1].source, t[1].embeddable),
            (FactSource::Unverified, false)
        );
        let ts: String =
            s.db.query_row("SELECT created_at FROM turns LIMIT 1", [], |r| r.get(0))
                .unwrap();
        assert!(ts.ends_with('Z') && ts.len() == 24, "{ts}");
        assert_eq!(s.purge_quarantined("p", "c").unwrap(), 1);
        assert_eq!(s.count_user_turns("p", "c").unwrap(), 1);
    }

    #[test]
    fn recent_turns_for_conversation_prefix_spans_siblings_and_honours_exclude() {
        let (_d, s) = store();
        let mut a = turn(Role::User, "a-q");
        a.conversation = "acp:abc:1111111111111111".into();
        s.append_turn(&a).unwrap();
        let mut a2 = turn(Role::Assistant, "a-a");
        a2.conversation = "acp:abc:1111111111111111".into();
        s.append_turn(&a2).unwrap();
        let mut b = turn(Role::User, "b-q");
        b.conversation = "acp:abc:2222222222222222".into();
        s.append_turn(&b).unwrap();
        // A different workspace does not match the prefix.
        let mut other = turn(Role::User, "z-q");
        other.conversation = "acp:zzz".into();
        s.append_turn(&other).unwrap();

        let rows = s
            .recent_turns_for_conversation_prefix("p", "acp:abc", 10, None)
            .unwrap();
        let texts: Vec<&str> = rows.iter().map(|(_, _, t)| t.as_str()).collect();
        assert_eq!(texts, vec!["a-q", "a-a", "b-q"]);
        assert!(rows.iter().all(|(c, _, _)| c.starts_with("acp:abc")));

        // `exclude` drops exactly the current thread's own turns.
        let rows = s
            .recent_turns_for_conversation_prefix(
                "p",
                "acp:abc",
                10,
                Some("acp:abc:1111111111111111"),
            )
            .unwrap();
        let texts: Vec<&str> = rows.iter().map(|(_, _, t)| t.as_str()).collect();
        assert_eq!(texts, vec!["b-q"]);

        // The limit keeps the newest N, returned oldest first.
        let rows = s
            .recent_turns_for_conversation_prefix("p", "acp:abc", 2, None)
            .unwrap();
        let texts: Vec<&str> = rows.iter().map(|(_, _, t)| t.as_str()).collect();
        assert_eq!(texts, vec!["a-a", "b-q"]);
    }

    #[test]
    fn pair_shares_a_timestamp_and_orders_user_first() {
        let (_d, s) = store();
        s.append_turn_pair(&turn(Role::User, "q"), &turn(Role::Assistant, "a"))
            .unwrap();
        let r = s.recent_turns("p", "c", 10).unwrap();
        assert_eq!(
            r,
            vec![(Role::User, "q".into()), (Role::Assistant, "a".into())]
        );
        let n: i64 =
            s.db.query_row("SELECT COUNT(DISTINCT created_at) FROM turns", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn reset_hides_history_without_deleting_it() {
        let (_d, s) = store();
        s.append_turn(&turn(Role::User, "1")).unwrap();
        s.append_turn(&turn(Role::User, "2")).unwrap();
        assert_eq!(s.reset_conversation_context("p", "c").unwrap(), 2);
        assert!(s.recent_turns("p", "c", 10).unwrap().is_empty());
        assert_eq!(s.reset_conversation_context("p", "c").unwrap(), 0);
        s.append_turn(&turn(Role::User, "3")).unwrap();
        assert_eq!(
            s.recent_turns("p", "c", 10).unwrap(),
            vec![(Role::User, "3".into())]
        );
        assert_eq!(s.count_user_turns("p", "c").unwrap(), 3);
    }

    #[test]
    fn normalize_fact_matches_typescript() {
        assert_eq!(
            normalize_fact("  He uses  Deye\tinverters.  "),
            "he uses deye inverters"
        );
        assert_eq!(normalize_fact("\"Quoted fact!?\""), "quoted fact");
        // Quotes strip before punctuation, so a quote behind "..." survives.
        assert_eq!(normalize_fact("'x'..."), "x'");
        assert_eq!(normalize_fact("ΟΔΟΣ."), "οδος");
        assert_eq!(normalize_fact("\u{0085}x\u{0085}"), "\u{0085}x\u{0085}");
        assert_eq!(normalize_fact("\u{00A0}A\u{2028}B\u{FEFF}"), "a b");
        assert_eq!(normalize_fact("İ"), "i\u{307}");
    }

    #[test]
    fn upsert_keeps_max_confidence_and_only_promotes_source() {
        let (_d, s) = store();
        s.upsert_durable_fact("p", "c", &fact("Likes tea.", 0.9, FactSource::Other))
            .unwrap();
        s.upsert_durable_fact("p", "d", &fact("likes  TEA", 0.4, FactSource::Principal))
            .unwrap();
        s.upsert_durable_fact(
            "p",
            "e",
            &fact("likes tea", f64::NAN, FactSource::SelfObserved),
        )
        .unwrap();
        let f = s.top_durable_facts("p", 10, 0.0).unwrap();
        assert_eq!(f.len(), 1);
        assert_eq!(
            (f[0].confidence, f[0].source, f[0].conversation.as_str()),
            (0.9, FactSource::Principal, "e")
        );
        assert_eq!(f[0].fact, "Likes tea.");
        assert_eq!(s.count_durable_facts("p").unwrap(), 1);
    }

    #[test]
    fn claim_leases_evicted_turns_and_gates_commit_on_the_token() {
        let (_d, s) = store();
        for i in 0..5 {
            s.append_turn(&turn(Role::User, &i.to_string())).unwrap();
        }
        // Window 2 => ids 1..3 evicted.
        let a = s
            .claim_evicted_for_extraction("p", "c", 2, 10, 60_000)
            .unwrap();
        assert_eq!(
            a.turns.iter().map(|t| t.id).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert_eq!(a.token.len(), 36);
        assert_eq!(s.durable_fact_cursor("p", "c").unwrap(), 3);
        // Live leases: a second pass gets nothing.
        assert!(s
            .claim_evicted_for_extraction("p", "c", 2, 10, 60_000)
            .unwrap()
            .turns
            .is_empty());
        // Wrong token writes nothing.
        assert!(!s
            .commit_extraction(
                "p",
                "c",
                1,
                "nope",
                &[fact("x", 1.0, FactSource::Principal)]
            )
            .unwrap());
        assert!(s
            .commit_extraction(
                "p",
                "c",
                1,
                &a.token,
                &[fact("x", 1.0, FactSource::Principal)]
            )
            .unwrap());
        assert_eq!(s.count_durable_facts("p").unwrap(), 1);
        s.commit_extracted_turn("p", "c", 2, &a.token).unwrap();
        // Released lease is re-claimable below the cursor; committed ones are not.
        s.release_extraction_lease("p", "c", &[3], &a.token)
            .unwrap();
        let b = s
            .claim_evicted_for_extraction("p", "c", 2, 10, 60_000)
            .unwrap();
        assert_eq!(b.turns.iter().map(|t| t.id).collect::<Vec<_>>(), vec![3]);
        assert_ne!(a.token, b.token);
        // The old owner's late commit is refused after the re-claim.
        assert!(!s.commit_extraction("p", "c", 3, &a.token, &[]).unwrap());
    }

    #[test]
    fn extraction_requests_cas_on_generation() {
        let (_d, s) = store();
        s.request_fact_extraction("p", "c").unwrap();
        s.request_fact_extraction("p", "c").unwrap();
        let r = s.list_fact_extraction_requests().unwrap();
        assert_eq!((r.len(), r[0].generation), (1, 2));
        assert!(!s.clear_fact_extraction_request("p", "c", 1).unwrap());
        assert!(s.clear_fact_extraction_request("p", "c", 2).unwrap());
        assert!(s.list_fact_extraction_requests().unwrap().is_empty());
    }

    #[test]
    fn touch_and_prune_by_source_cutoff() {
        let (_d, s) = store();
        s.upsert_durable_fact("p", "c", &fact("a", 1.0, FactSource::Principal))
            .unwrap();
        s.upsert_durable_fact("p", "c", &fact("b", 1.0, FactSource::Other))
            .unwrap();
        s.append_capture("p", "c", &["decision".into(), "lesson".into()])
            .unwrap();
        let tags: String =
            s.db.query_row("SELECT tags FROM capture_log", [], |r| r.get(0))
                .unwrap();
        assert_eq!(tags, "decision,lesson");
        assert!(s.last_capture_at("p", "c").unwrap().is_some());
        let ids: Vec<i64> = s
            .top_durable_facts("p", 10, 0.0)
            .unwrap()
            .iter()
            .map(|f| f.id)
            .collect();
        s.touch_durable_facts(&ids).unwrap();
        s.touch_durable_facts(&[]).unwrap();
        let far = "9999-01-01T00:00:00.000Z".to_string();
        let past = "2000-01-01T00:00:00.000Z".to_string();
        let cut = FactPruneCutoffs {
            principal: past.clone(),
            self_observed: past.clone(),
            other: far,
            unverified: past,
        };
        assert_eq!(s.prune_expired_durable_facts("p", &cut).unwrap(), 1);
        assert_eq!(s.top_durable_facts("p", 10, 0.0).unwrap()[0].fact, "a");
    }

    #[test]
    fn count_user_turns_since_counts_strictly_after_the_stamp() {
        let (_d, s) = store();
        s.append_turn(&turn(Role::User, "a")).unwrap();
        s.append_turn(&turn(Role::User, "b")).unwrap();
        s.append_turn(&turn(Role::Assistant, "c")).unwrap();
        s.db.execute_batch(
            "UPDATE turns SET created_at = '2026-01-01T00:00:00.000Z' WHERE text = 'a'",
        )
        .unwrap();
        s.db.execute_batch(
            "UPDATE turns SET created_at = '2026-02-01T00:00:00.000Z' WHERE text = 'b'",
        )
        .unwrap();
        assert_eq!(
            s.count_user_turns_since("p", "c", "2026-01-01T00:00:00.000Z")
                .unwrap(),
            1
        );
        assert_eq!(
            s.count_user_turns_since("p", "c", "1970-01-01T00:00:00.000Z")
                .unwrap(),
            2
        );
        assert_eq!(
            s.count_user_turns_since("p", "c", "2026-02-01T00:00:00.000Z")
                .unwrap(),
            0
        );
    }
}

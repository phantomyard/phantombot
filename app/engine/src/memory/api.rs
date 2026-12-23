//! The memory interfaces the rest of the Rust engine codes against (R1, #861).
//!
//! R3 (turn engine), R4 (judge, tick) and R5/R6 (channels, tools) call memory
//! only through these traits, so they can build against stubs while R1 fills
//! in the SQLite implementations. The shapes mirror src/memory/store.ts
//! (`MemoryStore`), src/memory/journal.ts (`JournalStore`, recall) and
//! src/memory/standingMemory.ts. Behaviour, not text, must match TypeScript;
//! the database rows must match exactly (one schema, invariant 102).
//!
//! Every method returns [`Result`]: a failed read on the turn path degrades
//! (the caller logs and carries on without that block), exactly as the
//! TypeScript `try { … } catch { log.warn }` sites do.

use std::time::SystemTime;

/// A memory error. The message is for logs only; callers never match on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemError(pub String);

impl std::fmt::Display for MemError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MemError {}

impl From<rusqlite::Error> for MemError {
    fn from(e: rusqlite::Error) -> Self {
        MemError(e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, MemError>;

/// `Role`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::User => "user",
            Role::Assistant => "assistant",
        }
    }
}

/// `FactSource`: the TRUST axis. principal > self > other > unverified.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FactSource {
    Unverified = 0,
    Other = 1,
    SelfObserved = 2,
    Principal = 3,
}

impl FactSource {
    pub fn as_str(self) -> &'static str {
        match self {
            FactSource::Principal => "principal",
            FactSource::SelfObserved => "self",
            FactSource::Other => "other",
            FactSource::Unverified => "unverified",
        }
    }
    /// `asFactSource`: anything unrecognised reads as `principal`.
    pub fn parse(v: &str) -> Self {
        match v {
            "self" => FactSource::SelfObserved,
            "other" => FactSource::Other,
            "unverified" => FactSource::Unverified,
            _ => FactSource::Principal,
        }
    }
}

/// `TurnOrigin`: the ORIGIN axis, separate from trust.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnOrigin {
    Channel,
    Task,
    Notification,
    Internal,
}

impl TurnOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            TurnOrigin::Channel => "channel",
            TurnOrigin::Task => "task",
            TurnOrigin::Notification => "notification",
            TurnOrigin::Internal => "internal",
        }
    }
    /// `asTurnOrigin`: anything unrecognised reads as `channel`.
    pub fn parse(v: &str) -> Self {
        match v {
            "task" => TurnOrigin::Task,
            "notification" => TurnOrigin::Notification,
            "internal" => TurnOrigin::Internal,
            _ => TurnOrigin::Channel,
        }
    }
}

/// `Turn`.
#[derive(Debug, Clone, PartialEq)]
pub struct Turn {
    pub id: i64,
    pub persona: String,
    pub conversation: String,
    pub role: Role,
    pub text: String,
    pub created_at: SystemTime,
    /// false = QUARANTINED (held-episode payload): replayed, never indexed.
    pub embeddable: bool,
    pub source: FactSource,
    pub origin: TurnOrigin,
}

/// `AppendTurnInput`. `source` defaults: user -> principal, assistant ->
/// unverified (#327). `origin` defaults to channel, `embeddable` to true.
#[derive(Debug, Clone, PartialEq)]
pub struct AppendTurn {
    pub persona: String,
    pub conversation: String,
    pub role: Role,
    pub text: String,
    pub source: Option<FactSource>,
    pub origin: Option<TurnOrigin>,
    pub embeddable: Option<bool>,
}

impl AppendTurn {
    pub fn effective_source(&self) -> FactSource {
        self.source.unwrap_or(match self.role {
            Role::User => FactSource::Principal,
            Role::Assistant => FactSource::Unverified,
        })
    }
}

/// `DurableFact`.
#[derive(Debug, Clone, PartialEq)]
pub struct DurableFact {
    pub id: i64,
    pub persona: String,
    pub conversation: String,
    pub fact: String,
    pub confidence: f64,
    pub source: FactSource,
    pub source_turn_id: Option<i64>,
    pub created_at: SystemTime,
    pub last_seen_at: SystemTime,
}

/// The slice of `MemoryStore` the turn engine (R3), the screener (R4) and
/// the channels (R5) need. The extractor/redaction/admin methods land on
/// this trait as R1 ports them; until then they stay TypeScript-only.
/// `ExtractedFactWrite`: one fact the extractor wants to persist.
#[derive(Debug, Clone, PartialEq)]
pub struct ExtractedFactWrite {
    pub fact: String,
    /// 0..1; clamped on write.
    pub confidence: f64,
    pub source: FactSource,
    pub source_turn_id: Option<i64>,
}

/// `ClaimedExtraction`: leased turns + the ownership token that gates every
/// later commit/release (Kai, PR #320).
#[derive(Debug, Clone, PartialEq)]
pub struct ClaimedExtraction {
    pub token: String,
    pub turns: Vec<Turn>,
}

/// `FactExtractionRequest` (#626): queued eviction-cliff pass.
#[derive(Debug, Clone, PartialEq)]
pub struct FactExtractionRequest {
    pub persona: String,
    pub conversation: String,
    pub requested_at: SystemTime,
    /// Monotonic per-row CAS token for `clear_fact_extraction_request`.
    pub generation: i64,
}

/// `FactPruneCutoffs`: per-source ISO cutoff; last_seen_at < cutoff retires.
#[derive(Debug, Clone, PartialEq)]
pub struct FactPruneCutoffs {
    pub principal: String,
    pub self_observed: String,
    pub other: String,
    pub unverified: String,
}

pub trait TurnStore {
    /// `appendTurn`: created_at = now (UTC).
    fn append_turn(&self, turn: &AppendTurn) -> Result<()>;
    /// `appendTurnPair`: both rows or neither, one IMMEDIATE transaction.
    fn append_turn_pair(&self, user: &AppendTurn, assistant: &AppendTurn) -> Result<()>;
    /// `recentTurns`: newest `n` after the conversation's reset watermark,
    /// returned oldest first.
    fn recent_turns(
        &self,
        persona: &str,
        conversation: &str,
        n: usize,
    ) -> Result<Vec<(Role, String)>>;
    /// `recentTurnsForConversationPrefix`: the newest `n` turns across every
    /// conversation key starting with `prefix`, returned oldest first
    /// (`conversation`, `role`, `text`). `exclude` drops one conversation key
    /// — the current thread, whose turns `runTurn` replays as real history.
    fn recent_turns_for_conversation_prefix(
        &self,
        persona: &str,
        prefix: &str,
        n: usize,
        exclude: Option<&str>,
    ) -> Result<Vec<(String, Role, String)>>;
    /// `countUserTurns`.
    fn count_user_turns(&self, persona: &str, conversation: &str) -> Result<i64>;
    /// `listConversations`: every conversation the persona has turns in,
    /// ordered by name.
    fn list_conversations(&self, persona: &str) -> Result<Vec<String>>;
    /// `purgeQuarantined`: drop embeddable=0 rows once a trusted turn ruled.
    fn purge_quarantined(&self, persona: &str, conversation: &str) -> Result<i64>;
    /// `resetConversationContext` (non-destructive /reset).
    fn reset_conversation_context(&self, persona: &str, conversation: &str) -> Result<i64>;
    /// `topDurableFacts`: confidence then recency. PURE SQL, never an LLM.
    fn top_durable_facts(
        &self,
        persona: &str,
        limit: usize,
        min_confidence: f64,
    ) -> Result<Vec<DurableFact>>;
    /// `touchDurableFacts`: the recall bump.
    fn touch_durable_facts(&self, ids: &[i64]) -> Result<()>;
    /// `appendCapture`: logs one capture for (persona, conversation).
    fn append_capture(&self, persona: &str, conversation: &str, tags: &[String]) -> Result<()>;
    /// `requestFactExtraction`: queue an eviction-cliff pass.
    fn request_fact_extraction(&self, persona: &str, conversation: &str) -> Result<()>;
    /// `turnsAfterId`: full rows after `after_id`, oldest first.
    fn turns_after_id(
        &self,
        persona: &str,
        conversation: &str,
        after_id: i64,
        limit: Option<usize>,
    ) -> Result<Vec<Turn>>;
    /// `listFactExtractionRequests`: all queued requests, oldest first.
    fn list_fact_extraction_requests(&self) -> Result<Vec<FactExtractionRequest>>;
    /// `clearFactExtractionRequest`: generation CAS delete; true = removed.
    fn clear_fact_extraction_request(
        &self,
        persona: &str,
        conversation: &str,
        snapshot_generation: i64,
    ) -> Result<bool>;
    /// `claimEvictedForExtraction`: one IMMEDIATE txn — read cursor, lease
    /// evicted turns above it or with a stale lease, advance cursor.
    fn claim_evicted_for_extraction(
        &self,
        persona: &str,
        conversation: &str,
        window_size: usize,
        limit: usize,
        lease_ms: u64,
    ) -> Result<ClaimedExtraction>;
    /// `releaseExtractionLease`: expire leases this token still owns.
    fn release_extraction_lease(
        &self,
        persona: &str,
        conversation: &str,
        turn_ids: &[i64],
        token: &str,
    ) -> Result<()>;
    /// `commitExtraction`: write facts + drop lease iff token still holds it.
    fn commit_extraction(
        &self,
        persona: &str,
        conversation: &str,
        turn_id: i64,
        token: &str,
        facts: &[ExtractedFactWrite],
    ) -> Result<bool>;
    /// `commitExtractedTurn`: no-fact commit; drop lease iff token matches.
    fn commit_extracted_turn(
        &self,
        persona: &str,
        conversation: &str,
        turn_id: i64,
        token: &str,
    ) -> Result<()>;
    /// `pruneExpiredDurableFacts`: rows pruned.
    fn prune_expired_durable_facts(&self, persona: &str, cutoffs: &FactPruneCutoffs)
        -> Result<i64>;
}

/// `JournalSource`: self | heartbeat | task | channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JournalSource {
    SelfWritten,
    Heartbeat,
    Task,
    Channel,
}

impl JournalSource {
    pub fn as_str(self) -> &'static str {
        match self {
            JournalSource::SelfWritten => "self",
            JournalSource::Heartbeat => "heartbeat",
            JournalSource::Task => "task",
            JournalSource::Channel => "channel",
        }
    }
    /// `asJournalSource`: anything unrecognised reads as `self`.
    pub fn parse(v: &str) -> Self {
        match v {
            "heartbeat" => JournalSource::Heartbeat,
            "task" => JournalSource::Task,
            "channel" => JournalSource::Channel,
            _ => JournalSource::SelfWritten,
        }
    }
}

/// `JournalEntry`.
#[derive(Debug, Clone, PartialEq)]
pub struct JournalEntry {
    pub id: String,
    pub persona: String,
    /// UTC day, `YYYY-MM-DD`.
    pub date: String,
    pub content: String,
    /// Lowercased, de-duplicated, sorted.
    pub tags: Vec<String>,
    pub source: JournalSource,
    pub conversation: Option<String>,
    pub created_at: SystemTime,
}

/// `AppendJournalInput`.
#[derive(Debug, Clone, PartialEq)]
pub struct AppendJournal {
    pub persona: String,
    pub date: String,
    pub content: String,
    pub tags: Vec<String>,
    pub source: JournalSource,
    pub conversation: Option<String>,
    pub created_at: Option<SystemTime>,
}

/// `JournalStore` (writes) plus the per-turn recall read.
pub trait Journal {
    /// `append`: same (persona, date, normalised content) merges tags into
    /// the existing row. Returns the row and whether it was created.
    fn append(&self, input: &AppendJournal) -> Result<(JournalEntry, bool)>;
    /// `byDate`, chronological.
    fn by_date(&self, persona: &str, date: &str) -> Result<Vec<JournalEntry>>;
    /// The rendered "Daily journal" block (lib/dailyRecall.ts): today, plus
    /// yesterday when its sweep did not finish. None = nothing to inject.
    /// `persona_dir` holds `memory/<date>.md` and the nightly ledger.
    fn daily_recall(
        &self,
        persona: &str,
        persona_dir: &std::path::Path,
        now: SystemTime,
    ) -> Result<Option<String>>;
}

/// The five drawers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrawerKind {
    People,
    Decisions,
    Lessons,
    Commitments,
    Norms,
}

impl DrawerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            DrawerKind::People => "people",
            DrawerKind::Decisions => "decisions",
            DrawerKind::Lessons => "lessons",
            DrawerKind::Commitments => "commitments",
            DrawerKind::Norms => "norms",
        }
    }
}

/// Drawer reads/writes used by the turn path, `memory drawers` and nightly.
pub trait Drawers {
    /// `buildStandingMemory`: the "Standing memory" block, packed to
    /// `cap_bytes`; commitments matching `query` first. None = empty.
    fn standing_memory(
        &self,
        persona: &str,
        query: Option<&str>,
        cap_bytes: usize,
        now: SystemTime,
    ) -> Result<Option<String>>;
    /// File one entry; the id is derived from the text, so twice = no-op.
    fn file(&self, persona: &str, kind: DrawerKind, text: &str) -> Result<String>;
    /// Close a commitment as met (`discharge`) or missed (`expire`).
    fn close_commitment(&self, persona: &str, id: &str, met: bool) -> Result<CloseOutcome>;
}

/// What `memory drawers --discharge|--expire` found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloseOutcome {
    /// Was active, now closed as asked.
    Closed,
    /// Not active: `status` it holds; `same` = already closed this way (exit 0).
    Already { status: String, same: bool },
    /// No commitment with this id for this persona.
    NotFound,
}

/// The search index the turn path writes to after every turn
/// (memory/turnIndexer.ts) and reads for "Retrieved context".
pub trait TurnIndex {
    /// Index one conversation's new turns (skips embeddable=0).
    fn index_conversation(&self, persona: &str, conversation: &str) -> Result<usize>;
    /// The rendered "Retrieved context for this turn" block, or None.
    fn retrieve(&self, persona: &str, query: &str, limit: usize) -> Result<Option<String>>;
}

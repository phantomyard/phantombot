//! The heartbeat's mechanical steps (src/lib/heartbeat.ts), ported for R1e
//! part 3 (#861): promote tagged lines, expire scheduler commitments,
//! staleness scan of MEMORY.md's `## Recent`. No LLM call.

use std::path::Path;
use std::sync::OnceLock;
use std::time::SystemTime;

use regex::Regex;

use super::api::{DrawerKind, FactSource, JournalSource, Result};
use super::drawers::{DrawerStatus, FileDrawerEntry};
use super::store::SqliteMemoryStore;
use crate::js;

pub const TAG_TO_DRAWER: [(&str, DrawerKind); 10] = [
    ("decision", DrawerKind::Decisions),
    ("decisions", DrawerKind::Decisions),
    ("lesson", DrawerKind::Lessons),
    ("lessons", DrawerKind::Lessons),
    ("person", DrawerKind::People),
    ("people", DrawerKind::People),
    ("commitment", DrawerKind::Commitments),
    ("commitments", DrawerKind::Commitments),
    ("norm", DrawerKind::Norms),
    ("norms", DrawerKind::Norms),
];

/// `TAG_TO_DRAWER[tag]`.
pub fn tag_to_drawer(tag: &str) -> Option<DrawerKind> {
    let t = tag.to_lowercase();
    TAG_TO_DRAWER
        .into_iter()
        .find(|(k, _)| *k == t)
        .map(|(_, kind)| kind)
}

/// The exact line `task add` journals (src/cli/task.ts writeCommitmentToDaily).
pub fn scheduler_commitment() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^(\[commitment\] )?task \d+: .* — fires \d{4}-").unwrap())
}

fn tag_pattern() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)^\s*-?\s*\[([a-z]+)\]\s+(.+)$").unwrap())
}

fn leading_bullet() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^[-*]\s+").unwrap())
}

/// `dayStart`: midnight UTC for a `YYYY-MM-DD` name.
fn day_start(today: &str) -> Option<f64> {
    js::parse_iso(&format!("{today}T00:00:00Z"))
}

/// `isMachineRow`: a journal row the scheduler wrote, or one captured by a
/// scheduled (`tick:`) turn.
fn is_machine_row(entry: &super::api::JournalEntry) -> bool {
    entry.source == JournalSource::Task
        || entry
            .conversation
            .as_deref()
            .is_some_and(|c| c.starts_with("tick:"))
}

/// `Promoted`: `{ drawer, line }`.
#[derive(Debug, Clone, PartialEq)]
pub struct Promoted {
    pub drawer: String,
    pub line: String,
}

/// `promoteTaggedLines`: file today's `[tag]` lines as drawer rows. Reads
/// the journal rows (`journal_entries`) — the live path.
pub fn promote_tagged_lines(
    store: &SqliteMemoryStore,
    persona: &str,
    today: &str,
    now: SystemTime,
) -> Result<Vec<Promoted>> {
    let mut promoted = Vec::new();
    let asserted = day_start(today).unwrap_or_else(|| js::ms_of(now));
    let origin = format!("memory/{today}.md");
    let file = |line: &str, kind: DrawerKind, promoted: &mut Vec<Promoted>| {
        let input = FileDrawerEntry {
            persona: persona.to_string(),
            kind: Some(kind),
            content: line.to_string(),
            weight: None,
            supersedes: None,
            source: Some(FactSource::SelfObserved),
            origin: Some(origin.clone()),
            asserted_at_ms: Some(asserted),
        };
        match store.drawer_file_entry(&input) {
            Ok(out) if out.inserted => promoted.push(Promoted {
                drawer: kind.as_str().to_string(),
                line: line.to_string(),
            }),
            Ok(_) => {}
            Err(e) => {
                crate::log::warn(
                    "heartbeat: could not file tagged line",
                    &[
                        ("kind", serde_json::json!(kind.as_str())),
                        ("error", serde_json::json!(e.to_string())),
                    ],
                );
            }
        }
    };

    for entry in store.journal_tagged_for_day(persona, today)? {
        let iso_dt = js::iso(js::ms_of(entry.created_at));
        let hhmm: String = iso_dt.chars().skip(11).take(5).collect();
        let stamp = format!(" · {hhmm}Z");
        let machine = is_machine_row(&entry);
        for tag in &entry.tags {
            let Some(kind) = tag_to_drawer(tag) else {
                continue;
            };
            if kind == DrawerKind::Commitments && machine {
                continue;
            }
            let line = format!("[{tag}] {}{stamp}", entry.content);
            file(&line, kind, &mut promoted);
        }
    }
    Ok(promoted)
}

/// `promoteTaggedLines` without a journal store: reads the daily markdown
/// file. Kept for a persona whose rows have not been ingested yet.
pub fn promote_tagged_lines_from_file(
    store: &SqliteMemoryStore,
    persona_dir: &Path,
    persona: &str,
    today: &str,
    now: SystemTime,
) -> Result<Vec<Promoted>> {
    let mut promoted = Vec::new();
    let asserted = day_start(today).unwrap_or_else(|| js::ms_of(now));
    let origin = format!("memory/{today}.md");
    let path = persona_dir.join("memory").join(format!("{today}.md"));
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Ok(promoted);
    };
    for raw in text.split('\n') {
        let Some(m) = tag_pattern().captures(raw) else {
            continue;
        };
        let tag = m[1].to_lowercase();
        let Some(kind) = tag_to_drawer(&tag) else {
            continue;
        };
        let line = leading_bullet().replace(raw.trim(), "").to_string();
        let input = FileDrawerEntry {
            persona: persona.to_string(),
            kind: Some(kind),
            content: line.clone(),
            weight: None,
            supersedes: None,
            source: Some(FactSource::SelfObserved),
            origin: Some(origin.clone()),
            asserted_at_ms: Some(asserted),
        };
        match store.drawer_file_entry(&input) {
            Ok(out) if out.inserted => promoted.push(Promoted {
                drawer: kind.as_str().to_string(),
                line,
            }),
            Ok(_) => {}
            Err(e) => {
                crate::log::warn(
                    "heartbeat: could not file tagged line",
                    &[
                        ("kind", serde_json::json!(kind.as_str())),
                        ("error", serde_json::json!(e.to_string())),
                    ],
                );
            }
        }
    }
    Ok(promoted)
}

/// `expireSchedulerCommitments`: expire scheduler bookkeeping filed as
/// commitments before #761. Status `expired`, never deleted.
pub fn expire_scheduler_commitments(store: &SqliteMemoryStore, persona: &str) -> Result<usize> {
    let mut n = 0;
    for e in store.drawer_list(persona, Some(DrawerKind::Commitments))? {
        if e.status != DrawerStatus::Active || !scheduler_commitment().is_match(&e.content) {
            continue;
        }
        store.drawer_set_status(&e.id, DrawerStatus::Expired)?;
        n += 1;
    }
    Ok(n)
}

#[derive(Debug, Clone, PartialEq)]
pub struct StaleRecent {
    pub line: String,
    pub age_hours: i64,
}

fn date_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(\d{4}-\d{2}-\d{2})").unwrap())
}

fn recent_header() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)^##\s+Recent\b").unwrap())
}

fn any_section() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^##\s+").unwrap())
}

/// `extractRecentSection`: the body of `## Recent` in MEMORY.md.
pub fn extract_recent_section(memory_md: &str) -> Option<String> {
    let mut in_recent = false;
    let mut out: Vec<&str> = Vec::new();
    for line in memory_md.split('\n') {
        if recent_header().is_match(line) {
            in_recent = true;
            continue;
        }
        if in_recent && any_section().is_match(line) {
            break;
        }
        if in_recent {
            out.push(line);
        }
    }
    in_recent.then(|| out.join("\n"))
}

/// `checkStaleness`: scan MEMORY.md's `## Recent` for date-stamped lines
/// older than `threshold_hours` (default 48).
pub fn check_staleness(
    persona_dir: &Path,
    now: SystemTime,
    threshold_hours: f64,
) -> Vec<StaleRecent> {
    let mem_path = persona_dir.join("MEMORY.md");
    let Ok(text) = std::fs::read_to_string(&mem_path) else {
        return Vec::new();
    };
    let Some(recent) = extract_recent_section(&text) else {
        return Vec::new();
    };
    let now_ms = js::ms_of(now);
    let mut out = Vec::new();
    for line in recent.split('\n') {
        let Some(m) = date_re().captures(line) else {
            continue;
        };
        let Some(line_ms) = js::parse_iso(&format!("{}T00:00:00Z", &m[1])) else {
            continue;
        };
        let age_hours = (now_ms - line_ms) / 3_600_000.0;
        if age_hours >= threshold_hours {
            out.push(StaleRecent {
                line: line.trim().to_string(),
                age_hours: js_round(age_hours) as i64,
            });
        }
    }
    out
}

/// `Math.round`: half toward +∞.
fn js_round(x: f64) -> f64 {
    (x + 0.5).floor()
}

// ---------------------------------------------------------------------------
// runHeartbeat (lib/heartbeat.ts)
// ---------------------------------------------------------------------------

use super::api::MemError;
use super::drawer_index::sync_drawer_index;
use super::drawer_retire::{retire_drawers, DrawerRetirement};
use super::drawer_sync::{sync_drawers, DrawerSyncResult};
use super::index_write;
use super::journal_ingest::{absorb_day, JournalIngestResult};
use super::journal_render::index_open_day;

#[derive(Debug, Clone, Default)]
pub struct HeartbeatResult {
    pub promoted: Vec<Promoted>,
    pub drawer_sync: Option<DrawerSyncResult>,
    pub drawer_retirement: Option<Vec<DrawerRetirement>>,
    pub journal_ingest: Option<Vec<JournalIngestResult>>,
    pub stale_recent: Vec<StaleRecent>,
    pub indexed_files: usize,
}

/// `runHeartbeat`: the whole mechanical pass (no update check — that needs
/// the channel transports, R3/R5).
pub fn run_heartbeat(
    store: &SqliteMemoryStore,
    persona_dir: &Path,
    persona: &str,
    today: &str,
    now: SystemTime,
    index_path: Option<&Path>,
) -> HeartbeatResult {
    let mut out = HeartbeatResult::default();
    // `indexPath` omitted: the FTS refresh and the drawer index are skipped,
    // exactly as the TS `input.indexPath ? open : null` and `indexDrawers`
    // guard do. The open journal day is still published, under the default
    // index path (TS `indexOpenDay` falls back to `memoryIndexPath`).
    match drawers_step(store, persona_dir, persona, today, now, index_path) {
        Ok((promoted, drawer_sync, retirement, journal_ingest)) => {
            if !promoted.is_empty() {
                crate::log::info(
                    "heartbeat: promoted",
                    &[("count", serde_json::json!(promoted.len()))],
                );
            }
            out.promoted = promoted;
            out.drawer_sync = Some(drawer_sync);
            out.drawer_retirement = Some(retirement);
            out.journal_ingest = journal_ingest;
        }
        Err(e) => {
            crate::log::warn(
                "heartbeat: drawer step threw unexpectedly",
                &[("error", serde_json::json!(e.to_string()))],
            );
        }
    }

    out.stale_recent = check_staleness(persona_dir, now, 48.0);
    if !out.stale_recent.is_empty() {
        crate::log::warn(
            "heartbeat: stale items in ## Recent",
            &[
                ("count", serde_json::json!(out.stale_recent.len())),
                (
                    "sample",
                    serde_json::json!(out
                        .stale_recent
                        .iter()
                        .take(3)
                        .map(|s| serde_json::json!({"line": s.line, "ageHours": s.age_hours}))
                        .collect::<Vec<_>>()),
                ),
            ],
        );
    }

    // FTS-only refresh. Don't touch embeddings. No index path, no refresh.
    if let Some(idx) = index_path {
        if let Ok(w) = index_write::open(idx) {
            if let Ok(r) = w.refresh_stale(persona_dir, false) {
                out.indexed_files = r.indexed;
            }
        }
    }
    out
}

#[allow(clippy::type_complexity)]
fn drawers_step(
    store: &SqliteMemoryStore,
    persona_dir: &Path,
    persona: &str,
    today: &str,
    now: SystemTime,
    idx: Option<&Path>,
) -> Result<(
    Vec<Promoted>,
    DrawerSyncResult,
    Vec<DrawerRetirement>,
    Option<Vec<JournalIngestResult>>,
)> {
    let drawer_sync = sync_drawers(store, persona_dir, persona, false, now)?;
    let filed: usize = drawer_sync.ingested.iter().map(|r| r.inserted).sum();
    if filed > 0 {
        crate::log::info(
            "heartbeat: filed drawer entries",
            &[
                ("persona", serde_json::json!(persona)),
                ("inserted", serde_json::json!(filed)),
                (
                    "drawers",
                    serde_json::json!(drawer_sync
                        .ingested
                        .iter()
                        .map(|r| r.kind.as_str())
                        .collect::<Vec<_>>()),
                ),
            ],
        );
    }

    // Journal first: absorb markdown before anything reads it, and keep the
    // open day's index entry current (not a render — today's markdown is the
    // nightly's to write).
    let mut journal_ingest: Option<Vec<JournalIngestResult>> = None;
    match absorb_day(store, persona_dir, persona, today) {
        Ok(absorbed) => {
            let mut v = Vec::new();
            if let Some(a) = absorbed {
                if a.inserted > 0 {
                    crate::log::info(
                        "heartbeat: absorbed journal lines from markdown",
                        &[
                            ("persona", serde_json::json!(persona)),
                            ("date", serde_json::json!(today)),
                            ("inserted", serde_json::json!(a.inserted)),
                        ],
                    );
                }
                v.push(a);
            }
            journal_ingest = Some(v);
            index_open_day(store, persona, today, idx);
        }
        Err(e) => {
            crate::log::warn(
                "heartbeat: journal absorb failed",
                &[("error", serde_json::json!(e.to_string()))],
            );
        }
    }

    let promoted = promote_tagged_lines(store, persona, today, now)?;
    let expired = expire_scheduler_commitments(store, persona)?;
    if expired > 0 {
        crate::log::info(
            "heartbeat: expired scheduler commitments",
            &[
                ("persona", serde_json::json!(persona)),
                ("expired", serde_json::json!(expired)),
            ],
        );
    }
    let retirement = retire_drawers(store, persona_dir, persona, None, now)?;
    let held: Vec<&DrawerRetirement> = retirement.iter().filter(|r| r.status == "held").collect();
    let fresh: Vec<&DrawerRetirement> = held
        .iter()
        .copied()
        .filter(|r| r.first_hold != Some(false))
        .collect();
    if !fresh.is_empty() {
        crate::log::warn(
            "heartbeat: drawer files kept back from retirement",
            &[
                ("persona", serde_json::json!(persona)),
                (
                    "drawers",
                    serde_json::json!(fresh
                        .iter()
                        .map(|r| format!(
                            "{}: {}",
                            r.kind.as_str(),
                            r.reason.clone().unwrap_or_default()
                        ))
                        .collect::<Vec<_>>()),
                ),
            ],
        );
    } else if !held.is_empty() {
        crate::log::info(
            "heartbeat: drawer files still held back",
            &[
                ("persona", serde_json::json!(persona)),
                (
                    "drawers",
                    serde_json::json!(held.iter().map(|r| r.kind.as_str()).collect::<Vec<_>>()),
                ),
                ("since", serde_json::json!(held[0].held_since)),
            ],
        );
    }

    // Drawer rows into the search index, after this cycle's promotion.
    // No index path → not opened, not synced (the TS guard skips both).
    if let Some(idx) = idx {
        if let Ok(w) = index_write::open(idx) {
            match sync_drawer_index(&w, store, persona) {
                Ok(r) if r.upserted > 0 || r.removed > 0 => {
                    crate::log::info(
                        "heartbeat: drawer index synced",
                        &[
                            ("persona", serde_json::json!(persona)),
                            ("upserted", serde_json::json!(r.upserted)),
                            ("removed", serde_json::json!(r.removed)),
                        ],
                    );
                }
                Ok(_) => {}
                Err(e) => {
                    crate::log::warn(
                        "heartbeat: drawer index sync failed",
                        &[("error", serde_json::json!(e.to_string()))],
                    );
                }
            }
        }
    }

    let _ = MemError;
    Ok((promoted, drawer_sync, retirement, journal_ingest))
}

//! Markdown → `journal_entries` (src/memory/journalIngest.ts), ported for
//! R1e part 3 (#861). The parser plus absorbDay, on the write path and
//! before a day is rendered.

use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use regex::Regex;

use super::api::{AppendJournal, Journal, JournalSource, Result};
use super::journal_render::index_open_day;
use super::store::{self, SqliteMemoryStore};
use crate::js;

fn day_header() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^#\s*\d{4}-\d{2}-\d{2}\s*$").unwrap())
}
fn rule_line() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^-{3,}$").unwrap())
}
fn bullet() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^[-*]\s+").unwrap())
}
fn tag_marker() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)^\[([a-z][a-z0-9_-]*(?:\s*,\s*[a-z][a-z0-9_-]*)*)\]\s*").unwrap()
    })
}
fn stamp() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"\s*·\s*(\d{2}):(\d{2})Z\s*$").unwrap())
}
fn task_line() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)^task\s+\d+:\s").unwrap())
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedJournalLine {
    pub content: String,
    pub tags: Vec<String>,
    /// Minutes past midnight UTC, from the trailing stamp.
    pub minutes: Option<u32>,
    pub source: JournalSource,
}

/// `parseJournalLine`: one daily-file line → entry, or None.
pub fn parse_journal_line(raw: &str) -> Option<ParsedJournalLine> {
    let mut line = raw.trim().to_string();
    if line.is_empty() {
        return None;
    }
    if day_header().is_match(&line) {
        return None;
    }
    if rule_line().is_match(&line) {
        return None;
    }
    line = bullet().replace(&line, "").to_string();

    let mut tags: Vec<String> = Vec::new();
    loop {
        let Some(c) = tag_marker().captures(&line) else {
            break;
        };
        let whole = c[0].len();
        for t in c[1].split(',') {
            tags.push(t.trim().to_lowercase());
        }
        line = line[whole..].to_string();
    }

    let mut minutes: Option<u32> = None;
    if let Some(c) = stamp().captures(&line) {
        let h: u32 = c[1].parse().ok()?;
        let m: u32 = c[2].parse().ok()?;
        minutes = Some(h * 60 + m);
        let idx = c.get(0).unwrap().start();
        line = line[..idx].to_string();
    }

    let content = line.trim().to_string();
    if content.is_empty() {
        return None;
    }
    let source = if task_line().is_match(&content) {
        JournalSource::Task
    } else {
        JournalSource::SelfWritten
    };
    Some(ParsedJournalLine {
        content,
        tags,
        minutes,
        source,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct JournalIngestResult {
    pub date: String,
    pub parsed: usize,
    pub inserted: usize,
    pub merged: usize,
}

fn day_time(date: &str, minutes: Option<u32>) -> SystemTime {
    let base = js::parse_iso(&format!("{date}T00:00:00.000Z"));
    match base {
        None => SystemTime::now(),
        Some(ms) => {
            let ms = ms + f64::from(minutes.unwrap_or(0)) * 60_000.0;
            UNIX_EPOCH + Duration::from_millis(ms.max(0.0) as u64)
        }
    }
}

/// `ingestJournalMarkdown`: ingest one day's markdown text as rows.
pub fn ingest_journal_markdown(
    store: &SqliteMemoryStore,
    persona: &str,
    date: &str,
    text: &str,
) -> Result<JournalIngestResult> {
    let mut parsed = 0;
    let mut inserted = 0;
    let mut merged = 0;
    for raw in text.split('\n') {
        let Some(line) = parse_journal_line(raw) else {
            continue;
        };
        parsed += 1;
        let input = AppendJournal {
            persona: persona.to_string(),
            date: date.to_string(),
            content: line.content,
            tags: line.tags,
            source: line.source,
            conversation: None,
            created_at: Some(day_time(date, line.minutes)),
        };
        let (_, was_inserted) = store.append(&input)?;
        if was_inserted {
            inserted += 1;
        } else {
            merged += 1;
        }
    }
    Ok(JournalIngestResult {
        date: date.to_string(),
        parsed,
        inserted,
        merged,
    })
}

/// `absorbDay`: absorb one day's markdown file into rows, if it exists.
/// Returns None when there is no file. Errors are logged, not thrown.
pub fn absorb_day(
    store: &SqliteMemoryStore,
    persona_dir: &Path,
    persona: &str,
    date: &str,
) -> Result<Option<JournalIngestResult>> {
    let path = persona_dir.join("memory").join(format!("{date}.md"));
    if !path.exists() {
        return Ok(None);
    }
    match std::fs::read_to_string(&path) {
        Err(e) => {
            crate::log::warn(
                "journal: could not absorb daily file",
                &[
                    ("persona", serde_json::json!(persona)),
                    ("date", serde_json::json!(date)),
                    ("error", serde_json::json!(e.to_string())),
                ],
            );
            Ok(None)
        }
        Ok(text) => match ingest_journal_markdown(store, persona, date, &text) {
            Ok(r) => Ok(Some(r)),
            Err(e) => {
                crate::log::warn(
                    "journal: could not absorb daily file",
                    &[
                        ("persona", serde_json::json!(persona)),
                        ("date", serde_json::json!(date)),
                        ("error", serde_json::json!(e.to_string())),
                    ],
                );
                Ok(None)
            }
        },
    }
}

/// `writeJournalEntry`: the single journal WRITE path — absorb, append,
/// index the open day. Best-effort: returns false rather than throwing.
pub fn write_journal_entry(
    db_path: &Path,
    persona_dir: &Path,
    input: &AppendJournal,
    index_path: Option<&Path>,
    skip_index: bool,
) -> bool {
    let store = match store::open(db_path) {
        Ok(s) => s,
        Err(e) => {
            crate::log::warn(
                "journal: entry write failed",
                &[
                    ("persona", serde_json::json!(input.persona)),
                    ("date", serde_json::json!(input.date)),
                    ("error", serde_json::json!(e.to_string())),
                ],
            );
            return false;
        }
    };
    if let Err(e) = absorb_day(&store, persona_dir, &input.persona, &input.date) {
        crate::log::warn(
            "journal: entry write failed",
            &[
                ("persona", serde_json::json!(input.persona)),
                ("date", serde_json::json!(input.date)),
                ("error", serde_json::json!(e.to_string())),
            ],
        );
        return false;
    }
    if let Err(e) = store.append(input) {
        crate::log::warn(
            "journal: entry write failed",
            &[
                ("persona", serde_json::json!(input.persona)),
                ("date", serde_json::json!(input.date)),
                ("error", serde_json::json!(e.to_string())),
            ],
        );
        return false;
    }
    if !skip_index {
        index_open_day(&store, &input.persona, &input.date, index_path);
    }
    true
}

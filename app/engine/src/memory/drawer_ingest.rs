//! Markdown drawers → `drawer_entries` (src/memory/drawerIngest.ts), ported
//! for R1e part 3 (#861).
//!
//! One-way ingest: the parser reads four years of hand-written and
//! LLM-written drawer prose, files rows (re-running reaffirms, ids being
//! content derived) and never writes the markdown back.

use std::path::Path;
use std::sync::OnceLock;
use std::time::SystemTime;

use regex::Regex;

use super::api::FactSource;
use super::api::{DrawerKind, Result};
use super::drawers::{drawer_entry_id, FileDrawerEntry};
use super::store::SqliteMemoryStore;
use crate::js;

/// A parsed entry from one drawer file.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedDrawerEntry {
    pub content: String,
    /// Section date if the enclosing `## ` header was a date.
    pub date: Option<String>,
    /// The `<!-- id: kind:hexid -->` marker trailing this entry, if present.
    pub id_marker: Option<(String, String)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct IngestResult {
    pub kind: DrawerKind,
    pub path: String,
    pub parsed: usize,
    pub inserted: usize,
    pub reaffirmed: usize,
}

fn date_header() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^##\s+(\d{4}-\d{2}-\d{2})\s*$").unwrap())
}
fn section_header() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^##\s+").unwrap())
}
fn entry_header() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^###\s+(.*)$").unwrap())
}
fn flat_bullet() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^-\s+(.*)$").unwrap())
}
fn id_marker() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^<!--\s*id:\s*([a-z][a-z]*):([0-9a-f]{16})\s*-->$").unwrap())
}
fn doubled_dash() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^-\s+").unwrap())
}

/// `parseDrawer`: split one drawer file into entries.
pub fn parse_drawer(text: &str) -> Vec<ParsedDrawerEntry> {
    struct Open {
        lines: Vec<String>,
        date: Option<String>,
        block: bool,
        id_marker: Option<(String, String)>,
    }
    let mut out = Vec::new();
    let mut date: Option<String> = None;
    let mut open: Option<Open> = None;

    fn flush(out: &mut Vec<ParsedDrawerEntry>, open: &mut Option<Open>) {
        if let Some(o) = open.take() {
            let content = o.lines.join("\n").trim().to_string();
            if !content.is_empty() {
                out.push(ParsedDrawerEntry {
                    content,
                    date: o.date,
                    id_marker: o.id_marker,
                });
            }
        }
    }

    let mut prev_blank = true;
    for raw in text.split('\n') {
        let line = raw.trim_end();
        let blank = line.trim().is_empty();
        let was_blank = prev_blank;
        prev_blank = blank;
        if let Some(m) = date_header().captures(line) {
            flush(&mut out, &mut open);
            date = Some(m[1].to_string());
            continue;
        }
        if let Some(m) = section_header().find(line) {
            // `^##\s+(?!#)`: a `###` entry header is not a section header.
            if !line[m.end()..].starts_with('#') {
                flush(&mut out, &mut open);
                date = None;
                continue;
            }
        }
        if let Some(m) = entry_header().captures(line) {
            flush(&mut out, &mut open);
            open = Some(Open {
                lines: vec![m[1].trim().to_string()],
                date: date.clone(),
                block: true,
                id_marker: None,
            });
            continue;
        }
        let marker = open
            .as_ref()
            .and_then(|_| id_marker().captures(line.trim()));
        if let Some(m) = marker {
            if let Some(o) = open.as_mut() {
                o.id_marker = Some((m[1].to_string(), m[2].to_string()));
            }
            continue;
        }
        if let Some(m) = flat_bullet().captures(line) {
            let is_block = open.as_ref().is_some_and(|o| o.block);
            if !is_block || was_blank {
                flush(&mut out, &mut open);
                let content = doubled_dash().replace(&m[1], "").trim().to_string();
                if !content.is_empty() {
                    open = Some(Open {
                        lines: vec![content],
                        date: date.clone(),
                        block: false,
                        id_marker: None,
                    });
                }
                continue;
            }
        }
        if open.as_ref().is_some_and(|o| o.block) {
            if let Some(o) = open.as_mut() {
                o.lines.push(line.to_string());
            }
            continue;
        }
        if let Some(o) = open.as_mut() {
            if blank {
                flush(&mut out, &mut open);
            } else if raw.starts_with(char::is_whitespace) {
                o.lines.push(line.to_string());
            } else {
                flush(&mut out, &mut open);
            }
            continue;
        }
    }
    flush(&mut out, &mut open);
    out
}

/// `drawerPath`: `memory/<kind>.md` with a forward slash everywhere.
pub fn drawer_path(kind: DrawerKind) -> String {
    format!("memory/{}.md", kind.as_str())
}

fn ms_of_date(date: &str) -> Option<f64> {
    js::parse_iso(&format!("{date}T00:00:00Z"))
}

fn entry_date_ms(date: Option<&str>, fallback: f64, now: f64) -> f64 {
    let Some(d) = date else { return fallback };
    match ms_of_date(d) {
        None => fallback,
        Some(p) if p > now => now,
        Some(p) => p,
    }
}

fn file_date_ms(abs: &Path, now: f64) -> f64 {
    match std::fs::metadata(abs).and_then(|m| m.modified()) {
        Ok(t) => {
            let m = js::ms_of(t);
            if m > now {
                now
            } else {
                m
            }
        }
        Err(_) => now,
    }
}

/// `ingestDrawerFile`: file one drawer file's entries as rows.
pub fn ingest_drawer_file(
    store: &SqliteMemoryStore,
    persona_dir: &Path,
    persona: &str,
    kind: DrawerKind,
    now: SystemTime,
) -> Result<IngestResult> {
    let rel = drawer_path(kind);
    let abs = persona_dir.join(&rel);
    let mut result = IngestResult {
        kind,
        path: rel.clone(),
        parsed: 0,
        inserted: 0,
        reaffirmed: 0,
    };
    if !abs.exists() {
        return Ok(result);
    }
    let text = std::fs::read_to_string(&abs).map_err(|e| super::api::MemError(e.to_string()))?;
    let now_ms = js::ms_of(now);
    let fallback = file_date_ms(&abs, now_ms);
    let entries = parse_drawer(&text);
    result.parsed = entries.len();
    for entry in &entries {
        let asserted = entry_date_ms(entry.date.as_deref(), fallback, now_ms);
        let input = FileDrawerEntry {
            persona: persona.to_string(),
            kind: Some(kind),
            content: entry.content.clone(),
            weight: None,
            supersedes: None,
            // `self`, not `principal`: the persona's own filed beliefs.
            source: Some(FactSource::SelfObserved),
            origin: Some(rel.clone()),
            asserted_at_ms: Some(asserted),
        };
        let outcome = store.drawer_file_entry(&input)?;
        if outcome.inserted {
            result.inserted += 1;
        } else {
            result.reaffirmed += 1;
        }
    }
    Ok(result)
}

/// `ingestDrawers`: all five drawers.
pub fn ingest_drawers(
    store: &SqliteMemoryStore,
    persona_dir: &Path,
    persona: &str,
    now: SystemTime,
) -> Result<Vec<IngestResult>> {
    let mut out = Vec::new();
    for kind in super::drawers::DRAWER_KINDS {
        out.push(ingest_drawer_file(store, persona_dir, persona, kind, now)?);
    }
    Ok(out)
}

/// `describeIngest`: `decisions.md: 1411 parsed, 1347 new`.
pub fn describe_ingest(r: &IngestResult) -> String {
    let base = r.path.rsplit('/').next().unwrap_or(&r.path);
    format!(
        "{base}: {} parsed, {} new, {} already filed",
        r.parsed, r.inserted, r.reaffirmed
    )
}

/// The id of a parsed entry under a persona + kind (`drawerEntryId`).
pub fn parsed_entry_id(persona: &str, kind: DrawerKind, content: &str) -> String {
    drawer_entry_id(persona, kind, content)
}

//! The markdown drawers as a LIVE projection of `drawer_entries`
//! (src/memory/drawerSync.ts): sync rows from the files, hold state for
//! retirement, ranked rendering and the briefing section. Ported for R1e
//! part 3 (#861).

use std::path::Path;
use std::sync::OnceLock;
use std::time::SystemTime;

use regex::Regex;
use sha2::{Digest, Sha256};

use super::api::{DrawerKind, Result};
use super::drawer_ingest::{drawer_path, ingest_drawer_file, IngestResult};
use super::drawers::{relevance_first, DrawerEntry, DRAWER_KINDS};
use super::store::SqliteMemoryStore;
use crate::js;

#[derive(Debug, Clone, Default)]
pub struct DrawerSyncResult {
    pub ingested: Vec<IngestResult>,
    pub unchanged: Vec<DrawerKind>,
    pub missing: Vec<DrawerKind>,
}

fn sha256(text: &str) -> String {
    let mut h = Sha256::new();
    h.update(text.as_bytes());
    h.finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>()
}

/// `noteDrawerHold`: remember a held drawer and say whether this is NEWS.
pub fn note_drawer_hold(
    db: &rusqlite::Connection,
    persona: &str,
    path: &str,
    reason: &str,
    now: SystemTime,
) -> Result<(bool, String)> {
    let prev: Option<(String, String)> = db
        .query_row(
            "SELECT reason, first_held_at FROM drawer_hold_state WHERE persona = ? AND path = ?",
            rusqlite::params![persona, path],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok();
    if let Some((prev_reason, prev_since)) = &prev {
        if prev_reason == reason {
            return Ok((false, prev_since.clone()));
        }
    }
    let held_since = prev
        .map(|(_, s)| s)
        .unwrap_or_else(|| js::iso(js::ms_of(now)));
    db.execute(
        "INSERT INTO drawer_hold_state (persona, path, reason, first_held_at)
         VALUES (?, ?, ?, ?)
         ON CONFLICT (persona, path) DO UPDATE
           SET reason = excluded.reason",
        rusqlite::params![persona, path, reason, held_since],
    )?;
    Ok((true, held_since))
}

/// `clearDrawerHold`.
pub fn clear_drawer_hold(db: &rusqlite::Connection, persona: &str, path: &str) -> Result<()> {
    db.execute(
        "DELETE FROM drawer_hold_state WHERE persona = ? AND path = ?",
        rusqlite::params![persona, path],
    )?;
    Ok(())
}

fn last_synced_sha(db: &rusqlite::Connection, persona: &str, path: &str) -> Option<String> {
    db.query_row(
        "SELECT content_sha FROM drawer_sync_state WHERE persona = ? AND path = ?",
        rusqlite::params![persona, path],
        |r| r.get(0),
    )
    .ok()
}

fn record_sync(
    db: &rusqlite::Connection,
    persona: &str,
    path: &str,
    sha: &str,
    now: SystemTime,
) -> Result<()> {
    db.execute(
        "INSERT INTO drawer_sync_state (persona, path, content_sha, synced_at)
         VALUES (?, ?, ?, ?)
         ON CONFLICT (persona, path) DO UPDATE
           SET content_sha = excluded.content_sha, synced_at = excluded.synced_at",
        rusqlite::params![persona, path, sha, js::iso(js::ms_of(now))],
    )?;
    Ok(())
}

/// `syncDrawers`: project the five markdown drawers into rows.
pub fn sync_drawers(
    store: &SqliteMemoryStore,
    persona_dir: &Path,
    persona: &str,
    force: bool,
    now: SystemTime,
) -> Result<DrawerSyncResult> {
    let mut out = DrawerSyncResult::default();
    for kind in DRAWER_KINDS {
        let rel = drawer_path(kind);
        let abs = persona_dir.join(&rel);
        if !abs.exists() {
            out.missing.push(kind);
            continue;
        }
        let text = match std::fs::read_to_string(&abs) {
            Ok(t) => t,
            Err(e) => {
                crate::log::warn(
                    "drawerSync: drawer ingest failed",
                    &[
                        ("persona", serde_json::json!(persona)),
                        ("drawer", serde_json::json!(rel)),
                        ("error", serde_json::json!(e.to_string())),
                    ],
                );
                continue;
            }
        };
        let sha = sha256(&text);
        if !force && last_synced_sha(&store.db, persona, &rel).as_deref() == Some(sha.as_str()) {
            out.unchanged.push(kind);
            continue;
        }
        match ingest_drawer_file(store, persona_dir, persona, kind, now) {
            Ok(result) => {
                record_sync(&store.db, persona, &rel, &sha, now)?;
                out.ingested.push(result);
            }
            Err(e) => {
                crate::log::warn(
                    "drawerSync: drawer ingest failed",
                    &[
                        ("persona", serde_json::json!(persona)),
                        ("drawer", serde_json::json!(rel)),
                        ("error", serde_json::json!(e.to_string())),
                    ],
                );
            }
        }
    }
    Ok(out)
}

/// `renderEntry`: one entry as a single markdown bullet.
fn fold_newline_runs() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"\s*\n\s*").unwrap())
}

pub fn render_entry(entry: &DrawerEntry) -> String {
    let one = fold_newline_runs().replace_all(&entry.content, " ");
    format!("- {}", one.trim())
}

/// `renderDrawer`: ranked rows as the briefing bullet list, or None.
pub fn render_drawer(
    store: &SqliteMemoryStore,
    persona: &str,
    kind: DrawerKind,
    limit: Option<usize>,
    now: SystemTime,
) -> Result<Option<String>> {
    let entries = store.drawer_ranked(persona, kind, limit, now)?;
    if entries.is_empty() {
        return Ok(None);
    }
    Ok(Some(
        entries
            .iter()
            .map(|r| render_entry(&r.entry))
            .collect::<Vec<_>>()
            .join("\n"),
    ))
}

#[derive(Debug, Clone, PartialEq)]
pub struct DrawerBriefingSection {
    pub kind: DrawerKind,
    pub text: String,
    /// `rows` or `file`.
    pub from: &'static str,
}

/// `drawerSection`: ranked rows if there are any, else the raw markdown file.
#[allow(clippy::too_many_arguments)]
pub fn drawer_section(
    store: &SqliteMemoryStore,
    persona_dir: &Path,
    persona: &str,
    kind: DrawerKind,
    limit: Option<usize>,
    now: SystemTime,
    query: Option<&str>,
    index_path: &Path,
) -> Option<DrawerBriefingSection> {
    let mut rows: Option<String> = None;
    let attempt = || -> Result<Option<String>> {
        if query.map(|q| !q.trim().is_empty()).unwrap_or(false) {
            let ranked = store.drawer_ranked(persona, kind, limit, now)?;
            let ordered = relevance_first(ranked, kind, query.unwrap(), index_path);
            Ok(if ordered.is_empty() {
                None
            } else {
                Some(
                    ordered
                        .iter()
                        .map(|r| render_entry(&r.entry))
                        .collect::<Vec<_>>()
                        .join("\n"),
                )
            })
        } else {
            render_drawer(store, persona, kind, limit, now)
        }
    };
    match attempt() {
        Ok(r) => rows = r,
        Err(e) => {
            crate::log::warn(
                "drawerSection: row query failed, falling back to the file",
                &[
                    ("kind", serde_json::json!(kind.as_str())),
                    ("persona", serde_json::json!(persona)),
                    ("error", serde_json::json!(e.to_string())),
                ],
            );
        }
    }
    if let Some(text) = rows {
        return Some(DrawerBriefingSection {
            kind,
            text,
            from: "rows",
        });
    }
    if let Ok(raw) = std::fs::read_to_string(persona_dir.join(drawer_path(kind))) {
        let text = raw.trim();
        if !text.is_empty() {
            return Some(DrawerBriefingSection {
                kind,
                text: text.to_string(),
                from: "file",
            });
        }
    }
    None
}

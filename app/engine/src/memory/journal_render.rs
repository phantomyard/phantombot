//! Rows → markdown, verified, then pruned (src/memory/journalRender.ts),
//! ported for R1e part 3 (#861).

use std::path::Path;
use std::time::SystemTime;

use super::api::{Journal, Result};
use super::index_write::{self, VirtualNote};
use super::journal::{day_fingerprint, render_day};
use super::journal_ingest::absorb_day;
use super::store::SqliteMemoryStore;
use crate::js;

/// Unrendered closed days past which a lagging nightly stops being noise.
pub const JOURNAL_BACKLOG_ALARM_DAYS: usize = 2;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct JournalRenderResult {
    pub rendered: Vec<String>,
    pub failed: Vec<String>,
    pub pruned: Vec<String>,
    pub backlog_days: usize,
}

/// `renderClosedDays`: render every closed day never verified, then prune
/// the days an earlier run verified. Never throws: failures are in `failed`.
pub fn render_closed_days(
    store: &SqliteMemoryStore,
    persona_dir: &Path,
    persona: &str,
    today: &str,
    now: SystemTime,
    index_path: Option<&Path>,
) -> Result<JournalRenderResult> {
    let mut out = JournalRenderResult::default();

    enum Step {
        Rendered,
        Empty,
        Unverified,
    }
    for date in store.journal_unrendered_dates(persona, today)? {
        let step = (|| -> Result<Step> {
            // Adopt anything already in the file before rendering.
            absorb_day(store, persona_dir, persona, &date)?;
            let entries = store.by_date(persona, &date)?;
            if entries.is_empty() {
                return Ok(Step::Empty);
            }
            let text = render_day(&date, &entries);
            let path = journal_day_path(persona_dir, &date);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| super::api::MemError(e.to_string()))?;
            }
            std::fs::write(&path, &text).map_err(|e| super::api::MemError(e.to_string()))?;
            // Read back: the fingerprint is evidence about the disk.
            let on_disk =
                std::fs::read_to_string(&path).map_err(|e| super::api::MemError(e.to_string()))?;
            if day_fingerprint(&on_disk) != day_fingerprint(&text) {
                return Ok(Step::Unverified);
            }
            store.journal_mark_rendered(
                persona,
                &date,
                &day_fingerprint(&text),
                entries.len() as i64,
                now,
            )?;
            drop_open_day_index(persona, &date, index_path);
            Ok(Step::Rendered)
        })();
        match step {
            Ok(Step::Rendered) => out.rendered.push(date),
            Ok(Step::Empty) => {}
            Ok(Step::Unverified) => {
                // A day whose artefact did not verify is the one case an
                // operator must see in the log: rows are kept, the file on
                // disk is not what we meant to write.
                crate::log::warn(
                    "journal: rendered day did not verify; keeping rows",
                    &[
                        ("persona", serde_json::json!(persona)),
                        ("date", serde_json::json!(date)),
                    ],
                );
                out.failed.push(date);
            }
            Err(e) => {
                crate::log::warn(
                    "journal: render failed",
                    &[
                        ("persona", serde_json::json!(persona)),
                        ("date", serde_json::json!(date)),
                        ("error", serde_json::json!(e.to_string())),
                    ],
                );
                out.failed.push(date);
            }
        }
    }

    for date in store.journal_prunable_dates(persona, today)? {
        let rec = store.journal_day_record(persona, &date)?;
        let path = journal_day_path(persona_dir, &date);
        let on_disk = if path.exists() {
            std::fs::read_to_string(&path).ok()
        } else {
            None
        };
        let matches = match (&rec, &on_disk) {
            (Some(rec), Some(disk)) => day_fingerprint(disk) == rec.fingerprint,
            _ => false,
        };
        if !matches {
            store.journal_clear_day_record(persona, &date)?;
            crate::log::warn(
                "journal: artefact no longer matches; re-rendering next run",
                &[
                    ("persona", serde_json::json!(persona)),
                    ("date", serde_json::json!(date)),
                ],
            );
            continue;
        }
        let dropped = store.journal_prune_day(persona, &date, now)?;
        out.pruned.push(date.clone());
        crate::log::info(
            "journal: pruned rows for a verified day",
            &[
                ("persona", serde_json::json!(persona)),
                ("date", serde_json::json!(date)),
                ("rows", serde_json::json!(dropped)),
            ],
        );
    }

    out.backlog_days = store.journal_unrendered_dates(persona, today)?.len();
    if out.backlog_days > JOURNAL_BACKLOG_ALARM_DAYS {
        crate::log::warn(
            "journal: unrendered days piling up",
            &[
                ("persona", serde_json::json!(persona)),
                ("backlogDays", serde_json::json!(out.backlog_days)),
                ("alarmAbove", serde_json::json!(JOURNAL_BACKLOG_ALARM_DAYS)),
            ],
        );
    }
    Ok(out)
}

/// `journalDayPath` joined onto the persona dir.
pub fn journal_day_path(persona_dir: &Path, date: &str) -> std::path::PathBuf {
    persona_dir.join("memory").join(format!("{date}.md"))
}

/// `journalDayPath` as the index path.
pub fn journal_day_index_path(date: &str) -> String {
    format!("memory/{date}.md")
}

/// `indexOpenDay`: publish the open day's rows as a virtual note. Never
/// throws — indexing is a convenience over a write that already succeeded.
pub fn index_open_day(
    store: &SqliteMemoryStore,
    persona: &str,
    date: &str,
    index_path: Option<&Path>,
) {
    let path = index_path
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| super::index_path(persona));
    let result = (|| -> Result<()> {
        let entries = store.by_date(persona, date)?;
        if entries.is_empty() {
            return Ok(());
        }
        let ix = index_write::open(&path)?;
        let note = VirtualNote {
            scope: "memory".to_string(),
            title: format!("Journal {date}"),
            body: render_day(date, &entries),
        };
        ix.upsert_virtual_note(&journal_day_index_path(date), &note, None)?;
        Ok(())
    })();
    if let Err(e) = result {
        crate::log::warn(
            "journal: index of open day failed",
            &[
                ("persona", serde_json::json!(persona)),
                ("date", serde_json::json!(date)),
                ("error", serde_json::json!(e.to_string())),
            ],
        );
    }
}

/// `dropOpenDayIndex`: remove the virtual stand-in once the real file
/// exists. Never throws.
pub fn drop_open_day_index(persona: &str, date: &str, index_path: Option<&Path>) {
    let path = index_path
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| super::index_path(persona));
    if let Ok(ix) = index_write::open(&path) {
        let _ = ix.remove_virtual_note(&journal_day_index_path(date));
    }
}

// Keeps the clock helper in use for callers that pass `now`.
pub fn now_iso(now: SystemTime) -> String {
    js::iso(js::ms_of(now))
}

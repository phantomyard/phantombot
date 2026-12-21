//! Retiring the markdown drawers (src/memory/drawerRetire.ts), ported for
//! R1e part 3 (#861). Gated on coverage + round-trip evidence; archive,
//! verify, unlink — never rm.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::api::{DrawerKind, Result};
use super::drawer_export::verify_drawer_round_trip;
use super::drawer_export::{ExportOptions, RoundTripResult};
use super::drawer_ingest::{drawer_path, ingest_drawer_file, parse_drawer};
use super::drawer_sync::{clear_drawer_hold, note_drawer_hold};
use super::drawers::{drawer_entry_id, DRAWER_KINDS};
use super::store::SqliteMemoryStore;
use crate::js;

/// `archiveDirPath` (lib/nightlyCompact.ts).
pub fn archive_dir_path(persona_dir: &Path, stamp: &str) -> PathBuf {
    persona_dir.join("memory").join("archive").join(stamp)
}

#[derive(Debug, Clone, PartialEq)]
pub struct DrawerRetirement {
    pub kind: DrawerKind,
    pub path: String,
    /// `retired` | `absent` | `held`.
    pub status: &'static str,
    pub entries: Option<usize>,
    pub archived_to: Option<String>,
    pub reason: Option<String>,
    pub first_hold: Option<bool>,
    pub held_since: Option<String>,
}

/// `track`: persist the hold/clear side and stamp `firstHold`.
fn track(
    store: &SqliteMemoryStore,
    persona: &str,
    mut r: DrawerRetirement,
    now: SystemTime,
) -> Result<DrawerRetirement> {
    if r.status != "held" {
        clear_drawer_hold(&store.db, persona, &r.path)?;
        return Ok(r);
    }
    let (first, since) = note_drawer_hold(
        &store.db,
        persona,
        &r.path,
        r.reason.as_deref().unwrap_or(""),
        now,
    )?;
    r.first_hold = Some(first);
    r.held_since = Some(since);
    Ok(r)
}

/// `retireDrawers`: retire whichever drawer files are still on disk.
pub fn retire_drawers(
    store: &SqliteMemoryStore,
    persona_dir: &Path,
    persona: &str,
    kinds: Option<&[DrawerKind]>,
    now: SystemTime,
) -> Result<Vec<DrawerRetirement>> {
    let stamp: String = js::iso(js::ms_of(now)).chars().take(10).collect();
    let mut out = Vec::new();
    let list: Vec<DrawerKind> = kinds
        .map(|k| k.to_vec())
        .unwrap_or_else(|| DRAWER_KINDS.to_vec());
    for kind in list {
        let rel = drawer_path(kind);
        let abs = persona_dir.join(&rel);
        if !abs.exists() {
            out.push(track(
                store,
                persona,
                DrawerRetirement {
                    kind,
                    path: rel,
                    status: "absent",
                    entries: None,
                    archived_to: None,
                    reason: None,
                    first_hold: None,
                    held_since: None,
                },
                now,
            )?);
            continue;
        }
        match retire_one(store, persona_dir, persona, kind, &rel, &abs, &stamp, now) {
            Ok(r) => out.push(track(store, persona, r, now)?),
            Err(e) => {
                let reason = e.to_string();
                let held = track(
                    store,
                    persona,
                    DrawerRetirement {
                        kind,
                        path: rel,
                        status: "held",
                        entries: None,
                        archived_to: None,
                        reason: Some(reason.clone()),
                        first_hold: None,
                        held_since: None,
                    },
                    now,
                )?;
                if held.first_hold == Some(false) {
                    crate::log::info(
                        "drawerRetire: still held back",
                        &[
                            ("kind", serde_json::json!(kind.as_str())),
                            ("error", serde_json::json!(reason)),
                        ],
                    );
                } else {
                    crate::log::warn(
                        "drawerRetire: held back",
                        &[
                            ("kind", serde_json::json!(kind.as_str())),
                            ("error", serde_json::json!(reason)),
                        ],
                    );
                }
                out.push(held);
            }
        }
    }
    Ok(out)
}

/// The race-safe archive destination for `base`: second pass lands `.2`.
fn archive_dest(dir: &Path, base: &str) -> PathBuf {
    let mut dest = dir.join(base);
    let mut n = 2;
    while dest.exists() && n < 1000 {
        let next = if let Some(stem) = base.strip_suffix(".md") {
            format!("{stem}.{n}.md")
        } else {
            format!("{base}.{n}")
        };
        dest = dir.join(next);
        n += 1;
    }
    dest
}

#[allow(clippy::too_many_arguments)]
fn retire_one(
    store: &SqliteMemoryStore,
    persona_dir: &Path,
    persona: &str,
    kind: DrawerKind,
    rel: &str,
    abs: &Path,
    stamp: &str,
    now: SystemTime,
) -> Result<DrawerRetirement> {
    let ingested = ingest_drawer_file(store, persona_dir, persona, kind, now)?;

    // GATE 1 — coverage, checked against the file's own text.
    let text = std::fs::read_to_string(abs).map_err(|e| super::api::MemError(e.to_string()))?;
    let row_ids: std::collections::HashSet<String> = store
        .drawer_list(persona, Some(kind))?
        .into_iter()
        .map(|e| e.id)
        .collect();
    let uncovered: Vec<String> = uncovered_file_entries(store, persona, kind, &text)?;
    if !uncovered.is_empty() {
        let n = uncovered.len();
        return Ok(DrawerRetirement {
            kind,
            path: rel.to_string(),
            status: "held",
            entries: Some(ingested.parsed),
            archived_to: None,
            reason: Some(format!(
                "{n} entr{} in {rel} are not in the table — file kept",
                if n == 1 { "y" } else { "ies" }
            )),
            first_hold: None,
            held_since: None,
        });
    }

    // GATE 2 — recoverability.
    let trip: RoundTripResult =
        verify_drawer_round_trip(store, persona, kind, &ExportOptions::default())?;
    if !trip.ok {
        return Ok(DrawerRetirement {
            kind,
            path: rel.to_string(),
            status: "held",
            entries: Some(ingested.parsed),
            archived_to: None,
            reason: Some(format!(
                "export round-trip lost {} and invented {} entries — file kept",
                trip.missing.len(),
                trip.extra.len()
            )),
            first_hold: None,
            held_since: None,
        });
    }

    let dir = archive_dir_path(persona_dir, stamp);
    std::fs::create_dir_all(&dir).map_err(|e| super::api::MemError(e.to_string()))?;
    let base = rel.replace(['\\', '/'], "__");
    let dest = archive_dest(&dir, &base);
    std::fs::copy(abs, &dest).map_err(|e| super::api::MemError(e.to_string()))?;
    let exported = format!("{}.exported", dest.display());
    std::fs::write(&exported, &trip.markdown).map_err(|e| super::api::MemError(e.to_string()))?;
    std::fs::remove_file(abs).map_err(|e| super::api::MemError(e.to_string()))?;

    crate::log::info(
        "drawerRetire: retired drawer",
        &[
            ("persona", serde_json::json!(persona)),
            ("kind", serde_json::json!(kind.as_str())),
            ("entries", serde_json::json!(row_ids.len())),
            ("archivedTo", serde_json::json!(dest.display().to_string())),
        ],
    );
    Ok(DrawerRetirement {
        kind,
        path: rel.to_string(),
        status: "retired",
        entries: Some(row_ids.len()),
        archived_to: Some(dest.display().to_string()),
        reason: None,
        first_hold: None,
        held_since: None,
    })
}

/// GATE 1 of the retirement: entry ids the file's own text parses to that
/// have no row in the table (deduped, file order). Empty = fully covered.
pub fn uncovered_file_entries(
    store: &SqliteMemoryStore,
    persona: &str,
    kind: DrawerKind,
    text: &str,
) -> Result<Vec<String>> {
    let rows: std::collections::HashSet<String> = store
        .drawer_list(persona, Some(kind))?
        .into_iter()
        .map(|e| e.id)
        .collect();
    let mut seen = std::collections::HashSet::new();
    Ok(parse_drawer(text)
        .iter()
        .map(|e| drawer_entry_id(persona, kind, &e.content))
        .filter(|id| seen.insert(id.clone()) && !rows.contains(id))
        .collect())
}

/// `describeRetirement`: human line for one retirement outcome.
pub fn describe_retirement(r: &DrawerRetirement) -> String {
    match r.status {
        "retired" => format!(
            "{}: retired ({} rows), archived to {}",
            r.path,
            r.entries.unwrap_or(0),
            r.archived_to.as_deref().unwrap_or("")
        ),
        "absent" => format!("{}: already retired", r.path),
        _ => format!("{}: HELD — {}", r.path, r.reason.as_deref().unwrap_or("")),
    }
}

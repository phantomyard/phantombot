//! Hand-edited drawer markdown back into rows (src/memory/drawerImport.ts).
//!
//! The inverse of `drawerExport.ts`. An exported entry carries
//! `<!-- id: kind:hexid -->`:
//!
//!   - UNCHANGED marked entry -> reaffirm. The content-derived id equals the
//!     marker id, so `fileEntry` reaffirms it as a no-op.
//!   - CHANGED marked entry -> supersede the row the marker names, resolved
//!     FORWARD through `supersedes` (`resolveLive`) so a second edit retires
//!     the current successor rather than an already-retired row.
//!   - NO marker -> a fresh entry, as in the plain ingest.
//!
//! Two guards on markers: the marker kind must equal the drawer kind being
//! imported, and the id must resolve to a row in this persona and kind. Either
//! failure degrades to "no marker" (`marker_rejected`) and the line still
//! files; it never blocks the entry.

use super::api::{DrawerKind, FactSource, Result};
use super::drawer_ingest::{drawer_path, parse_drawer};
use super::drawers::{DrawerEntry, FileDrawerEntry};
use super::store::{normalize_fact, SqliteMemoryStore};
use crate::js;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportOutcome {
    Inserted,
    Reaffirmed,
    Superseded,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ImportEntryResult {
    pub content: String,
    pub outcome: ImportOutcome,
    pub id: String,
    /// The marker as parsed off the line, if any: `(kind, id)`.
    pub marker: Option<(String, String)>,
    /// Set only on `outcome == Superseded` — the content the row used to hold.
    pub previous_content: Option<String>,
    /// Set only on `outcome == Superseded` — the id of the row actually
    /// retired, which differs from the marker id once a lineage is more than
    /// one generation deep.
    pub superseded_id: Option<String>,
    /// A marker that could not be honoured; the line still filed normally.
    pub marker_rejected: Option<MarkerRejection>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkerRejection {
    Mismatch,
    Unknown,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ImportResult {
    pub kind: DrawerKind,
    pub path: String,
    pub parsed: usize,
    pub inserted: usize,
    pub reaffirmed: usize,
    pub superseded: usize,
    pub rejected: usize,
    pub entries: Vec<ImportEntryResult>,
}

#[derive(Debug, Clone, Default)]
pub struct ImportOptions {
    /// Milliseconds since the epoch; defaults to now.
    pub now_ms: Option<f64>,
}

/// `entryDate`: a `## <date>` section's midnight UTC, never in the future.
fn entry_date_ms(date: Option<&str>, now_ms: f64) -> f64 {
    let Some(date) = date else { return now_ms };
    let Some(parsed) = js::parse_iso(&format!("{date}T00:00:00Z")) else {
        return now_ms;
    };
    if parsed > now_ms {
        now_ms
    } else {
        parsed
    }
}

/// `importDrawerMarkdown`: import one drawer's markdown back into rows.
pub fn import_drawer_markdown(
    store: &SqliteMemoryStore,
    persona: &str,
    kind: DrawerKind,
    text: &str,
    opts: &ImportOptions,
) -> Result<ImportResult> {
    let now_ms = opts.now_ms.unwrap_or_else(js::now_ms);
    let parsed = parse_drawer(text);
    let path = drawer_path(kind);
    let mut result = ImportResult {
        kind,
        path: path.clone(),
        parsed: parsed.len(),
        inserted: 0,
        reaffirmed: 0,
        superseded: 0,
        rejected: 0,
        entries: Vec::new(),
    };

    for entry in &parsed {
        let marker = entry.id_marker.clone();
        let mut supersedes: Option<String> = None;
        let mut previous_content: Option<String> = None;
        let mut superseded_id: Option<String> = None;
        let mut marker_rejected: Option<MarkerRejection> = None;

        if let Some((mk, mid)) = &marker {
            if mk != kind.as_str() {
                // Guard 1 — cross-kind marker: degrade to no marker.
                result.rejected += 1;
                marker_rejected = Some(MarkerRejection::Mismatch);
            } else {
                let named = store.drawer_get(mid)?;
                match named {
                    None => {
                        result.rejected += 1;
                        marker_rejected = Some(MarkerRejection::Unknown);
                    }
                    Some(ref n) if n.persona != persona || n.kind != kind => {
                        // Guard 2 — ids are not scoped by persona/kind.
                        result.rejected += 1;
                        marker_rejected = Some(MarkerRejection::Unknown);
                    }
                    Some(n) => {
                        if normalize_fact(&n.content) != normalize_fact(&entry.content) {
                            // Edited: resolve the marker FORWARD to whatever
                            // stands in that row's place today.
                            let live: DrawerEntry =
                                store.drawer_resolve_live(persona, kind, mid)?.unwrap_or(n);
                            if normalize_fact(&live.content) != normalize_fact(&entry.content) {
                                supersedes = Some(live.id.clone());
                                previous_content = Some(live.content.clone());
                                superseded_id = Some(live.id.clone());
                            }
                            // else: the lineage already holds this exact
                            // content — a plain reaffirm, not a self-supersede.
                        }
                    }
                }
            }
        }

        let asserted_at_ms = entry_date_ms(entry.date.as_deref(), now_ms);
        let outcome = store.drawer_file_entry(&FileDrawerEntry {
            persona: persona.to_string(),
            kind: Some(kind),
            content: entry.content.clone(),
            weight: None,
            supersedes: supersedes.clone(),
            source: Some(FactSource::SelfObserved),
            origin: Some(path.clone()),
            asserted_at_ms: Some(asserted_at_ms),
        })?;

        if supersedes.is_some() {
            result.superseded += 1;
            result.entries.push(ImportEntryResult {
                content: entry.content.clone(),
                outcome: ImportOutcome::Superseded,
                id: outcome.entry.id,
                marker,
                previous_content,
                superseded_id,
                marker_rejected: None,
            });
        } else if outcome.inserted {
            result.inserted += 1;
            result.entries.push(ImportEntryResult {
                content: entry.content.clone(),
                outcome: ImportOutcome::Inserted,
                id: outcome.entry.id,
                marker,
                previous_content: None,
                superseded_id: None,
                marker_rejected,
            });
        } else {
            result.reaffirmed += 1;
            result.entries.push(ImportEntryResult {
                content: entry.content.clone(),
                outcome: ImportOutcome::Reaffirmed,
                id: outcome.entry.id,
                marker,
                previous_content: None,
                superseded_id: None,
                marker_rejected,
            });
        }
    }

    Ok(result)
}

/// `describeImport`: `decisions: 1 parsed, 1 new, 0 reaffirmed`.
pub fn describe_import(r: &ImportResult) -> String {
    let mut parts = vec![
        format!("{} new", r.inserted),
        format!("{} reaffirmed", r.reaffirmed),
    ];
    if r.superseded > 0 {
        parts.push(format!("{} superseded", r.superseded));
    }
    if r.rejected > 0 {
        parts.push(format!("{} rejected marker(s)", r.rejected));
    }
    format!(
        "{}: {} parsed, {}",
        r.kind.as_str(),
        r.parsed,
        parts.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::drawer_export::{format_id_marker, ExportOptions};
    use crate::memory::drawer_ingest::parse_drawer;
    use crate::memory::drawers::drawer_entry_id;
    use crate::memory::store::open;

    fn now_ms() -> f64 {
        js::parse_iso("2026-12-22T12:00:00Z").unwrap()
    }

    fn store() -> (tempfile::TempDir, SqliteMemoryStore) {
        let dir = tempfile::tempdir().unwrap();
        let st = open(&dir.path().join("memory.sqlite")).unwrap();
        (dir, st)
    }

    fn opts() -> ImportOptions {
        ImportOptions {
            now_ms: Some(now_ms()),
        }
    }

    fn marked(kind: DrawerKind, content: &str, id: &str) -> String {
        format!("- {content}\n{}\n", format_id_marker(kind, id))
    }

    fn doc(entries: &[String]) -> String {
        format!(
            "# Norms\n\n> Generated from drawer_entries by `phantombot memory drawers --export`.\n\n## 2026-12-20\n\n{}",
            entries.join("\n")
        )
    }

    #[test]
    fn unmarked_entries_insert_then_reaffirm() {
        let (_d, st) = store();
        let text = doc(&["- First rule".into(), "- Second rule".into()]);
        let r = import_drawer_markdown(&st, "omar", DrawerKind::Norms, &text, &opts()).unwrap();
        assert_eq!(r.parsed, 2);
        assert_eq!(
            (r.inserted, r.reaffirmed, r.superseded, r.rejected),
            (2, 0, 0, 0)
        );
        assert_eq!(describe_import(&r), "norms: 2 parsed, 2 new, 0 reaffirmed");
        // Section date drives asserted_at (midnight UTC), not now.
        assert_eq!(
            st.drawer_get(&r.entries[0].id)
                .unwrap()
                .unwrap()
                .asserted_at,
            "2026-12-20T00:00:00.000Z"
        );

        let again = import_drawer_markdown(&st, "omar", DrawerKind::Norms, &text, &opts()).unwrap();
        assert_eq!((again.inserted, again.reaffirmed), (0, 2));
        assert_eq!(again.entries[0].outcome, ImportOutcome::Reaffirmed);
        assert_eq!(again.entries[0].id, r.entries[0].id);
    }

    #[test]
    fn unchanged_marked_entry_reaffirms_without_superseding() {
        let (_d, st) = store();
        let id = drawer_entry_id("omar", DrawerKind::Norms, "Rule A");
        let text = doc(&[marked(DrawerKind::Norms, "Rule A", &id)]);
        let r = import_drawer_markdown(&st, "omar", DrawerKind::Norms, &text, &opts()).unwrap();
        assert_eq!(r.entries[0].outcome, ImportOutcome::Inserted);
        assert_eq!(r.entries[0].id, id);

        let again = import_drawer_markdown(&st, "omar", DrawerKind::Norms, &text, &opts()).unwrap();
        assert_eq!(r.inserted, 1);
        assert_eq!(again.inserted, 0);
        assert_eq!(again.reaffirmed, 1);
        assert_eq!(again.superseded, 0);
        assert_eq!(again.entries[0].outcome, ImportOutcome::Reaffirmed);
        assert_eq!(again.entries[0].superseded_id, None);
    }

    #[test]
    fn edited_marked_entry_supersedes_the_named_row() {
        let (_d, st) = store();
        let id = drawer_entry_id("omar", DrawerKind::Norms, "Rule A");
        let first = doc(&[marked(DrawerKind::Norms, "Rule A", &id)]);
        import_drawer_markdown(&st, "omar", DrawerKind::Norms, &first, &opts()).unwrap();

        let edited = doc(&[marked(DrawerKind::Norms, "Rule A, amended", &id)]);
        let r = import_drawer_markdown(&st, "omar", DrawerKind::Norms, &edited, &opts()).unwrap();
        assert_eq!(r.superseded, 1);
        assert_eq!(r.inserted, 0);
        let e = &r.entries[0];
        assert_eq!(e.outcome, ImportOutcome::Superseded);
        assert_eq!(e.superseded_id.as_deref(), Some(id.as_str()));
        assert_eq!(e.previous_content.as_deref(), Some("Rule A"));
        assert_eq!(e.marker.as_ref().unwrap().1, id);
        // The new row records its lineage; the old row is retired.
        let new_row = st.drawer_get(&e.id).unwrap().unwrap();
        assert_eq!(new_row.supersedes.as_deref(), Some(id.as_str()));
        assert_eq!(
            st.drawer_get(&id).unwrap().unwrap().status.as_str(),
            "superseded"
        );
    }

    #[test]
    fn second_edit_walks_the_lineage_forward() {
        let (_d, st) = store();
        let id1 = drawer_entry_id("omar", DrawerKind::Norms, "Rule A");
        let first = doc(&[marked(DrawerKind::Norms, "Rule A", &id1)]);
        import_drawer_markdown(&st, "omar", DrawerKind::Norms, &first, &opts()).unwrap();
        let edit1 = doc(&[marked(DrawerKind::Norms, "Rule B", &id1)]);
        let r1 = import_drawer_markdown(&st, "omar", DrawerKind::Norms, &edit1, &opts()).unwrap();
        let id2 = r1.entries[0].id.clone();

        // The export still carries the ORIGINAL marker (the file as last seen).
        let edit2 = doc(&[marked(DrawerKind::Norms, "Rule C", &id1)]);
        let r2 = import_drawer_markdown(&st, "omar", DrawerKind::Norms, &edit2, &opts()).unwrap();
        let e = &r2.entries[0];
        assert_eq!(e.outcome, ImportOutcome::Superseded);
        assert_eq!(e.superseded_id.as_deref(), Some(id2.as_str()));
        assert_eq!(e.previous_content.as_deref(), Some("Rule B"));
        assert_eq!(e.marker.as_ref().unwrap().1, id1);
        assert_eq!(
            st.drawer_get(&id2).unwrap().unwrap().status.as_str(),
            "superseded"
        );

        // Re-importing the same edited file is a reaffirm, not a self-supersede.
        let r3 = import_drawer_markdown(&st, "omar", DrawerKind::Norms, &edit2, &opts()).unwrap();
        assert_eq!(r3.superseded, 0);
        assert_eq!(r3.reaffirmed, 1);
    }

    #[test]
    fn whole_export_round_trip_reaffirms_unchanged_entries() {
        let (_d, st) = store();
        let id = drawer_entry_id("omar", DrawerKind::Norms, "Rule A");
        st.drawer_file_entry(&FileDrawerEntry {
            persona: "omar".into(),
            kind: Some(DrawerKind::Norms),
            content: "Rule A".into(),
            asserted_at_ms: Some(js::parse_iso("2026-12-20T00:00:00Z").unwrap()),
            ..Default::default()
        })
        .unwrap();
        let exported = crate::memory::drawer_export::export_drawer_markdown(
            &st,
            "omar",
            DrawerKind::Norms,
            &ExportOptions {
                with_id: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(exported.contains(&format_id_marker(DrawerKind::Norms, &id)));
        let parsed = parse_drawer(&exported);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].id_marker.as_ref().unwrap().1, id);
        let r = import_drawer_markdown(&st, "omar", DrawerKind::Norms, &exported, &opts()).unwrap();
        assert_eq!((r.inserted, r.reaffirmed, r.superseded), (0, 1, 0));
    }

    #[test]
    fn reimporting_an_unedited_stale_export_changes_nothing() {
        let (_d, st) = store();
        let id = drawer_entry_id("omar", DrawerKind::Norms, "version a");
        let md = doc(&[marked(DrawerKind::Norms, "version a", &id)]);
        import_drawer_markdown(&st, "omar", DrawerKind::Norms, &md, &opts()).unwrap();
        let edited = doc(&[marked(DrawerKind::Norms, "version b", &id)]);
        import_drawer_markdown(&st, "omar", DrawerKind::Norms, &edited, &opts()).unwrap();

        // The line still matches the row its marker names, so this is a plain
        // reaffirm — the forward walk must not compare it against `b`.
        let stale = import_drawer_markdown(&st, "omar", DrawerKind::Norms, &md, &opts()).unwrap();
        assert_eq!(stale.superseded, 0);
        let active: Vec<String> = st
            .drawer_list("omar", Some(DrawerKind::Norms))
            .unwrap()
            .into_iter()
            .filter(|e| e.status.as_str() == "active")
            .map(|e| e.content)
            .collect();
        assert_eq!(active, vec!["version b".to_string()]);
    }

    #[test]
    fn marker_for_another_kind_is_rejected_and_filed_anyway() {
        let (_d, st) = store();
        let id = drawer_entry_id("omar", DrawerKind::Decisions, "Ship it");
        let text = doc(&[marked(DrawerKind::Decisions, "Ship it", &id)]);
        let r = import_drawer_markdown(&st, "omar", DrawerKind::Norms, &text, &opts()).unwrap();
        assert_eq!(r.rejected, 1);
        assert_eq!(r.inserted, 1);
        assert_eq!(
            r.entries[0].marker_rejected,
            Some(MarkerRejection::Mismatch)
        );
        assert_eq!(r.entries[0].outcome, ImportOutcome::Inserted);
        assert_eq!(
            describe_import(&r),
            "norms: 1 parsed, 1 new, 0 reaffirmed, 1 rejected marker(s)"
        );
    }

    #[test]
    fn unknown_marker_id_is_rejected_and_filed_anyway() {
        let (_d, st) = store();
        let text = doc(&[marked(DrawerKind::Norms, "Rule A", "0123456789abcdef")]);
        let r = import_drawer_markdown(&st, "omar", DrawerKind::Norms, &text, &opts()).unwrap();
        assert_eq!(r.rejected, 1);
        assert_eq!(r.inserted, 1);
        assert_eq!(r.entries[0].marker_rejected, Some(MarkerRejection::Unknown));
    }

    #[test]
    fn marker_naming_another_personas_row_is_unknown_here() {
        let (_d, st) = store();
        let id = drawer_entry_id("omar", DrawerKind::Norms, "Rule A");
        st.drawer_file_entry(&FileDrawerEntry {
            persona: "omar".into(),
            kind: Some(DrawerKind::Norms),
            content: "Rule A".into(),
            ..Default::default()
        })
        .unwrap();
        let text = doc(&[marked(DrawerKind::Norms, "Rule A, edited", &id)]);
        let r = import_drawer_markdown(&st, "lena", DrawerKind::Norms, &text, &opts()).unwrap();
        assert_eq!(r.rejected, 1);
        assert_eq!(r.superseded, 0);
        assert_eq!(r.entries[0].marker_rejected, Some(MarkerRejection::Unknown));
        // Omar's row is untouched.
        assert_eq!(
            st.drawer_get(&id).unwrap().unwrap().status.as_str(),
            "active"
        );
    }

    #[test]
    fn missing_date_section_defaults_to_now_and_future_date_clamps() {
        let (_d, st) = store();
        let text = "# Norms\n\n- No date\n\n## 2027-01-01\n\n- Future\n";
        let r = import_drawer_markdown(&st, "omar", DrawerKind::Norms, text, &opts()).unwrap();
        let want = js::iso(now_ms());
        for e in &r.entries {
            assert_eq!(st.drawer_get(&e.id).unwrap().unwrap().asserted_at, want);
        }
    }
}

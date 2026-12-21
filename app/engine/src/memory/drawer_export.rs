//! Rows → markdown and the lossless round-trip proof
//! (src/memory/drawerExport.ts), ported for R1e part 3 (#861).

use std::collections::{BTreeMap, HashSet};

use super::api::{DrawerKind, Result};
use super::drawer_ingest::{drawer_path, parse_drawer};
use super::drawers::{drawer_entry_id, DrawerEntry};
use super::store::SqliteMemoryStore;

const TITLES: [(DrawerKind, &str); 5] = [
    (DrawerKind::People, "People"),
    (DrawerKind::Decisions, "Decisions"),
    (DrawerKind::Lessons, "Lessons"),
    (DrawerKind::Commitments, "Commitments"),
    (DrawerKind::Norms, "Norms"),
];

fn title(kind: DrawerKind) -> &'static str {
    TITLES
        .into_iter()
        .find(|(k, _)| *k == kind)
        .map(|(_, t)| t)
        .unwrap_or("")
}

#[derive(Debug, Clone, Default)]
pub struct ExportOptions {
    /// Include entries in these statuses only (by `status` string).
    pub statuses: Option<Vec<String>>,
    pub with_id: bool,
}

impl ExportOptions {
    fn includes(&self, e: &DrawerEntry) -> bool {
        match &self.statuses {
            None => true,
            Some(s) => s.iter().any(|x| x == e.status.as_str()),
        }
    }
}

/// `formatIdMarker`.
pub fn format_id_marker(kind: DrawerKind, id: &str) -> String {
    format!("<!-- id: {}:{} -->", kind.as_str(), id)
}

/// `renderEntryMarkdown`: one entry as markdown that parses back as one.
pub fn render_entry_markdown(entry: &DrawerEntry, with_id: bool) -> String {
    let lines: Vec<&str> = entry.content.split('\n').map(|l| l.trim_end()).collect();
    let marker = if with_id {
        format!("\n{}", format_id_marker(entry.kind, &entry.id))
    } else {
        String::new()
    };
    if lines.len() == 1 {
        return format!("- {}{}", lines[0], marker);
    }
    // `head.replace(/^#+\s*/, "")`: strip a leading hash run and the
    // whitespace after it, and nothing else.
    let hashes = lines[0].len() - lines[0].trim_start_matches('#').len();
    let head = if hashes > 0 {
        lines[0][hashes..].trim_start()
    } else {
        lines[0]
    };
    let mut out = vec![format!("### {head}")];
    for l in &lines[1..] {
        if l.trim().is_empty() {
            out.push(String::new());
        } else {
            out.push(format!("  {}", l.trim_start()));
        }
    }
    format!("{}{}", out.join("\n"), marker)
}

/// `exportDrawerMarkdown`: one drawer's rows as markdown, grouped by date.
pub fn export_drawer_markdown(
    store: &SqliteMemoryStore,
    persona: &str,
    kind: DrawerKind,
    opts: &ExportOptions,
) -> Result<String> {
    let entries: Vec<DrawerEntry> = store
        .drawer_list(persona, Some(kind))?
        .into_iter()
        .filter(|e| opts.includes(e))
        .collect();
    let mut by_date: BTreeMap<String, Vec<DrawerEntry>> = BTreeMap::new();
    for e in entries {
        let key: String = e.asserted_at.chars().take(10).collect();
        by_date.entry(key).or_default().push(e);
    }
    let mut out: Vec<String> = vec![
        format!("# {}", title(kind)),
        String::new(),
        "> Generated from drawer_entries by `phantombot memory drawers --export`.".to_string(),
        "> The database is the source of truth; this file is an artefact.".to_string(),
        String::new(),
    ];
    for (date, entries) in &by_date {
        out.push(format!("## {date}"));
        out.push(String::new());
        for entry in entries {
            out.push(render_entry_markdown(entry, opts.with_id));
            out.push(String::new());
        }
    }
    let joined = out.join("\n");
    Ok(format!("{}\n", joined.trim_end()))
}

#[derive(Debug, Clone, PartialEq)]
pub struct RoundTripResult {
    pub kind: DrawerKind,
    pub rows: usize,
    pub parsed: usize,
    pub missing: Vec<String>,
    pub extra: Vec<String>,
    pub ok: bool,
    pub markdown: String,
}

/// `verifyDrawerRoundTrip`: rows → markdown → parse → ids, compared.
pub fn verify_drawer_round_trip(
    store: &SqliteMemoryStore,
    persona: &str,
    kind: DrawerKind,
    opts: &ExportOptions,
) -> Result<RoundTripResult> {
    let markdown = export_drawer_markdown(store, persona, kind, opts)?;
    let rows: Vec<DrawerEntry> = store
        .drawer_list(persona, Some(kind))?
        .into_iter()
        .filter(|e| opts.includes(e))
        .collect();
    let row_ids: HashSet<String> = rows.iter().map(|e| e.id.clone()).collect();
    let parsed_ids: HashSet<String> = parse_drawer(&markdown)
        .into_iter()
        .map(|e| drawer_entry_id(persona, kind, &e.content))
        .collect();
    // `[...rowIds].filter(...)` and `[...parsedIds].filter(...)` — a HashSet's
    // order is not insertion order; keep the row order for `missing` and the
    // parse order for `extra` as TypeScript does.
    let missing: Vec<String> = rows
        .iter()
        .map(|e| e.id.clone())
        .filter(|id| !parsed_ids.contains(id))
        .collect();
    let extra: Vec<String> = parse_drawer(&markdown)
        .into_iter()
        .map(|e| drawer_entry_id(persona, kind, &e.content))
        .filter(|id| !row_ids.contains(id))
        .collect();
    let ok = missing.is_empty() && extra.is_empty();
    Ok(RoundTripResult {
        kind,
        rows: rows.len(),
        parsed: parsed_ids.len(),
        missing,
        extra,
        ok,
        markdown,
    })
}

/// `verifyAllDrawers`.
pub fn verify_all_drawers(
    store: &SqliteMemoryStore,
    persona: &str,
    opts: &ExportOptions,
) -> Result<Vec<RoundTripResult>> {
    let mut out = Vec::new();
    for kind in super::drawers::DRAWER_KINDS {
        out.push(verify_drawer_round_trip(store, persona, kind, opts)?);
    }
    Ok(out)
}

/// `describeRoundTrip`.
pub fn describe_round_trip(r: &RoundTripResult) -> String {
    let file = drawer_path(r.kind);
    let file = file.rsplit('/').next().unwrap_or(&file);
    if r.ok {
        format!("{file}: {} rows → {} parsed, lossless", r.rows, r.parsed)
    } else {
        format!(
            "{file}: {} rows → {} parsed, {} missing, {} unexpected",
            r.rows,
            r.parsed,
            r.missing.len(),
            r.extra.len()
        )
    }
}

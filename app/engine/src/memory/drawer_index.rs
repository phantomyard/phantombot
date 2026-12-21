//! Drawer rows in the search index (src/memory/drawerIndex.ts), ported for
//! R1e part 3 (#861). Each ACTIVE entry is a virtual note under
//! `drawers/<kind>/<id>.md`, scope `memory`, embedded by the embed job.

use std::sync::OnceLock;

use regex::Regex;

use super::api::{DrawerKind, Result};
use super::drawers::DrawerEntry;
use super::index_write::{IndexWriter, Synced, VirtualNote};
use super::store::SqliteMemoryStore;
use crate::js;

pub const DRAWER_INDEX_PREFIX: &str = "drawers/";

/// `drawerIndexPath`.
pub fn drawer_index_path(kind: DrawerKind, id: &str) -> String {
    format!("{DRAWER_INDEX_PREFIX}{}/{id}.md", kind.as_str())
}

fn body_for(entry: &DrawerEntry) -> String {
    format!(
        "{} [{}]\n\n{}\n",
        entry.kind.as_str(),
        entry.id,
        entry.content.trim()
    )
}

fn ws_run() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"\s+").unwrap())
}

/// `syncDrawerIndex`: converge the index's drawer notes on the active rows.
pub fn sync_drawer_index(
    ix: &IndexWriter,
    store: &SqliteMemoryStore,
    persona: &str,
) -> Result<Synced> {
    let entries = store.drawer_list(persona, None)?;
    let mut desired: Vec<(String, VirtualNote)> = Vec::new();
    for entry in entries {
        if entry.status != super::drawers::DrawerStatus::Active {
            continue;
        }
        let title_body = title_prefix(ws_run().replace_all(&entry.content, " ").trim(), 80);
        desired.push((
            drawer_index_path(entry.kind, &entry.id),
            VirtualNote {
                scope: "memory".to_string(),
                title: format!("{}: {}", entry.kind.as_str(), title_body),
                body: body_for(&entry),
            },
        ));
    }
    ix.sync_virtual_notes_under(DRAWER_INDEX_PREFIX, &desired)
}

/// `s.slice(0, n)` for a title: UTF-16 units, as JavaScript. A cut through a
/// surrogate pair leaves a lone high surrogate, which Bun's SQLite stores as
/// its 3 WTF-8 bytes and reads back as three U+FFFD; writing the same three
/// replacement characters gives the same stored title either engine writes.
fn title_prefix(s: &str, n: usize) -> String {
    let mut out = String::new();
    let mut units = 0;
    for c in s.chars() {
        let w = c.len_utf16();
        if units + w > n {
            if units < n {
                out.push_str("\u{FFFD}\u{FFFD}\u{FFFD}");
            }
            break;
        }
        units += w;
        out.push(c);
    }
    out
}

/// `readDrawerPath`: resolve `drawers/<kind>/<id>.md` back to its row.
pub fn read_drawer_path(
    store: &SqliteMemoryStore,
    persona: &str,
    path: &str,
) -> Result<Option<DrawerEntry>> {
    static R: OnceLock<Regex> = OnceLock::new();
    let re = R.get_or_init(|| Regex::new(r"^drawers/([a-z]+)/([^/]+)\.md$").unwrap());
    let norm = path.replace('\\', "/");
    let Some(c) = re.captures(&norm) else {
        return Ok(None);
    };
    let kind = c[1].to_string();
    let id = c[2].to_string();
    match store.drawer_get(&id)? {
        Some(e) if e.persona == persona && e.kind.as_str() == kind => Ok(Some(e)),
        _ => Ok(None),
    }
}

/// `renderDrawerEntry`: what `memory get drawers/<kind>/<id>.md` prints.
pub fn render_drawer_entry(entry: &DrawerEntry) -> String {
    format!(
        "{}\n\nstatus: {}\n",
        body_for(entry).trim_end(),
        entry.status.as_str()
    )
}

// Used by callers that stamp a time; keeps js linked for tests.
pub fn now_iso() -> String {
    js::iso(js::now_ms())
}

#[cfg(test)]
mod tests {
    use super::title_prefix;

    #[test]
    fn title_prefix_slices_in_utf16_units() {
        assert_eq!(title_prefix("abcdef", 3), "abc");
        assert_eq!(title_prefix("ab😀c", 4), "ab😀");
        assert_eq!(title_prefix("ab😀c", 3), "ab\u{FFFD}\u{FFFD}\u{FFFD}");
        assert_eq!(title_prefix(&"a".repeat(79), 80), "a".repeat(79));
    }
}

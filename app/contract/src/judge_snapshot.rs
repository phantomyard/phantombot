use regex::Regex;
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use std::{path::Path, sync::LazyLock};

static ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b[0-9a-f]{16}\b").unwrap());
static FILED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"filed decision [0-9a-f]{16}").unwrap());
static STAMP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\d{4}-\d{2}-\d{2} \d{2}:\d{2}Z").unwrap());
static TIME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z").unwrap());

pub fn normalize_output(text: &str) -> String {
    FILED.replace_all(text, "filed decision <ID>").into_owned()
}

fn normalize(value: &str) -> String {
    let value = STAMP.replace_all(value, "<STAMP>");
    let value = TIME.replace_all(&value, "<TIME>");
    ID.replace_all(&value, "<ID>").into_owned()
}

#[derive(Serialize)]
struct Ruling {
    id: String,
    persona: String,
    kind: String,
    content: String,
    status: String,
    supersedes: Option<&'static str>,
    source: String,
    origin: String,
    asserted_at: String,
    last_reaffirmed_at: String,
}

fn drawers(db: &Connection) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let mut statement = db.prepare(
        "SELECT id, persona, kind, content, status, supersedes, source, origin, asserted_at, last_reaffirmed_at FROM drawer_entries",
    )?;
    let rows = statement.query_map([], |row| {
        Ok(Ruling {
            id: normalize(&row.get::<_, String>(0)?),
            persona: row.get(1)?,
            kind: row.get(2)?,
            content: normalize(&row.get::<_, String>(3)?),
            status: row.get(4)?,
            supersedes: row.get::<_, Option<String>>(5)?.map(|_| "<ID>"),
            source: row.get(6)?,
            origin: row.get(7)?,
            asserted_at: normalize(&row.get::<_, String>(8)?),
            last_reaffirmed_at: normalize(&row.get::<_, String>(9)?),
        })
    })?;
    let mut lines = Vec::new();
    for row in rows {
        lines.push(format!("drawer {}", serde_json::to_string(&row?)?));
    }
    // Sort after normalizing because timestamps in the ruling text can change order.
    lines.sort();
    Ok(lines)
}

fn read_snapshot(home: &Path) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let data = home.join("data/phantombot");
    let memory = data.join("memory.sqlite");
    if !memory.try_exists()? {
        return Ok(vec!["(no memory.sqlite)".into()]);
    }
    let db = Connection::open_with_flags(memory, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let version = db.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))?;
    let mut output = vec![format!("user_version={version}")];
    output.extend(drawers(&db)?);

    let index = data.join("memory-index");
    let names = crate::memory_snapshot::index_names(&index)?;
    if names.is_empty() {
        output.push("index: (none)".into());
    } else {
        output.push(format!("index: {}", names.join(", ")));
    }
    let path = index.join("phantom.sqlite");
    if path.try_exists()? {
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        for (path, virtual_file) in crate::memory_snapshot::index_files(&db)? {
            let suffix = if virtual_file { " (virtual)" } else { "" };
            output.push(format!("  file {}{suffix}", normalize(&path)));
        }
    }
    Ok(output)
}

pub fn snapshot(home: &Path) -> Result<Vec<String>, String> {
    read_snapshot(home).map_err(|error| format!("judge snapshot: {error}"))
}

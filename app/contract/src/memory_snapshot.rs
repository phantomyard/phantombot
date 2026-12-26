use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use std::{fs, io, path::Path};

pub fn index_names(index: &Path) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    match fs::read_dir(index) {
        Ok(entries) => {
            for entry in entries {
                let name = entry?.file_name().to_string_lossy().into_owned();
                if name.ends_with(".sqlite") {
                    names.push(name);
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    names.sort();
    Ok(names)
}

pub fn index_files(db: &Connection) -> rusqlite::Result<Vec<(String, bool)>> {
    let mut statement = db.prepare("SELECT path, virtual FROM files ORDER BY path")?;
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    rows.collect()
}

fn read_snapshot(home: &Path) -> Result<Value, Box<dyn std::error::Error>> {
    let data = home.join("data/phantombot");
    let index = data.join("memory-index");
    let mut output = Vec::new();
    for name in index_names(&index)? {
        let db = Connection::open_with_flags(index.join(&name), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let version: i64 = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        output.push(format!("{name} user_version={version}"));
        for (path, virtual_file) in index_files(&db)? {
            let suffix = if virtual_file { " (virtual)" } else { "" };
            output.push(format!("  {path}{suffix}"));
        }
        let links: i64 = db.query_row(
            "SELECT count(*) FROM note_links WHERE target_path IS NOT NULL",
            [],
            |row| row.get(0),
        )?;
        output.push(format!("  resolved links: {links}"));
    }
    let db = if data.join("memory.sqlite").try_exists()? {
        vec!["memory.sqlite"]
    } else {
        Vec::new()
    };
    Ok(json!({ "index": output, "db": db }))
}

pub fn snapshot(home: &Path) -> Result<Value, String> {
    read_snapshot(home).map_err(|error| format!("memory snapshot: {error}"))
}

/// The `memory-writes` suite's file snapshot (tests/contract/
/// memory-writes.cases.ts): the journal and capture_log rows, the open-day
/// index files, the daily fallback files, and the backup / restore points.
/// Dates and ISO timestamps fold out exactly as the TypeScript suite does.
pub fn writes_snapshot(home: &Path) -> Result<Value, String> {
    let memory = writes_db_snapshot(home).map_err(|error| format!("memory snapshot: {error}"))?;
    let index = writes_index_snapshot(home).map_err(|error| format!("memory index: {error}"))?;
    let daily = writes_daily_snapshot(home);
    let backups = writes_backup_snapshot(home);
    Ok(json!({"memory": memory, "index": index, "daily": daily, "backups": backups}))
}

fn fold_times(value: &str) -> String {
    use regex::Regex;
    use std::sync::LazyLock;
    static ISO: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z").unwrap());
    static DATE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d{4}-\d{2}-\d{2}").unwrap());
    static STAMP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d{8}T\d{6}Z").unwrap());
    let text = ISO.replace_all(value, "<TIME>");
    let text = DATE.replace_all(&text, "<DATE>");
    STAMP.replace_all(&text, "<STAMP>").into_owned()
}

/// JSON.stringify of one journal/capture_log row: the keys in the order the
/// TypeScript suite writes them, values raw or null.
fn json_row(fields: &[(&str, Option<String>)]) -> String {
    let mut out = String::from("{");
    for (i, (key, value)) in fields.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&serde_json::to_string(key).unwrap());
        out.push(':');
        match value {
            Some(text) => out.push_str(&serde_json::to_string(text).unwrap()),
            None => out.push_str("null"),
        }
    }
    out.push('}');
    out
}

fn writes_db_snapshot(home: &Path) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let path = home.join("data/phantombot/memory.sqlite");
    if !path.exists() {
        return Ok(vec!["(no memory.sqlite)".to_string()]);
    }
    let Ok(db) = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return Ok(vec!["(no memory.sqlite)".to_string()]);
    };
    let mut out = Vec::new();
    let version: i64 = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    out.push(format!("user_version={version}"));
    let mut statement = db.prepare(
        "SELECT persona, date, content, content_norm, tags, source, conversation, created_at \
         FROM journal_entries ORDER BY persona, date, created_at, id",
    )?;
    let rows = statement.query_map([], |row| {
        Ok([
            row.get::<_, Option<String>>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, Option<String>>(5)?,
            row.get::<_, Option<String>>(6)?,
            row.get::<_, Option<String>>(7)?,
        ])
    })?;
    for row in rows {
        let [persona, date, content, content_norm, tags, source, conversation, created_at] = row?;
        out.push(format!(
            "journal {}",
            json_row(&[
                ("persona", persona),
                ("date", date.map(|v| fold_times(&v))),
                ("content", content),
                ("content_norm", content_norm),
                ("tags", tags),
                ("source", source),
                ("conversation", conversation),
                ("created_at", created_at.map(|v| fold_times(&v))),
            ])
        ));
    }
    let mut statement =
        db.prepare("SELECT persona, conversation, tags, created_at FROM capture_log ORDER BY id")?;
    let rows = statement.query_map([], |row| {
        Ok([
            row.get::<_, Option<String>>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, Option<String>>(3)?,
        ])
    })?;
    for row in rows {
        let [persona, conversation, tags, created_at] = row?;
        out.push(format!(
            "capture_log {}",
            json_row(&[
                ("persona", persona),
                ("conversation", conversation),
                ("tags", tags),
                ("created_at", created_at.map(|v| fold_times(&v))),
            ])
        ));
    }
    Ok(out)
}

fn writes_index_snapshot(home: &Path) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let dir = home.join("data/phantombot/memory-index");
    let names = index_names(&dir)?;
    let listed = if names.is_empty() {
        "(none)".to_string()
    } else {
        names.join(", ")
    };
    let mut out = vec![format!("sqlite: {listed}")];
    for name in names {
        let db = Connection::open_with_flags(dir.join(&name), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let version: i64 = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        out.push(format!("{name} user_version={version}"));
        for (path, virtual_file) in index_files(&db)? {
            let suffix = if virtual_file { " (virtual)" } else { "" };
            out.push(format!("  {}{suffix}", fold_times(&path)));
        }
    }
    Ok(out)
}

fn dir_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = match fs::read_dir(dir) {
        Ok(entries) => entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect(),
        Err(_) => Vec::new(),
    };
    names.sort();
    names
}

fn writes_daily_snapshot(home: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for persona in ["phantom", "kai"] {
        let dir = home
            .join("data/phantombot/personas")
            .join(persona)
            .join("memory");
        for name in dir_names(&dir) {
            out.push(format!("{persona}/{}", fold_times(&name)));
        }
    }
    out
}

fn writes_backup_snapshot(home: &Path) -> Vec<String> {
    let data = home.join("data/phantombot");
    let points: Vec<String> = dir_names(&data.join("backups"))
        .into_iter()
        .filter(|name| !name.starts_with('.'))
        .map(|name| fold_times(&name))
        .collect();
    let prev: Vec<String> = dir_names(&data)
        .into_iter()
        .filter(|name| name.contains(".pre-restore-"))
        .map(|name| fold_times(&name))
        .collect();
    let join = |names: Vec<String>| {
        if names.is_empty() {
            "(none)".to_string()
        } else {
            names.join(",")
        }
    };
    vec![
        format!("backups: {}", join(points)),
        format!("pre-restore: {}", join(prev)),
    ]
}

/// SQLite versions can differ in the last bits of BM25. Compare only the
/// first twelve significant digits, as the TypeScript contract does.
pub fn normalize_output(text: &str) -> String {
    use regex::{Captures, Regex};
    use std::sync::LazyLock;

    static ANSI: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\[[0-9;]*m").unwrap());
    static SCORE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"("(?:ftsScore|vecScore|rrfScore)": )(-?[0-9][0-9.eE+\-]*)"#).unwrap()
    });

    let plain = ANSI.replace_all(text, "");
    SCORE
        .replace_all(&plain, |captures: &Captures<'_>| {
            let Ok(score) = captures[2].parse::<f64>() else {
                return captures[0].to_owned();
            };
            let scientific = format!("{score:.11e}");
            let rounded = scientific.parse::<f64>().unwrap_or(score);
            let value = if rounded == 0.0 {
                "0".to_owned()
            } else if (1e-6..1e21).contains(&rounded.abs()) {
                rounded.to_string()
            } else {
                let (mantissa, exponent) = scientific.split_once('e').unwrap();
                let exponent: i32 = exponent.parse().unwrap();
                let mantissa = mantissa.trim_end_matches('0').trim_end_matches('.');
                format!("{mantissa}e{exponent:+}")
            };
            format!("{}{value}", &captures[1])
        })
        .into_owned()
}

pub fn seed_drawer(
    home: &Path,
    persona: &str,
    id: &str,
    kind: &str,
    content: &str,
    status: &str,
) -> Result<(), String> {
    let dir = home.join("data").join("phantombot");
    fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    let db = Connection::open(dir.join("memory.sqlite")).map_err(|error| error.to_string())?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS drawer_entries (
            id TEXT PRIMARY KEY, persona TEXT NOT NULL, kind TEXT NOT NULL,
            content TEXT NOT NULL, content_norm TEXT NOT NULL,
            weight REAL NOT NULL DEFAULT 1, status TEXT NOT NULL DEFAULT 'active',
            supersedes TEXT, source TEXT NOT NULL DEFAULT 'self', origin TEXT,
            asserted_at TEXT NOT NULL, last_reaffirmed_at TEXT NOT NULL,
            UNIQUE (persona, kind, content_norm)
        );",
    )
    .map_err(|error| error.to_string())?;
    db.execute(
        "INSERT INTO drawer_entries (
            id, persona, kind, content, content_norm, status, asserted_at, last_reaffirmed_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
        rusqlite::params![
            id,
            persona,
            kind,
            content,
            content.to_lowercase(),
            status,
            "2026-12-01T00:00:00.000Z"
        ],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

#[derive(Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnFixture {
    persona: String,
    path: String,
    conversation: String,
    role: String,
    turn_id: i64,
    source: Option<String>,
    audience: Option<String>,
    origin: Option<String>,
    content: String,
}

impl TurnFixture {
    pub fn seed(&self, home: &Path) -> Result<(), String> {
        let db = open_primed_index(home, &self.persona)?;
        db.execute(
            "INSERT INTO turn_docs (
                path, persona, conversation, role, turn_id, source, audience, origin, content
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            rusqlite::params![
                self.path,
                self.persona,
                self.conversation,
                self.role,
                self.turn_id,
                self.source,
                self.audience,
                self.origin,
                self.content
            ],
        )
        .map_err(|error| format!("seed turn {}: {error}", self.path))?;
        Ok(())
    }
}

#[derive(Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VectorFixture {
    persona: String,
    path: String,
    chunk_index: Option<i64>,
    space_fingerprint: String,
    values: Vec<f32>,
}

impl VectorFixture {
    pub fn seed(&self, home: &Path) -> Result<(), String> {
        let db = open_primed_index(home, &self.persona)?;
        let bytes: Vec<u8> = self
            .values
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect();
        match self.chunk_index {
            Some(chunk_index) => db.execute(
                "INSERT INTO note_embeddings (path, chunk_idx, vec, text_sha, space_fingerprint, embedded_at)
                 VALUES (?1, ?2, ?3, 'sha', ?4, 't')",
                rusqlite::params![self.path, chunk_index, bytes, self.space_fingerprint],
            ),
            None => db.execute(
                "INSERT INTO turn_embeddings (path, vec, text_sha, space_fingerprint, embedded_at)
                 VALUES (?1, ?2, 'sha', ?3, 't')",
                rusqlite::params![self.path, bytes, self.space_fingerprint],
            ),
        }
        .map_err(|error| format!("seed embedding for {}: {error}", self.path))?;
        Ok(())
    }
}

fn open_primed_index(home: &Path, persona: &str) -> Result<Connection, String> {
    let name = format!("{persona}.sqlite");
    Connection::open_with_flags(
        home.join("data/phantombot/memory-index").join(name),
        OpenFlags::SQLITE_OPEN_READ_WRITE,
    )
    .map_err(|error| format!("open primed index for {persona}: {error}"))
}

pub fn clear_index_version(home: &Path, persona: &str) -> Result<(), String> {
    open_primed_index(home, persona)?
        .pragma_update(None, "user_version", 0)
        .map_err(|error| format!("clear index version for {persona}: {error}"))
}

#[cfg(test)]
mod tests {
    use super::normalize_output;

    #[test]
    fn normalizes_only_score_fields_and_color() {
        let text = "\x1b[31m\"ftsScore\": 0.387527783664123, \"vecScore\": 2.008887152691e-6, \"rrfScore\": -1e-7, \"other\": 1.234567890123\x1b[0m";
        assert_eq!(
            normalize_output(text),
            "\"ftsScore\": 0.387527783664, \"vecScore\": 0.00000200888715269, \"rrfScore\": -1e-7, \"other\": 1.234567890123"
        );
    }
}

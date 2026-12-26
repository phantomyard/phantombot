use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::LazyLock;

pub fn normalize_text(text: &str) -> String {
    static PID: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"pid [0-9]+\)").unwrap());
    static GMT: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"\bGMT\+0\b").unwrap());
    static APPLE_TIME: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"([0-9]{4}) at ([0-9]{1,2}:[0-9]{2})").unwrap());
    let text = PID.replace_all(text, "pid <PID>)");
    let text = GMT.replace_all(&text, "GMT");
    let text = APPLE_TIME.replace_all(&text, "$1, $2");
    static FIRES_AT: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(fires at: +)\S.* \(<TIME>\)").unwrap());
    let text = FIRES_AT.replace_all(&text, "$1<LOCAL> (<TIME>)");
    text.replace(&format!("(host {},", hostname()), "(host <HOST>,")
}

fn hostname() -> &'static str {
    static HOST: LazyLock<String> = LazyLock::new(|| {
        std::process::Command::new("hostname")
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
            .unwrap_or_default()
    });
    HOST.as_str()
}

fn normalize_claim(claim: &str) -> String {
    static PID: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r#""pid":[0-9]+"#).unwrap());
    let host = json!(hostname());
    PID.replace(claim, r#""pid":"<PID>""#).replacen(
        &format!(r#""host":{host}"#),
        r#""host":"<HOST>""#,
        1,
    )
}

pub fn snapshot(home: &Path) -> Result<Value, String> {
    read_snapshot(home).map_err(|error| format!("tasks snapshot: {error}"))
}

fn read_snapshot(home: &Path) -> Result<Value, Box<dyn std::error::Error>> {
    let path = home.join("data/phantombot/memory.sqlite");
    if !path.try_exists()? {
        return Ok(json!({ "memory": ["(no memory.sqlite)"] }));
    }

    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let version: i64 = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    let mode: String = db.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
    let mut output = vec![format!("user_version={version} journal_mode={mode}")];
    let mut statement = db.prepare(
        "SELECT *, unixepoch(created_at, 'subsec'), unixepoch(next_run_at, 'subsec'),
         unixepoch(next_review_at, 'subsec') FROM tasks ORDER BY id",
    )?;
    let columns: Vec<String> = statement
        .column_names()
        .into_iter()
        .take(statement.column_count() - 3)
        .map(str::to_owned)
        .collect();
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let created: Option<f64> = row.get(columns.len())?;
        let now = std::time::UNIX_EPOCH.elapsed()?.as_secs_f64();
        let new_times = created.filter(|created| (now - created).abs() <= 3600.0);
        let mut fields = Vec::with_capacity(columns.len());
        // The golden stores JSON strings in SQLite column order.
        for (index, column) in columns.iter().enumerate() {
            use rusqlite::types::ValueRef;
            let value = match row.get_ref(index)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(number) => json!(number),
                ValueRef::Real(number) => json!(number),
                ValueRef::Text(bytes) => {
                    let text = std::str::from_utf8(bytes)?;
                    if column == "claim" {
                        json!(normalize_claim(text))
                    } else {
                        json!(text)
                    }
                }
                ValueRef::Blob(_) => return Err(format!("unexpected blob in {column}").into()),
            };
            let value = match (new_times, column.as_str()) {
                (Some(_), "created_at") => json!("<TIME>"),
                (Some(created), "next_run_at" | "next_review_at") => {
                    let offset = usize::from(column == "next_review_at") + 1;
                    let timestamp: f64 = row.get(columns.len() + offset)?;
                    let schedule: String = row.get("schedule")?;
                    if offset == 1
                        && !schedule.is_empty()
                        && timestamp == ((created / 3600.0).floor() + 1.0) * 3600.0
                    {
                        json!("<NEXT WHOLE HOUR>")
                    } else {
                        let minutes = ((timestamp - created) / 60.0 + 0.5).floor();
                        json!(format!("<CREATED + {minutes}m>"))
                    }
                }
                _ => value,
            };
            fields.push(format!("{}:{value}", serde_json::to_string(column)?));
        }
        output.push(format!("{{{}}}", fields.join(",")));
    }
    let runs: i64 = db.query_row("SELECT count(*) FROM task_runs", [], |row| row.get(0))?;
    output.push(format!("task_runs: {runs}"));
    Ok(json!({ "memory": output }))
}

#[derive(Clone, serde::Deserialize)]
pub struct Fixture {
    #[serde(default)]
    rows: Vec<Value>,
    user_version: Option<i64>,
    rollback_journal: Option<bool>,
    #[serde(default)]
    runs: Vec<(i64, String, String, i64, String, i64)>,
}

impl Fixture {
    pub fn seed(&self, home: &Path) -> Result<(), String> {
        self.insert(home)
            .map_err(|error| format!("seed tasks fixture: {error}"))
    }

    fn insert(&self, home: &Path) -> rusqlite::Result<()> {
        let path = home.join("data/phantombot/memory.sqlite");
        let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        let tx = db.transaction()?;
        for row in &self.rows {
            let mut row = row.clone();
            if let Some(claim) = row["claim"].as_object() {
                let host = match claim["host"].as_str() {
                    Some("<HOST>") => hostname(),
                    Some(host) => host,
                    None => return Err(rusqlite::Error::InvalidQuery),
                };
                let pid = match claim["pid"].as_str() {
                    Some("<LIVE_PID>") => std::process::id(),
                    Some("<DEAD_PID>") => crate::dead_pid(),
                    _ => return Err(rusqlite::Error::InvalidQuery),
                };
                row["claim"] = Value::String(format!(
                    r#"{{"claimed_at":{},"host":{},"pid":{pid}}}"#,
                    claim["claimed_at"],
                    json!(host)
                ));
            }
            tx.execute(
                "INSERT INTO tasks (
                    persona, description, schedule, prompt, created_at, last_run_at, next_run_at,
                    run_count, next_review_at, review_count, active, one_off, expires_at, max_runs,
                    silent, created_by, command, command_secrets, claim, trusted
                 ) VALUES (
                    coalesce(?1 ->> '$.persona', 'phantom'), ?1 ->> '$.description',
                    coalesce(?1 ->> '$.schedule', ''),
                    coalesce(?1 ->> '$.prompt', 'prompt for ' || (?1 ->> '$.description')),
                    coalesce(?1 ->> '$.created_at', '2026-12-01T09:00:00.000Z'),
                    ?1 ->> '$.last_run_at', ?1 ->> '$.next_run_at',
                    coalesce(?1 ->> '$.run_count', 0),
                    coalesce(?1 ->> '$.next_review_at', '2026-12-08T09:00:00.000Z'),
                    coalesce(?1 ->> '$.review_count', 0), coalesce(?1 ->> '$.active', 1),
                    coalesce(?1 ->> '$.one_off', 0), ?1 ->> '$.expires_at', ?1 ->> '$.max_runs',
                    0, coalesce(?1 ->> '$.created_by', 'cli'), ?1 ->> '$.command',
                    coalesce(?1 ->> '$.command_secrets', '[]'), ?1 ->> '$.claim',
                    coalesce(?1 ->> '$.trusted', 0)
                 )",
                [row.to_string()],
            )?;
        }
        for (task, fired, status, exit, excerpt, delivered) in &self.runs {
            tx.execute(
                "INSERT INTO task_runs (task_id, fired_at, status, exit_code, output_excerpt, delivered)
                 VALUES (?, ?, ?, ?, ?, ?)",
                rusqlite::params![task, fired, status, exit, excerpt, delivered],
            )?;
        }
        tx.commit()?;
        if let Some(version) = self.user_version {
            db.pragma_update(None, "user_version", version)?;
        }
        if self.rollback_journal == Some(true) {
            db.pragma_update(None, "journal_mode", "DELETE")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folds_task_times_and_claims() {
        let local_claim = format!("(host {}, pid 123)", hostname());
        assert_eq!(
            normalize_text(&format!(
                "2026 at 9:00 GMT+0 {local_claim} (host remote, pid 456)"
            )),
            "2026, 9:00 GMT (host <HOST>, pid <PID>) (host remote, pid <PID>)"
        );
        let local_row = format!(
            r#"{{"claimed_at":1,"host":{},"pid":123}}"#,
            json!(hostname())
        );
        assert_eq!(
            normalize_claim(&local_row),
            r#"{"claimed_at":1,"host":"<HOST>","pid":"<PID>"}"#
        );
    }
}

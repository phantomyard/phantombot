//! Bringing an older memory.sqlite up to this build's schema
//! (`ensureMemoryDbSchema`, src/memory/dbSchema.ts).
//!
//! Every step is safe to repeat: missing tables and indexes are created,
//! missing columns are added in place with their back-fill, and the one table
//! whose uniqueness changed is rebuilt.

use rusqlite::Connection;

use super::api::Result;
use super::store::SCHEMA_V1;

/// (table, column, declaration, back-fill), oldest first.
const COLUMNS: &[(&str, &str, &str, &str)] = &[
    ("turns", "embeddable", "INTEGER NOT NULL DEFAULT 1", ""),
    (
        "turns",
        "source",
        "TEXT NOT NULL DEFAULT 'principal'",
        "UPDATE turns SET source = 'self' WHERE role = 'assistant'",
    ),
    (
        "turns",
        "origin",
        "TEXT NOT NULL DEFAULT 'channel'",
        "UPDATE turns SET origin = 'task' WHERE conversation LIKE 'tick:%';
         UPDATE turns SET origin = 'internal' WHERE conversation LIKE 'system:%';
         UPDATE turns SET origin = 'notification'
           WHERE role = 'assistant' AND text LIKE '[notification] %'",
    ),
    // Rows enqueued before the column existed start at 1, so no snapshot can
    // hold a stale 0.
    (
        "durable_fact_extract_requests",
        "generation",
        "INTEGER NOT NULL DEFAULT 1",
        "",
    ),
    ("tasks", "one_off", "INTEGER NOT NULL DEFAULT 0", ""),
    ("tasks", "expires_at", "TEXT", ""),
    ("tasks", "max_runs", "INTEGER", ""),
    ("tasks", "silent", "INTEGER NOT NULL DEFAULT 0", ""),
    ("tasks", "created_by", "TEXT NOT NULL DEFAULT ''", ""),
    ("tasks", "command", "TEXT", ""),
    ("tasks", "command_secrets", "TEXT NOT NULL DEFAULT '[]'", ""),
    ("tasks", "claim", "TEXT", ""),
    ("tasks", "trusted", "INTEGER NOT NULL DEFAULT 0", ""),
    ("tasks", "deliver_to", "TEXT", ""),
    // Version 4 existed only in builds that were never released.
    ("jobs", "notice", "TEXT NOT NULL DEFAULT ''", ""),
];

/// Facts were once unique per conversation; now per persona. SQLite cannot
/// change a constraint in place, so duplicates are folded into a new table.
const REBUILD_FACTS: &str = "
    INSERT INTO durable_facts
      (persona, conversation, fact, fact_norm, confidence, source,
       source_turn_id, created_at, last_seen_at)
    SELECT persona, MIN(conversation), MIN(fact), fact_norm, MAX(confidence),
           'principal', MIN(source_turn_id), MIN(created_at), MAX(last_seen_at)
    FROM durable_facts_old GROUP BY persona, fact_norm;
    DROP TABLE durable_facts_old;";

fn has_column(db: &Connection, table: &str, column: &str) -> Result<bool> {
    let n: i64 = db.query_row(
        "SELECT COUNT(*) FROM pragma_table_info(?) WHERE name = ?",
        [table, column],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

/// Create or upgrade everything, ending in the version stamp. The caller holds
/// the write transaction.
pub(super) fn migrate(db: &Connection) -> Result<()> {
    let old_facts =
        has_column(db, "durable_facts", "fact")? && !has_column(db, "durable_facts", "source")?;
    if old_facts {
        // The rank index would keep its name on the renamed table.
        db.execute_batch(
            "DROP INDEX IF EXISTS idx_durable_facts_rank;
             ALTER TABLE durable_facts RENAME TO durable_facts_old;",
        )?;
    }
    let schema = SCHEMA_V1
        .replace("CREATE TABLE ", "CREATE TABLE IF NOT EXISTS ")
        .replace("CREATE INDEX ", "CREATE INDEX IF NOT EXISTS ");
    db.execute_batch(&schema)?;
    if old_facts {
        db.execute_batch(REBUILD_FACTS)?;
    }
    for (table, column, decl, backfill) in COLUMNS {
        if !has_column(db, table, column)? {
            db.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {decl}"))?;
            db.execute_batch(backfill)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::store::open;

    /// The tables as the first releases created them, with a row in each.
    const OLD: &str = include_str!("migrate_old.sql");

    fn text(db: &Connection, sql: &str) -> Vec<String> {
        let mut q = db.prepare(sql).unwrap();
        let rows = q.query_map([], |r| r.get(0)).unwrap();
        rows.map(|r| r.unwrap()).collect()
    }

    #[test]
    fn an_old_file_keeps_its_rows_and_gains_the_columns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory.sqlite");
        Connection::open(&path).unwrap().execute_batch(OLD).unwrap();
        // Opening again changes nothing.
        for _ in 0..2 {
            let db = open(&path).unwrap().db;
            assert_eq!(crate::memdb::schema_version(&db).unwrap(), 5);
            assert_eq!(
                text(
                    &db,
                    "SELECT source || ' ' || origin || ' ' || embeddable FROM turns ORDER BY id"
                ),
                [
                    "principal channel 1",
                    "self notification 1",
                    "principal task 1",
                    "self internal 1"
                ]
            );
            // Two conversations knew the same fact: one row, the best of both.
            assert_eq!(
                text(
                    &db,
                    "SELECT persona || ' ' || conversation || ' ' || confidence || ' ' || source
                       || ' ' || created_at || ' ' || last_seen_at FROM durable_facts ORDER BY persona"
                ),
                ["a c1 0.9 principal 2026-01-01 2026-03-01", "b c1 0.5 principal 2026-01-01 2026-01-01"]
            );
            assert_eq!(
                text(
                    &db,
                    "SELECT description || command_secrets || trusted || active FROM tasks"
                ),
                ["d[]01"]
            );
            assert_eq!(
                text(
                    &db,
                    "SELECT CAST(generation AS TEXT) FROM durable_fact_extract_requests"
                ),
                ["1"]
            );
            let left = "SELECT name FROM sqlite_master WHERE name LIKE '%_old'";
            assert!(text(&db, left).is_empty());
        }
    }

    #[test]
    fn a_file_stamped_4_without_the_notice_column_is_healed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory.sqlite");
        {
            let db = open(&path).unwrap().db;
            db.execute_batch(
                "ALTER TABLE jobs DROP COLUMN notice;
                 INSERT INTO jobs (persona, conversation, state, goal, done_when, schedule,
                   created_at, updated_at) VALUES ('omar', 'c', 'paused', 'g', 'd',
                   '*/10 * * * *', '2026-12-01T00:00:00.000Z', '2026-12-01T00:00:00.000Z');
                 PRAGMA user_version = 4;",
            )
            .unwrap();
        }
        let jobs = crate::jobs::store::JobStore::open(&path).unwrap();
        let all = jobs.list("omar", true).unwrap();
        assert_eq!((all.len(), all[0].notice.as_str()), (1, ""));
    }
}

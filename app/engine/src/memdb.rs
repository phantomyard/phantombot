//! The memory database gate (#852 S3 memory, D0; invariant 102).
//!
//! memory.sqlite has one schema, defined and migrated only by the TypeScript
//! engine (`src/memory/dbSchema.ts`), which stamps it in SQLite's
//! `user_version`. A Rust command touches the file only when that stamp is
//! exactly the version this build was written against; anything else (a file
//! no build has stamped yet, a newer schema after an update, an older one
//! after a rollback) goes to the TypeScript engine, which migrates as needed.
//! tests/memory-db-schema.test.ts fails if this number and the TypeScript
//! one disagree.

use rusqlite::Connection;

/// Must equal `MEMORY_DB_SCHEMA_VERSION` in src/memory/dbSchema.ts.
pub const MEMORY_DB_SCHEMA_VERSION: i64 = 1;

/// The file's stamp; 0 when no build has stamped it.
pub fn schema_version(conn: &Connection) -> rusqlite::Result<i64> {
    conn.pragma_query_value(None, "user_version", |r| r.get(0))
}

/// True when this build may read and write the file natively. An unreadable
/// stamp is not a match: the safe answer is always the TypeScript engine.
pub fn native_ok(conn: &Connection) -> bool {
    matches!(schema_version(conn), Ok(v) if v == MEMORY_DB_SCHEMA_VERSION)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamped(v: i64) -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.pragma_update(None, "user_version", v).unwrap();
        c
    }

    #[test]
    fn only_the_exact_version_is_native() {
        assert!(!native_ok(&Connection::open_in_memory().unwrap()));
        assert!(native_ok(&stamped(MEMORY_DB_SCHEMA_VERSION)));
        assert!(!native_ok(&stamped(MEMORY_DB_SCHEMA_VERSION - 1)));
        assert!(!native_ok(&stamped(MEMORY_DB_SCHEMA_VERSION + 1)));
    }
}

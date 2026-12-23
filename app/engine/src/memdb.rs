//! The memory database gate (#852 S3 memory, D0; invariant 102).
//!
//! memory.sqlite has one schema (src/memory/dbSchema.ts), stamped in SQLite's
//! `user_version`. Changes are additive, so a file from this version or a
//! newer one can be used as it is; an older or unstamped one is upgraded first
//! ([`crate::memory::store::open`]).
//! tests/memory-db-schema.test.ts fails if this number and the TypeScript
//! one disagree.

use rusqlite::Connection;

/// Must equal `MEMORY_DB_SCHEMA_VERSION` in src/memory/dbSchema.ts.
pub const MEMORY_DB_SCHEMA_VERSION: i64 = 3;

/// The file's stamp; 0 when no build has stamped it.
pub fn schema_version(conn: &Connection) -> rusqlite::Result<i64> {
    conn.pragma_query_value(None, "user_version", |r| r.get(0))
}

/// True when this build may read and write the file as it is.
pub fn native_ok(conn: &Connection) -> bool {
    matches!(schema_version(conn), Ok(v) if v >= MEMORY_DB_SCHEMA_VERSION)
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
    fn this_version_or_newer_is_native() {
        assert!(!native_ok(&Connection::open_in_memory().unwrap()));
        assert!(native_ok(&stamped(MEMORY_DB_SCHEMA_VERSION)));
        assert!(!native_ok(&stamped(MEMORY_DB_SCHEMA_VERSION - 1)));
        assert!(native_ok(&stamped(MEMORY_DB_SCHEMA_VERSION + 1)));
    }
}

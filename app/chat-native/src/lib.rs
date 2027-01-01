//! What the chat core (#1283) needs from a computer or phone: the database and the
//! clock are here, the connections in `sockets.rs`, the loop that drives a core in
//! `run.rs`, the account key in `keychain.rs`, and how all of it goes in `wipe.rs`.
use std::path::Path;
use std::sync::mpsc::{channel, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use phantomyard_chat_core::store::{Answer, Row, Statement, StoreError, Value, SCHEMA};
use phantomyard_chat_core::{Clock, Input, Store};
use rusqlite::types::{ToSqlOutput, ValueRef};
use rusqlite::{params_from_iter, Connection, ToSql, TransactionBehavior};

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
pub mod keychain;
mod run;
mod sockets;
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
mod wipe;

pub use run::{Running, RELAY_LIST};
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
pub use wipe::wipe;

pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        let since = SystemTime::now().duration_since(UNIX_EPOCH);
        since.map_or(0, |since| since.as_millis() as u64)
    }
}

/// One account's file.
pub struct Database(Connection);

impl Database {
    /// Makes the file if there is none, and brings an older one up to date.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        Self::open_with(path, SCHEMA)
    }

    fn open_with(path: &Path, schema: &[&str]) -> Result<Self, StoreError> {
        let mut file = Connection::open(path).map_err(failed)?;
        file.busy_timeout(Duration::from_secs(5)).map_err(failed)?;
        // A crash of the app loses nothing. A power cut can lose the last moments,
        // but never half a batch.
        file.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")
            .map_err(failed)?;
        while upgrade(&mut file, schema)? {}
        Ok(Self(file))
    }

    /// Runs the batch as a whole or not at all.
    pub fn run(&mut self, batch: &[Statement]) -> Answer {
        // Taking the lock first keeps a second window from changing what this
        // batch has just checked.
        let transaction = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(failed)?;
        let answer = batch.iter().map(|statement| rows(&transaction, statement));
        let answer = answer.collect::<rusqlite::Result<_>>().map_err(failed)?;
        transaction.commit().map_err(failed)?;
        Ok(answer)
    }
}

fn failed(error: rusqlite::Error) -> StoreError {
    StoreError(error.to_string())
}

/// Takes one step, and says whether there may be another.
fn upgrade(file: &mut Connection, schema: &[&str]) -> Result<bool, StoreError> {
    let step = file
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(failed)?;
    let version: usize = step
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(failed)?;
    if version > schema.len() {
        return Err(StoreError("the file is from a newer app".into()));
    }
    let Some(sql) = schema.get(version) else {
        return Ok(false);
    };
    step.execute_batch(sql).map_err(failed)?;
    step.pragma_update(None, "user_version", version + 1)
        .map_err(failed)?;
    step.commit().map_err(failed)?;
    Ok(true)
}

struct Bound<'a>(&'a Value);

impl ToSql for Bound<'_> {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::Borrowed(match self.0 {
            Value::Null => ValueRef::Null,
            Value::Integer(number) => ValueRef::Integer(*number),
            Value::Text(text) => ValueRef::Text(text.as_bytes()),
        }))
    }
}

fn rows(file: &Connection, statement: &Statement) -> rusqlite::Result<Vec<Row>> {
    let mut prepared = file.prepare_cached(statement.sql)?;
    let columns = prepared.column_count();
    let values = params_from_iter(statement.values.iter().map(Bound));
    let read = |row: &rusqlite::Row| {
        let value = |column| {
            Ok(match row.get_ref(column)? {
                ValueRef::Integer(number) => Value::Integer(number),
                ValueRef::Text(text) => Value::Text(String::from_utf8_lossy(text).into()),
                // The schema has neither of these.
                ValueRef::Null | ValueRef::Real(_) | ValueRef::Blob(_) => Value::Null,
            })
        };
        (0..columns).map(value).collect::<Result<_, _>>().map(Row)
    };
    let rows = prepared.query_map(values, read)?;
    rows.collect()
}

/// The database on a thread of its own, so that nobody waits for the disk.
pub struct SqliteStore {
    batches: Option<Sender<(u64, Vec<Statement>)>>,
    worker: Option<JoinHandle<()>>,
}

impl SqliteStore {
    /// `answered` is called on the store's thread, with what the core has to get.
    pub fn open(
        path: &Path,
        answered: impl Fn(Input) + Send + 'static,
    ) -> Result<Self, StoreError> {
        let mut database = Database::open(path)?;
        let (batches, submitted) = channel::<(u64, Vec<Statement>)>();
        let worker = std::thread::spawn(move || {
            for (ticket, batch) in submitted {
                let answer = database.run(&batch);
                answered(Input::Stored { ticket, answer });
            }
        });
        Ok(Self {
            batches: Some(batches),
            worker: Some(worker),
        })
    }
}

impl Store for SqliteStore {
    fn submit(&mut self, ticket: u64, batch: Vec<Statement>) {
        let batches = self.batches.as_ref().expect("open until it is dropped");
        // It fails only if the thread has died, and then no answer comes.
        let _ = batches.send((ticket, batch));
    }
}

/// Finishes what was submitted, and closes the file.
impl Drop for SqliteStore {
    fn drop(&mut self) {
        self.batches = None;
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests;

//! How the core talks to the database: batches of SQL. The queries and the
//! schema are the core's, so that a computer, a phone and a browser differ only
//! in who runs them.

/// The schema's versions, oldest first. Whoever opens the file runs the ones it
/// does not have yet. Once the app is released, a step never changes any more.
pub const SCHEMA: &[&str] = &[include_str!("../schema/1.sql")];

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Integer(i64),
    Text(String),
}

impl From<i64> for Value {
    fn from(number: i64) -> Self {
        Self::Integer(number)
    }
}

impl From<&str> for Value {
    fn from(text: &str) -> Self {
        Self::Text(text.into())
    }
}

/// One SQL statement and what stands for `?1`, `?2` and so on.
#[derive(Debug, Clone)]
pub struct Statement {
    pub sql: &'static str,
    pub values: Vec<Value>,
}

impl Statement {
    pub fn new(sql: &'static str, values: impl Into<Vec<Value>>) -> Self {
        let values = values.into();
        Self { sql, values }
    }
}

/// Says what went wrong, never what was being stored: it can end up in a log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreError(pub String);

#[derive(Debug, Clone, PartialEq)]
pub struct Row(pub Vec<Value>);

impl Row {
    pub fn text(&self, column: usize) -> Result<&str, StoreError> {
        match self.0.get(column) {
            Some(Value::Text(text)) => Ok(text),
            _ => Err(StoreError(format!("column {column} is no text"))),
        }
    }

    pub fn integer(&self, column: usize) -> Result<i64, StoreError> {
        match self.0.get(column) {
            Some(Value::Integer(number)) => Ok(*number),
            _ => Err(StoreError(format!("column {column} is no number"))),
        }
    }
}

/// The rows of every statement in the batch, or the reason why none of it was
/// done.
pub type Answer = Result<Vec<Vec<Row>>, StoreError>;

/// The first start makes the row; later ones keep it.
pub(crate) fn open_account(pubkey: &str, random: [u8; 16], now: u64) -> Statement {
    let number = u128::from_be_bytes(random);
    // The bits that say "a random UUID" (version 4).
    let uuid = number & !(0xf << 76) & !(0x3 << 62) | 0x4 << 76 | 0x2 << 62;
    let hex = format!("{uuid:032x}");
    let parts = [
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..],
    ];
    Statement::new(
        "INSERT INTO account (only_row, pubkey, device, began) VALUES (1, ?1, ?2, ?3)
         ON CONFLICT DO NOTHING",
        [
            pubkey.into(),
            (&*parts.join("-")).into(),
            (now as i64).into(),
        ],
    )
}

pub(crate) fn account() -> Statement {
    Statement::new("SELECT pubkey, shows_activity, began FROM account", [])
}

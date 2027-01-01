//! What a contact, a group and a catalog entry look like in the sync records of
//! today's app (`app/behaviour/sync-format.md`), and so in this app's store.
//!
//! Only the fields the core uses have a name here. All others are in `unknown`,
//! and are written back as they came.
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// A contact or group in its record. A deleted one stays, without `data`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry<T> {
    pub id: String,
    /// Seconds.
    pub updated_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<T>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deleted: bool,
    /// Seconds. The last time a person added this on purpose.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deliberate_add_at: Option<u64>,
    #[serde(flatten)]
    pub unknown: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Contact {
    pub pubkey: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(flatten)]
    pub unknown: Map<String, Value>,
}

/// A group or a task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Group {
    pub group_id: String,
    pub name: String,
    /// Who is admin now.
    pub admin_pubkey: String,
    /// Including the admin.
    pub members: Vec<String>,
    /// `session` for a task.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(flatten)]
    pub unknown: Map<String, Value>,
}

impl Group {
    /// Once a task, always a task, whichever version wrote it (GRP-025).
    pub(crate) fn is_task(&self) -> bool {
        let number = self.unknown.get("peerId").and_then(Value::as_i64);
        self.kind.as_deref() == Some("session")
            || self
                .unknown
                .get("tags")
                .is_some_and(|tags| tags[0] == "session")
            || number.is_some_and(|number| number <= -12_000_000_000_000_000)
    }
}

/// A folder, a chat in it, an order or the archive mark of one group.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatalogEntry {
    pub revision: Revision,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deleted: bool,
    #[serde(flatten)]
    pub unknown: Map<String, Value>,
}

/// The highest wins, first by counter and then by device.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Revision {
    pub counter: u64,
    pub device: String,
}

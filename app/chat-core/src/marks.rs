//! Archive, pin, "marked as unread" and mute (GRP-060 to GRP-062, NTF-002). A group has
//! the first three in its entry, because that is synced with today's app.
use crate::messages::row;
use crate::records::Entry;
use crate::store::{Answer, Statement, Value};
use crate::{Core, Outside};

/// What a person can set on a chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    /// Only a group or task.
    Archived(bool),
    Pinned(bool),
    Unread(bool),
    /// Until this moment, in milliseconds; 0 is not at all.
    Muted(i64),
}

/// Sets a field of a group's entry to a time, or to 0 for "off on purpose". `?2` is that
/// value and `?3` the time now.
macro_rules! in_entry {
    ($field:literal) => {
        concat!(
            "UPDATE group_chat SET entry = json_set(entry, '$.data.",
            $field,
            "', ?2, '$.updatedAt', max(?3 / 1000, json_extract(entry, '$.updatedAt')))
             WHERE id = ?1 AND json_extract(entry, '$.deleted') IS NOT 1
                 AND (coalesce(json_extract(entry, '$.data.",
            $field,
            "'), 0) > 0) != (?2 > 0) RETURNING 1"
        )
    };
}

impl Core {
    pub(crate) fn mark(&mut self, chat: String, mark: Mark, out: &mut Outside) {
        let now = out.clock.now_ms() as i64;
        let in_group = self.rooms.contains_key(&chat);
        let (sql, value) = match (mark, in_group) {
            (Mark::Archived(_), false) => return self.failed("only a group can be archived"),
            (Mark::Archived(on), true) => (in_entry!("archivedAt"), i64::from(on) * now),
            (Mark::Pinned(on), true) => (in_entry!("pinnedAt"), i64::from(on) * now),
            (Mark::Unread(on), true) => (in_entry!("unreadMarkAt"), i64::from(on) * now),
            (Mark::Pinned(on), false) => (
                "UPDATE chat SET pinned_at = ?2
                 WHERE id = ?1 AND (coalesce(pinned_at, 0) > 0) != (?2 > 0) AND ?3 RETURNING 1",
                i64::from(on) * now,
            ),
            (Mark::Unread(on), false) => (
                "UPDATE chat SET unread_mark_at = ?2
                 WHERE id = ?1 AND (coalesce(unread_mark_at, 0) > 0) != (?2 > 0) AND ?3
                 RETURNING 1",
                i64::from(on) * now,
            ),
            (Mark::Muted(until), _) => (
                "UPDATE chat SET muted_until = ?2 WHERE id = ?1 AND ?3 RETURNING 1",
                until,
            ),
        };
        let id = || Value::from(&*chat);
        let mut batch = vec![Statement::new(sql, [id(), value.into(), now.into()])];
        if matches!(mark, Mark::Archived(_)) {
            batch.extend(press(&chat, now));
        }
        batch.push(Statement::new(
            "SELECT entry FROM group_chat WHERE id = ?1",
            [id()],
        ));
        batch.push(row(&chat));
        // Only the entry of a group is in memory too.
        if in_group {
            self.changing.insert(chat.clone());
        }
        self.submit(batch, crate::After::Marked(chat), out);
    }

    pub(crate) fn marked(&mut self, chat: String, answer: Answer, out: &mut Outside) {
        match answer {
            Ok(rows) => {
                let [.., entry, row] = &rows[..] else { return };
                let entry = entry.first().and_then(|row| row.text(0).ok());
                let entry: Option<Entry<_>> = entry.and_then(|e| serde_json::from_str(e).ok());
                if let (Some(room), Some(entry)) = (self.rooms.get_mut(&chat), entry) {
                    room.entry = entry;
                }
                if !rows[0].is_empty() {
                    self.show_row(Some(row));
                }
            }
            Err(error) => self.failed(&error.0),
        }
        self.free(&chat, out);
    }
}

/// An archive press is in the catalog too, with the highest counter of all devices plus
/// one, and the entry names that revision (`sync-format.md`, section 3).
fn press(group: &str, now: i64) -> [Statement; 2] {
    let values = || [group.into(), now.into()];
    [
        Statement::new(
            "INSERT OR REPLACE INTO catalog (key, entry)
             SELECT 'archive:' || ?1, json_object(
                 'revision', json_object('counter', 1 + coalesce((SELECT max(
                     json_extract(entry, '$.revision.counter')) FROM catalog), 0), 'device', device),
                 'value', json_object('groupId', ?1, 'archivedAt', (SELECT json_extract(
                     entry, '$.data.archivedAt') FROM group_chat WHERE id = ?1),
                     'archiveUpdatedAt', ?2))
             FROM account WHERE EXISTS (SELECT 1 FROM live WHERE id = ?1)",
            values(),
        ),
        Statement::new(
            "UPDATE group_chat SET entry = json_set(entry, '$.data.archiveUpdatedAt', ?2,
                 '$.data.catalogArchiveRevision', (SELECT json_extract(entry, '$.revision')
                     FROM catalog WHERE key = 'archive:' || ?1))
             WHERE id = ?1 AND EXISTS (SELECT 1 FROM live WHERE id = ?1)",
            values(),
        ),
    ]
}

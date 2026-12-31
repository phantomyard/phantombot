//! Which chat is on screen, and what the person has read.
use serde_json::json;

use crate::messages::{self, chat_list, chats, views};
use crate::store::{Answer, Statement, Value};
use crate::{Change, Core, Outside, Write};

pub(crate) enum After {
    /// The unread messages of this chat, which are now read.
    Read(String),
    Activity(bool),
}

impl Core {
    pub(crate) fn is_open(&self, chat: &str) -> bool {
        self.open.as_deref() == Some(chat)
    }

    /// Everything stored in the chat so far is read. The number goes at once; the
    /// store and the other person hear of it after that.
    pub(crate) fn mark_read(&mut self, chat: String, out: &mut Outside) {
        self.changes.push(Change::Read { chat: chat.clone() });
        self.look_for_unread(chat, out);
    }

    pub(crate) fn look_for_unread(&mut self, chat: String, out: &mut Outside) {
        let unread = Statement::new(
            "SELECT id FROM message WHERE chat = ?1 AND unread = 1 ORDER BY written_at",
            [(&*chat).into()],
        );
        self.submit(vec![unread], After::Read(chat).into(), out);
    }

    pub(crate) fn show_activity(&mut self, on: bool, out: &mut Outside) {
        let set = Statement::new(
            "UPDATE account SET shows_activity = ?1",
            [i64::from(on).into()],
        );
        self.submit(vec![set, chats()], After::Activity(on).into(), out);
    }

    pub(crate) fn unread_stored(&mut self, after: After, answer: Answer, out: &mut Outside) {
        match (after, answer) {
            (After::Read(chat), Ok(rows)) => {
                let ids: Vec<&str> = rows[0].iter().filter_map(|row| row.text(0).ok()).collect();
                if let Some(last) = ids.last() {
                    self.save_read(chat, &ids, last, out);
                }
            }
            (After::Activity(on), Ok(rows)) => {
                self.shows_activity = on;
                self.changes.push(chat_list(&rows[1]));
                if let Some(chat) = self.open.clone() {
                    self.history(chat, None, out);
                }
            }
            (After::Read(_) | After::Activity(_), Err(error)) => {
                self.changes.push(Change::Failed(error.0))
            }
        }
    }

    fn save_read(&mut self, chat: String, ids: &[&str], last: &str, out: &mut Outside) {
        // A message may be dated ahead. A position in the future would make other
        // devices take everything until then for read.
        let now = Value::from(out.clock.now_ms() as i64 * 1000 + 999);
        let mut batch = vec![
            Statement::new(
                "UPDATE message SET unread = 0
                 WHERE id IN (SELECT value FROM json_each(?1)) AND unread = 1 RETURNING 1",
                [(&*json!(ids).to_string()).into()],
            ),
            Statement::new(
                "INSERT INTO read_position (chat, position)
                 SELECT ?1, min(position, ?3) FROM message WHERE id = ?2
                 ON CONFLICT DO UPDATE SET position = max(position, excluded.position)",
                [(&*chat).into(), last.into(), now],
            ),
        ];
        let reader = self.reader(&chat).filter(|_| self.shows_activity);
        // One for each message: today's app may take a receipt for that one only.
        let receipts = reader
            .iter()
            .flat_map(|to| ids.iter().map(move |id| (to, *id)));
        let mut packets = Vec::new();
        for (to, id) in receipts {
            let packet = self.receipt(to, id, "read", out);
            batch.push(packet.save(id, None));
            packets.push(packet);
        }
        batch.extend(views(&[], last));
        let mut write = Write::new(format!("read {chat}"), batch);
        write.packets = packets;
        self.keep(write, out);
    }
}

impl From<After> for crate::After {
    fn from(after: After) -> Self {
        messages::After::Unread(after).into()
    }
}

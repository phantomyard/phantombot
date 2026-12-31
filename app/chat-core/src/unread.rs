//! Which chat is on screen, and what the person has read.
use serde_json::json;

use crate::messages::{self, chat_list, chats, row, views, Chat};
use crate::relays::{without_receipts, Packet};
use crate::store::{Answer, Statement, Value};
use crate::{Change, Core, Outside, Write};

pub(crate) enum After {
    /// The unread messages of this chat, which are now read. Not if the person only
    /// saw it on screen, without `marked`, and has gone since.
    Read {
        chat: String,
        marked: bool,
    },
    Activity(bool),
}

impl Core {
    pub(crate) fn is_open(&self, chat: &str) -> bool {
        self.open.as_deref() == Some(chat)
    }

    /// Everything stored in the chat so far is read. The number goes at once; the
    /// store and the other person hear of it after that.
    pub(crate) fn read_chat(&mut self, chat: String, marked: bool, out: &mut Outside) {
        self.changes.push(Change::Read { chat: chat.clone() });
        self.look_for_unread(chat, marked, out);
    }

    pub(crate) fn look_for_unread(&mut self, chat: String, marked: bool, out: &mut Outside) {
        let unread = Statement::new(
            "SELECT id FROM message WHERE chat = ?1 AND unread = 1 ORDER BY written_at",
            [(&*chat).into()],
        );
        let batch = vec![unread, row(&chat)];
        self.submit(batch, After::Read { chat, marked }.into(), out);
    }

    /// Off counts at once, and also if it cannot be saved. On counts when it is saved.
    pub(crate) fn show_activity(&mut self, on: bool, out: &mut Outside) {
        if !on {
            self.shows_activity = false;
            let gone = self.relays.withdraw(|_, packet| packet.tells_read());
            self.forget(gone, out);
        }
        let set = Statement::new(
            "UPDATE account SET shows_activity = ?1",
            [i64::from(on).into()],
        );
        self.submit(
            vec![set, chats(), without_receipts()],
            After::Activity(on).into(),
            out,
        );
    }

    /// Takes what was withdrawn out of the store. The switch may not be saved, and then
    /// it would go out after a restart.
    pub(crate) fn forget(&mut self, gone: Vec<Packet>, out: &mut Outside) {
        if let Some(first) = gone.first() {
            let name = format!("withdrawn {}", first.event.id);
            let batch = gone.iter().map(Packet::remove).collect();
            self.keep(Write::new(name, batch), out);
        }
    }

    pub(crate) fn unread_stored(&mut self, after: After, answer: Answer, out: &mut Outside) {
        match (after, answer) {
            (After::Read { chat, marked }, Ok(rows)) => {
                if !marked && !self.is_open(&chat) {
                    // The screen has heard that the number is gone.
                    let row = rows[1].first().and_then(|row| Chat::read(row).ok());
                    return self.changes.extend(row.map(Change::Chat));
                }
                let ids: Vec<&str> = rows[0].iter().filter_map(|row| row.text(0).ok()).collect();
                if let Some(last) = ids.last() {
                    self.save_read(chat, &ids, last, out);
                }
            }
            (After::Activity(on), Ok(rows)) => {
                let off = |after: &crate::After| {
                    use messages::After::Unread;
                    matches!(after, crate::After::Message(Unread(After::Activity(false))))
                };
                self.shows_activity = on && !self.waiting.values().any(off);
                self.changes.push(chat_list(&rows[1]));
                if let Some(chat) = self.open.clone() {
                    self.history(chat, None, out);
                }
            }
            (After::Read { .. } | After::Activity(_), Err(error)) => {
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

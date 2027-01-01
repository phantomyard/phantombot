//! What a new member gets to see of the conversation (GRP-043, GRP-044).
use nostr::PublicKey;
use phantomyard_chat_protocol::numbers::message_position;
use serde_json::{json, Value as Json};

use crate::groups::{text, AHEAD_MS};
use crate::messages::{Message, State};
use crate::room::{key, Room};
use crate::store::{Row, Statement};

const MOST: usize = 400;
const MOST_TEXT: usize = 32 * 1024;
/// In bytes, as it stands in the event. The envelope around it makes it up to 1.8 times
/// as large, and takes no more than 65,535.
const PART: usize = 34_000;

/// The last messages of the people who are in the group now, newest first.
pub(crate) fn last(room: &Room) -> Statement {
    Statement::new(
        "SELECT id, sender, text, written_at, reply_to FROM message
         WHERE chat = ?1 AND sender IN (SELECT value FROM json_each(?2))
             AND (state IS NULL OR state >= 0)
         ORDER BY written_at DESC, id DESC LIMIT ?3",
        [
            (&*room.entry.id).into(),
            (&*json!(room.members()).to_string()).into(),
            (MOST as i64).into(),
        ],
    )
}

/// The messages with these for `new`, each small enough for an envelope.
pub(crate) fn parts(rows: &[Row], new: &PublicKey) -> Vec<Json> {
    let (mut parts, mut items, mut size, mut total) = (Vec::new(), Vec::new(), 0, 0);
    let whole = |items: Vec<Json>| {
        json!({
            "type": "group_history_backfill", "historyTargetPubkey": new.to_hex(),
            "historyItems": items,
        })
    };
    for row in rows {
        let (Ok(id), Ok(sender), Ok(words), Ok(at)) =
            (row.text(0), row.text(1), row.text(2), row.integer(3))
        else {
            continue;
        };
        total += words.len();
        if total > MOST_TEXT {
            break;
        }
        let item = json!({
            "rumorId": id, "senderPubkey": sender, "createdAt": at / 1000,
            "payload": text(words, row.text(4).ok(), at as u64),
        });
        // It is a text in a text there.
        let bytes = json!(item.to_string()).to_string().len();
        if size + bytes > PART && !items.is_empty() {
            parts.push(whole(std::mem::take(&mut items)));
            size = 0;
        }
        size += bytes;
        items.push(item);
    }
    if !items.is_empty() {
        parts.push(whole(items));
    }
    parts
}

/// Saves what the admin sent, if it is for `me` and could be true. It counts as read.
/// Returns the ids, the batch, and whether every writer is or was a member, as far as we
/// know: if not, that may still be on its way.
pub(crate) fn take_in(
    room: &Room,
    said: &Json,
    (by, sent_at): (&str, i64),
    me: &str,
    now: u64,
) -> (Vec<String>, Vec<Statement>, bool) {
    let chat = &*room.entry.id;
    // The first statement says that there is something to show.
    let mut batch = vec![Statement::new("SELECT 1", [])];
    let (mut ids, mut all_known) = (Vec::new(), true);
    let items = said["historyItems"].as_array().into_iter().flatten();
    let for_me = said["historyTargetPubkey"] == *me;
    let mut size = 0;
    for item in items.take(MOST).filter(|_| for_me) {
        let words = |from: &Json, field: &str| from[field].as_str().map(str::to_owned);
        let (Some(id), Some(sender)) = (words(item, "rumorId"), words(item, "senderPubkey")) else {
            continue;
        };
        let payload = words(item, "payload").unwrap_or_default();
        let payload: Json = serde_json::from_str(&payload).unwrap_or_default();
        let seconds = item["createdAt"].as_u64().unwrap_or(u64::MAX);
        let text = words(&payload, "content").unwrap_or_default();
        size += text.len();
        // The time to the millisecond, if it is that of the message.
        let exact = payload["timestamp"].as_u64();
        let exact = exact.filter(|at| at / 1000 == seconds);
        let at = exact.unwrap_or(seconds.saturating_mul(1000));
        // An id is a hash, as a key is.
        let fits = id.len() == 64 && payload["type"] == "text" && size <= MOST_TEXT;
        if !fits || at > now + AHEAD_MS || key(&sender).is_none() {
            continue;
        }
        if !room.state.knows(&sender) {
            all_known = false;
            continue;
        }
        let message = Message {
            state: (sender == me).then_some(State::Sent),
            id,
            chat: chat.into(),
            sender,
            written_at: at as i64,
            text,
            edited_at: None,
            reply_to: words(&payload, "replyToRumorId"),
            quote: None,
            reactions: Vec::new(),
        };
        let position = message_position(seconds, None, &message.id);
        batch.extend(message.save(position, message.written_at, &[], Some((by, sent_at))));
        ids.push(message.id);
    }
    // However many of these somebody sends.
    batch.push(Statement::new(
        "DELETE FROM message WHERE chat = ?1 AND written_at < ?2 AND id NOT IN (
             SELECT id FROM message WHERE chat = ?1 AND written_at < ?2
             ORDER BY written_at DESC LIMIT ?3)",
        [
            chat.into(),
            (room.start().0 as i64).into(),
            (MOST as i64).into(),
        ],
    ));
    (ids, batch, all_known)
}

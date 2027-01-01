//! Reactions in a direct chat (CMP-040 to CMP-046). Unlike those of today's app
//! they are encrypted as messages are, and so they have a form of their own.
use serde_json::{json, Value as Json};

use crate::store::Statement;

/// In characters. Some emoji are ten together.
const LONGEST: usize = 16;

pub(crate) fn is_emoji(text: &str) -> bool {
    (1..=LONGEST).contains(&text.chars().count())
}

pub(crate) fn content(id: &str, emoji: &str, on: bool) -> Json {
    json!({"type": "reaction", "targetEventId": id, "emoji": emoji, "removed": !on})
}

/// The message, the emoji, and whether it was put on.
pub(crate) fn read(content: &str) -> Option<(String, String, bool)> {
    let content: Json = serde_json::from_str(content).ok()?;
    let text = |name: &str| content[name].as_str().map(str::to_owned);
    let emoji = text("emoji").filter(|emoji| is_emoji(emoji))?;
    let on = !content["removed"].as_bool()?;
    (content["type"] == "reaction").then_some((text("targetEventId")?, emoji, on))
}

/// The newest of putting on and taking off wins. It may come before its message.
pub(crate) fn save(id: &str, chat: &str, who: &str, emoji: &str, on: bool, at: i64) -> Statement {
    Statement::new(
        "INSERT INTO reaction (message, chat, sender, emoji, removed, at)
         SELECT ?1, ?2, ?3, ?4, ?5, ?6
         WHERE NOT EXISTS (SELECT 1 FROM deleted WHERE what = 'message' AND id = ?1)
           AND NOT EXISTS (SELECT 1 FROM deleted WHERE what = 'chat' AND id = ?2 AND at >= ?6)
         ON CONFLICT DO UPDATE SET chat = excluded.chat, removed = excluded.removed,
             at = excluded.at
         WHERE excluded.at > at RETURNING 1",
        [
            id.into(),
            chat.into(),
            who.into(),
            emoji.into(),
            i64::from(!on).into(),
            at.into(),
        ],
    )
}

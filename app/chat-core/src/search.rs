//! Search in everything that is stored. It reads every text: SQLite's full text
//! index does not find a word of two characters, which most Chinese words are, and
//! made the file three times as large. 100,000 messages take a tenth of a second.
use phantomyard_chat_protocol::text::trim;

use crate::messages::{messages, After, Message, Place};
use crate::store::{Answer, Statement, Value};
use crate::{Change, Core, Outside};

const PAGE: i64 = 50;

/// What to look for. What is `None` or empty does not matter.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Search {
    /// Found as it stands, also inside a word, in capitals or not.
    pub words: String,
    pub chat: Option<String>,
    pub sender: Option<String>,
    /// From this moment until just before that one.
    pub time: Option<(i64, i64)>,
    pub kind: Option<Kind>,
    /// For "Show more": the place of the last result so far.
    pub before: Option<Place>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Also a film.
    Photo,
    File,
    Voice,
    Link,
}

macro_rules! matching {
    () => {
        r"(?2 IS NULL OR chat = ?2) AND (?3 IS NULL OR sender = ?3)
          AND written_at >= ?4 AND written_at < ?5
          AND (?6 IS NULL OR ?6 = CASE
              WHEN file IS NULL THEN
                  iif(text LIKE '%http://%' OR text LIKE '%https://%', 'link', '')
              WHEN json_extract(file, '$.mediaType') IN ('image', 'gif', 'video') THEN 'photo'
              WHEN json_extract(file, '$.mediaType') = 'voice' THEN 'voice'
              ELSE 'file' END)
          AND (?1 IS NULL OR coalesce(folded, text) LIKE ?1 ESCAPE '\')"
    };
}

impl Core {
    pub(crate) fn search(&mut self, search: Search, out: &mut Outside) {
        self.searches += 1;
        let words = trim(&search.words).to_lowercase();
        let filters = (&search.chat, &search.sender, search.time, search.kind);
        if words.is_empty() && filters == (&None, &None, None, None) {
            let (count, messages) = (0, Vec::new());
            return self.changes.push(Change::Found { count, messages });
        }
        let escaped = [r"\", "%", "_"].iter().fold(words.clone(), |text, sign| {
            text.replace(sign, &format!(r"\{sign}"))
        });
        let text = |text: Option<&str>| text.map_or(Value::Null, Value::from);
        let kind = search.kind.map(|kind| match kind {
            Kind::Photo => "photo",
            Kind::File => "file",
            Kind::Voice => "voice",
            Kind::Link => "link",
        });
        let (from, until) = search.time.unwrap_or((i64::MIN, i64::MAX));
        let filter = vec![
            text((!words.is_empty()).then_some(&format!("%{escaped}%"))),
            text(search.chat.as_deref()),
            text(search.sender.as_deref()),
            from.into(),
            until.into(),
            text(kind),
        ];
        let before = search.before.map_or((i64::MAX, String::new()), |place| {
            (place.written_at, place.id)
        });
        let mut page = filter.clone();
        page.extend([before.0.into(), (&*before.1).into(), PAGE.into()]);
        let batch = vec![
            Statement::new(
                concat!("SELECT count(*) FROM message WHERE ", matching!()),
                filter,
            ),
            Statement::new(
                concat!(
                    messages!(),
                    "WHERE m.id IN (SELECT id FROM message WHERE ",
                    matching!(),
                    " AND (written_at, id) < (?7, ?8) ORDER BY written_at DESC, id DESC LIMIT ?9)
                     ORDER BY m.written_at DESC, m.id DESC"
                ),
                page,
            ),
        ];
        self.submit(batch, After::Search(self.searches).into(), out);
    }

    pub(crate) fn found(&mut self, number: u64, answer: Answer) {
        // The person has typed on since.
        if number != self.searches {
            return;
        }
        let found = answer.and_then(|rows| {
            let messages = rows[1].iter().filter_map(|row| Message::read(&row.0).ok());
            let messages = messages.collect();
            let count = rows[0][0].integer(0)?;
            Ok(Change::Found { count, messages })
        });
        self.changes
            .push(found.unwrap_or_else(|error| Change::Failed(error.0)));
    }
}

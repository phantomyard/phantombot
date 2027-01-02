-- One file per account. Which rules each table serves is in ../README.md.
-- Times are milliseconds, except inside an `entry`, which is kept as it stands
-- in the sync record (app/behaviour/sync-format.md) with every unknown field.

CREATE TABLE account (
  only_row INTEGER PRIMARY KEY CHECK (only_row = 1),
  pubkey TEXT NOT NULL,
  device TEXT NOT NULL, -- random, names this device's own part of the catalog
  shows_activity INTEGER NOT NULL DEFAULT 1, -- the one switch of REL-075
  began INTEGER NOT NULL -- the first start on this device
) STRICT;

CREATE TABLE contact (
  id TEXT PRIMARY KEY, -- public key
  entry TEXT NOT NULL, -- a deleted contact stays, as a deleted entry
  -- The sync record has no place for these two.
  kind TEXT CHECK (kind IN ('phantom', 'human', 'provider')),
  name_typed INTEGER NOT NULL DEFAULT 0
) STRICT;

-- Groups and tasks. The entry says which of the two, and nothing else does.
CREATE TABLE group_chat (
  id TEXT PRIMARY KEY,
  entry TEXT NOT NULL, -- a deleted or left group stays, as a deleted entry
  facts TEXT NOT NULL DEFAULT '{}', -- the changes the entry is made from
  -- Made from them too: who was not in it, and who was admin, each with when.
  absent TEXT NOT NULL DEFAULT '[]',
  admins TEXT NOT NULL DEFAULT '[]'
) STRICT;

-- What people say about themselves, contacts or only members of a group.
CREATE TABLE profile (
  id TEXT PRIMARY KEY,
  at INTEGER NOT NULL, -- seconds, the date of the event
  name TEXT NOT NULL,
  phantom INTEGER NOT NULL
) STRICT;

-- A chat that is in the list. The id is the contact's key or the group's id.
-- NULL is "never set", 0 is "switched off on purpose".
CREATE TABLE chat (
  id TEXT PRIMARY KEY,
  muted_until INTEGER,
  -- For a direct chat only: a group has these two in its entry.
  pinned_at INTEGER,
  unread_mark_at INTEGER,
  draft TEXT
) STRICT;

CREATE TABLE message (
  id TEXT PRIMARY KEY, -- of the inner message: the same on every device
  chat TEXT NOT NULL,
  sender TEXT NOT NULL,
  written_at INTEGER NOT NULL,
  position INTEGER NOT NULL, -- to compare with a read position
  text TEXT NOT NULL,
  -- The text in small letters, only where SQLite cannot do that itself: it knows
  -- A to Z and nothing else.
  folded TEXT,
  file TEXT, -- address, key and facts, as JSON
  reply_to TEXT, -- a message id, perhaps of one that is not here yet
  edited_at INTEGER,
  -- NULL from others. -1 failed, 0 sending, 1 sent, 2 delivered, 3 read.
  state INTEGER,
  unread INTEGER NOT NULL DEFAULT 0,
  -- Of an older message for a new member: who sent it on, and when. It counts if they
  -- were admin then (GRP-044).
  given_by TEXT,
  given_at INTEGER
) STRICT;
CREATE INDEX message_order ON message (chat, written_at, id);
CREATE INDEX message_unread ON message (chat, position) WHERE unread = 1;
CREATE INDEX message_sending ON message (id) WHERE state = 0;
CREATE INDEX message_answer ON message (reply_to) WHERE reply_to IS NOT NULL;
CREATE INDEX message_given ON message (chat) WHERE given_by IS NOT NULL;

-- Nothing is stored for a chat that is not there or was deleted, also when that was
-- a moment ago or the write is one that failed before (MSG-046, DEL-005, DEL-020).
CREATE VIEW live (id) AS
  SELECT id FROM contact WHERE json_extract(entry, '$.deleted') IS NOT 1
  UNION ALL SELECT id FROM group_chat WHERE json_extract(entry, '$.deleted') IS NOT 1;
CREATE TRIGGER message_known BEFORE INSERT ON message
WHEN NOT EXISTS (SELECT 1 FROM live WHERE id = new.chat) BEGIN SELECT RAISE(IGNORE); END;

-- Who is in a live group, and everyone we know: those and the live contacts.
CREATE VIEW member (chat, id) AS
  SELECT group_chat.id, value FROM group_chat, json_each(entry, '$.data.members')
  WHERE json_extract(entry, '$.deleted') IS NOT 1;
CREATE VIEW known (id) AS SELECT id FROM live UNION ALL SELECT id FROM member;
CREATE TRIGGER profile_known BEFORE INSERT ON profile
WHEN NOT EXISTS (SELECT 1 FROM known WHERE id = new.id) BEGIN SELECT RAISE(IGNORE); END;
-- Every change of a contact or a group is written as a whole new row.
-- News may come later that says they never went, so what waits for a member who went stays.
-- Only the views leave it out: `awaits`, `older_ready`, and what reads `outgoing`.
CREATE TRIGGER contact_written AFTER INSERT ON contact BEGIN
  DELETE FROM profile WHERE id = new.id AND NOT EXISTS (SELECT 1 FROM known WHERE id = new.id);
  DELETE FROM outside WHERE new.id IN (sender, given_by) AND new.entry ->> '$.deleted';
  UPDATE early SET kept_since = NULL WHERE sender = new.id AND sender IN (SELECT id FROM known);
END;
CREATE TRIGGER group_written AFTER INSERT ON group_chat BEGIN
  DELETE FROM profile WHERE id NOT IN (SELECT id FROM known);
  -- If they go a second time, that gets its own time.
  UPDATE early SET kept_since = NULL
  WHERE kept_since IS NOT NULL AND sender IN (SELECT id FROM known);
  UPDATE outgoing SET kept_since = NULL
  WHERE kept_since IS NOT NULL AND number NOT IN (SELECT number FROM outgoing_stuck);
  UPDATE older SET kept_since = NULL WHERE kept_since IS NOT NULL AND chat = new.id
    AND EXISTS (SELECT 1 FROM older_due AS due WHERE due.chat = new.id
      AND due.reader = older.reader AND due.message = older.message);
END;
CREATE TRIGGER group_gone AFTER INSERT ON group_chat WHEN new.entry ->> '$.deleted' BEGIN
  -- Who went from another group may turn out to be in it.
  DELETE FROM early WHERE what = 'tick' AND sender NOT IN (SELECT id FROM known)
    AND sender NOT IN (SELECT who FROM away);
  DELETE FROM older WHERE chat = new.id;
END;

-- When somebody was not in a group: from `since` until just before `until`.
CREATE VIEW away (chat, who, since, until) AS
  SELECT group_chat.id, value ->> 0, value ->> 1, value ->> 2 FROM group_chat, json_each(absent);
-- And when somebody was admin.
CREATE VIEW reign (chat, who, since, until) AS
  SELECT group_chat.id, value ->> 0, value ->> 1, value ->> 2 FROM group_chat, json_each(admins);
CREATE VIEW own_reign (chat, since, until) AS
  SELECT chat, since, until FROM reign WHERE who = (SELECT pubkey FROM account);
-- What was written by somebody who was away then, or sent on by somebody who was not
-- admin, or so it seems now: an older change to the group may still come, and then it goes
-- back to `message`. Nothing of it is shown, counted or found. Each time that it was sent on has a
-- row: the one in `message` may turn out to be from who was not admin then, and another not.
CREATE TABLE outside (
  id TEXT NOT NULL,
  chat TEXT NOT NULL,
  sender TEXT NOT NULL,
  written_at INTEGER NOT NULL,
  position INTEGER NOT NULL,
  text TEXT NOT NULL,
  folded TEXT,
  file TEXT,
  reply_to TEXT,
  edited_at INTEGER,
  state INTEGER,
  unread INTEGER NOT NULL,
  given_by TEXT,
  given_at INTEGER,
  kept_since INTEGER -- set at the next start of the app
) STRICT;
CREATE INDEX outside_chat ON outside (chat);
CREATE UNIQUE INDEX outside_copy ON outside (id, coalesce(given_by || given_at, ''));
CREATE TRIGGER message_outside BEFORE INSERT ON message
WHEN EXISTS (SELECT 1 FROM away WHERE chat = new.chat AND who = new.sender
    AND new.written_at >= since AND new.written_at < until)
  OR new.given_by IS NOT NULL AND NOT EXISTS (SELECT 1 FROM reign WHERE chat = new.chat
    AND who = new.given_by AND new.given_at >= since AND new.given_at < until)
BEGIN
  INSERT INTO outside (id, chat, sender, written_at, position, text, folded, file,
    reply_to, edited_at, state, unread, given_by, given_at)
  VALUES (new.id, new.chat, new.sender, new.written_at, new.position, new.text, new.folded,
    new.file, new.reply_to, new.edited_at, new.state, new.unread, new.given_by, new.given_at);
  SELECT RAISE(IGNORE);
END;
-- With the same date, but it was edited since.
CREATE TRIGGER outside_again BEFORE INSERT ON outside WHEN EXISTS (SELECT 1 FROM outside
  WHERE id = new.id AND coalesce(given_by || given_at, '') = coalesce(new.given_by || new.given_at, ''))
BEGIN
  UPDATE outside SET text = new.text, folded = new.folded, edited_at = new.edited_at
  WHERE id = new.id AND given_by = new.given_by AND given_at = new.given_at AND chat = new.chat
    AND new.edited_at > coalesce(edited_at, 0);
  SELECT RAISE(IGNORE);
END;
-- A few are kept, however often somebody sends it.
CREATE TRIGGER outside_full AFTER INSERT ON outside WHEN new.given_by IS NOT NULL BEGIN
  DELETE FROM outside WHERE id = new.id AND given_by = new.given_by AND given_at < (
    SELECT given_at FROM outside WHERE id = new.id AND given_by = new.given_by
    ORDER BY given_at DESC LIMIT 1 OFFSET 9);
END;
CREATE TRIGGER outside_known BEFORE INSERT ON outside
WHEN EXISTS (SELECT 1 FROM contact WHERE id IN (new.sender, new.given_by) AND entry ->> '$.deleted')
BEGIN SELECT RAISE(IGNORE); END;
-- What comes from the writer takes the place of what somebody else sent in their name,
-- wherever that is. Ticks and edits are still in `early` for it. It has to run before
-- `message_outside`, and does because it stands below it.
CREATE TRIGGER message_first_hand BEFORE INSERT ON message WHEN new.given_by IS NULL BEGIN
  -- The writer changed it before we were invited, and only who was admin told us. It waits with the
  -- date of the text, so that each edit by the writer is later.
  INSERT INTO early (message, what, sender, rank, text, folded, chat)
  SELECT id, 'edit', sender, new.written_at, text, folded, chat FROM message
  WHERE id = new.id AND chat = new.chat AND sender = new.sender AND given_by IS NOT NULL AND edited_at IS NOT NULL
    AND new.written_at < (SELECT min(value ->> 'at') FROM group_chat, json_each(facts, '$.list')
      WHERE group_chat.id = new.chat AND value ->> 'type' = 'group_create')
  ON CONFLICT DO NOTHING;
  DELETE FROM message WHERE id = new.id AND given_by IS NOT NULL;
END;
CREATE TRIGGER message_own AFTER INSERT ON message WHEN new.given_by IS NULL BEGIN
  DELETE FROM outside WHERE id = new.id AND given_by IS NOT NULL;
END;
-- The id of what was sent on is only what the sender says, and may be that of a message in
-- another chat. So it takes the place of none. This too has to run before `message_outside`.
CREATE TRIGGER message_given BEFORE INSERT ON message WHEN new.given_by IS NOT NULL
  AND (EXISTS (SELECT 1 FROM message WHERE id = new.id)
    OR EXISTS (SELECT 1 FROM outside WHERE id = new.id AND chat != new.chat))
BEGIN
  INSERT INTO outside (id, chat, sender, written_at, position, text, folded, file,
    reply_to, edited_at, state, unread, given_by, given_at)
  SELECT new.id, new.chat, new.sender, new.written_at, new.position, new.text, new.folded,
    new.file, new.reply_to, new.edited_at, new.state, new.unread, new.given_by, new.given_at
  WHERE EXISTS (SELECT 1 FROM message WHERE id = new.id AND chat = new.chat AND given_by IS NOT NULL);
  -- From earlier, and edited later: an admin may not have known of the edit.
  UPDATE message SET text = new.text, folded = new.folded, edited_at = new.edited_at
  WHERE id = new.id AND chat = new.chat AND given_by IS NOT NULL
    AND new.edited_at > coalesce(edited_at, 0) AND EXISTS (SELECT 1 FROM reign WHERE chat = new.chat
      AND who = new.given_by AND new.given_at >= since AND new.given_at < until);
  -- The writer's own copy stays as it is. It only has to outlast a removal that we hear later.
  UPDATE message SET given_at = max(coalesce(given_at, 0), new.given_at)
  WHERE id = new.id AND chat = new.chat AND given_by IS NULL;
  SELECT RAISE(IGNORE);
END;
-- The last one that counts takes the place of the other: we may turn out to have been out between
-- the two times. This has to run before `message_given`.
CREATE TRIGGER message_given_last BEFORE INSERT ON message WHEN EXISTS (SELECT 1 FROM message
    WHERE id = new.id AND chat = new.chat AND given_by IS NOT NULL
      AND (given_at, given_by) <= (new.given_at, new.given_by))
  AND EXISTS (SELECT 1 FROM reign WHERE chat = new.chat
    AND who = new.given_by AND new.given_at >= since AND new.given_at < until)
BEGIN
  -- If the new one is there, `sort_out` is just taking it back, looks for its row, and deletes it then.
  INSERT INTO outside (id, chat, sender, written_at, position, text, folded, file,
    reply_to, edited_at, state, unread, given_by, given_at)
  SELECT id, chat, sender, written_at, position, text, folded, file,
    reply_to, edited_at, state, unread, given_by, given_at FROM message
  WHERE id = new.id AND (given_at, given_by) != (new.given_at, new.given_by);
  -- It may have been edited by somebody who did not know us: then it may be a later admin who
  -- says so.
  UPDATE message SET given_by = new.given_by, given_at = new.given_at, text = iif(is_newer, new.text, text),
    folded = iif(is_newer, new.folded, folded), edited_at = iif(is_newer, new.edited_at, edited_at)
  FROM (SELECT coalesce(new.edited_at, 0) >= coalesce(edited_at, 0) + (given_by != new.given_by)
    AS is_newer FROM message WHERE id = new.id)
  WHERE id = new.id;
  SELECT RAISE(IGNORE);
END;

-- The members who have to confirm an own message in a group. When all have, the
-- message is delivered and the rows go.
CREATE TABLE unconfirmed (
  message TEXT NOT NULL,
  reader TEXT NOT NULL,
  has INTEGER NOT NULL,
  PRIMARY KEY (message, reader)
) STRICT, WITHOUT ROWID;
CREATE INDEX unconfirmed_reader ON unconfirmed (reader);
CREATE TRIGGER unconfirmed_member BEFORE INSERT ON unconfirmed
WHEN NOT EXISTS (SELECT 1 FROM message JOIN member USING (chat)
    WHERE message.id = new.message AND member.id = new.reader)
  AND NOT EXISTS (SELECT 1 FROM message JOIN away USING (chat)
    WHERE message.id = new.message AND who = new.reader)
BEGIN SELECT RAISE(IGNORE); END;
-- Who still has to confirm it, of those who are members now.
CREATE VIEW awaits (message, reader) AS
  SELECT message.id, reader FROM unconfirmed JOIN message ON message.id = unconfirmed.message
  JOIN member ON member.chat = message.chat AND member.id = reader WHERE has = 0;

-- Ticks, edits and deletes of a message that is not here yet, or only as somebody else
-- sent it on: then an edit is carried out, and stays for the writer's own copy. One row
-- for each sender, because only the message itself will say whose tick or edit counts. A
-- delete stays: it keeps the message out.
CREATE TABLE early (
  message TEXT NOT NULL,
  what TEXT NOT NULL CHECK (what IN ('tick', 'edit', 'delete')),
  sender TEXT NOT NULL,
  chat TEXT NOT NULL, -- where it was sent: an edit or delete counts only there
  -- The highest wins: the state, or the time of the edit. Of a delete: 1 if it counts
  -- whoever wrote the message, and in a group its time, for it counts also if they were
  -- admin then.
  rank INTEGER NOT NULL,
  text TEXT, -- of a delete in a group: who was told, as in `deleted`
  folded TEXT,
  kept_since INTEGER -- as in `outside`: a tick by somebody whom we do not know now
) STRICT;
-- But each delete has its own: the last may turn out to be from who was not admin then.
CREATE UNIQUE INDEX early_one ON early (message, chat, what, sender, iif(what = 'delete', rank, 0));

CREATE TRIGGER message_edited AFTER INSERT ON message BEGIN
  UPDATE message SET text = early.text, folded = early.folded, edited_at = rank FROM early
  WHERE message.id = new.id AND early.message = new.id AND what = 'edit'
    AND early.chat = new.chat AND early.sender = new.sender AND rank <= written_at + 172800000
    AND (edited_at IS NULL OR edited_at < rank);
  DELETE FROM early WHERE message = new.id AND what = 'edit' AND new.given_by IS NULL;
END;

-- The words of a message after an edit that counts: by its writer, or as the admin of that time
-- sent it on.
CREATE VIEW edited (id, chat, sender, is_own, text, folded, at) AS
  SELECT message, chat, sender, 1, text, folded, rank FROM early WHERE what = 'edit'
  UNION ALL SELECT id, chat, sender, 0, text, folded, edited_at FROM message
    WHERE given_by IS NOT NULL AND edited_at IS NOT NULL
  UNION ALL SELECT id, outside.chat, sender, 0, text, folded, edited_at FROM outside
    JOIN reign ON reign.chat = outside.chat AND who = given_by AND given_at >= since AND given_at < until
    WHERE edited_at IS NOT NULL;

CREATE INDEX early_chat ON early (chat);
CREATE INDEX early_ticks ON early (sender) WHERE what = 'tick';
CREATE INDEX early_kept ON early (sender, kept_since) WHERE kept_since IS NOT NULL;
CREATE VIEW deleted_by_admin (message, chat, at, who, told) AS
  SELECT message, early.chat, rank, sender, text FROM early JOIN reign ON reign.chat = early.chat
    AND who = sender AND rank >= since AND rank < until WHERE what = 'delete';

-- May be here before its message. One that was taken back stays, so that an older
-- copy does not bring it back.
CREATE TABLE reaction (
  message TEXT NOT NULL,
  sender TEXT NOT NULL,
  emoji TEXT NOT NULL,
  chat TEXT NOT NULL, -- where it was made; it counts only if the message is there too
  at INTEGER NOT NULL,
  removed INTEGER NOT NULL,
  PRIMARY KEY (message, chat, sender, emoji, at)
) STRICT, WITHOUT ROWID;
-- The last one counts that was made while they were in the group, and news may come about that.
-- So a few are kept.
CREATE TRIGGER reaction_made AFTER INSERT ON reaction BEGIN
  DELETE FROM reaction WHERE message = new.message AND chat = new.chat AND sender = new.sender
    AND emoji = new.emoji AND at < (SELECT at FROM reaction WHERE message = new.message
      AND chat = new.chat AND sender = new.sender AND emoji = new.emoji
      ORDER BY at DESC LIMIT 1 OFFSET 9);
END;

CREATE INDEX reaction_chat ON reaction (chat);
CREATE TRIGGER reaction_known BEFORE INSERT ON reaction
WHEN NOT EXISTS (SELECT 1 FROM live WHERE id = new.chat) BEGIN SELECT RAISE(IGNORE); END;
-- A tick may be from a member of a group who is no contact.
CREATE TRIGGER early_known BEFORE INSERT ON early
WHEN NOT EXISTS (SELECT 1 FROM live WHERE id = new.chat)
  AND NOT (new.what = 'tick' AND EXISTS (SELECT 1 FROM known WHERE id = new.chat))
BEGIN SELECT RAISE(IGNORE); END;

-- Kept for ever. Deleting a chat adds the chat and each of its messages.
CREATE TABLE deleted (
  what TEXT NOT NULL CHECK (what IN ('chat', 'message')),
  id TEXT NOT NULL,
  chat TEXT NOT NULL DEFAULT '', -- of a message: in another chat this says nothing
  at INTEGER NOT NULL,
  -- Who deleted it, if they could only as the admin of that time. The row goes if they turn
  -- out not to have been, and comes back if they were.
  by TEXT,
  -- Who wrote it, who deleted it and when, and a list of who was told, by them or by us. No list
  -- if they do not say so, if it is only for us, or after 30 days.
  writer TEXT,
  maker TEXT,
  made INTEGER,
  told TEXT,
  PRIMARY KEY (what, id, chat)
) STRICT, WITHOUT ROWID;
CREATE INDEX deleted_by ON deleted (chat) WHERE by IS NOT NULL;
CREATE INDEX deleted_told ON deleted (chat) WHERE told IS NOT NULL;
-- Whoever deletes does not have to think of these.
CREATE TRIGGER deleted_message AFTER INSERT ON deleted WHEN new.what = 'message' BEGIN
  DELETE FROM message WHERE id = new.id;
  DELETE FROM early WHERE message = new.id AND (chat = new.chat OR what = 'tick' AND EXISTS (
      SELECT 1 FROM member WHERE chat = new.chat AND id = sender))
    AND (what != 'delete' OR new.by IS NULL);
  DELETE FROM reaction WHERE message = new.id AND chat = new.chat;
  DELETE FROM older WHERE message = new.id AND chat = new.chat;
  DELETE FROM unconfirmed WHERE message = new.id;
  DELETE FROM outgoing WHERE about = new.id;
  DELETE FROM outside WHERE id = new.id;
END;

-- Apart from the chat, because it can arrive before the chat does. `chat` is the
-- chat's own id, the same as chat.id and message.chat. The read-state record has
-- other keys ("low:high", "group:<id>"): part 5 converts them where it reads and
-- writes that record.
CREATE TABLE read_position (
  chat TEXT PRIMARY KEY,
  position INTEGER NOT NULL, -- the furthest on any device
  elsewhere INTEGER NOT NULL DEFAULT 0 -- the furthest another device reported
) STRICT;

-- Folders, their chats and order, and the archive: one row per catalog key.
CREATE TABLE catalog (
  key TEXT PRIMARY KEY,
  entry TEXT NOT NULL
) STRICT;

-- What no relay has confirmed yet, per reader, without its envelope: every
-- attempt makes a new one. And a message in a direct chat until the other device has it, or
-- it was repeated often enough (MSG-022).
CREATE TABLE outgoing (
  number INTEGER PRIMARY KEY,
  id TEXT NOT NULL,
  reader TEXT NOT NULL,
  event TEXT NOT NULL,
  about TEXT NOT NULL, -- the message it is, changes or confirms, or nothing
  kept_since INTEGER, -- as in `outside`, if it cannot go
  UNIQUE (id, reader)
) STRICT;
CREATE INDEX outgoing_about ON outgoing (about);
-- What waits for somebody who is not in the group now.
CREATE VIEW outgoing_stuck (number) AS
  SELECT number FROM outgoing JOIN message AS m ON m.id = about WHERE length(m.chat) != 64
    AND NOT EXISTS (SELECT 1 FROM member WHERE chat = m.chat AND id = reader);
CREATE TRIGGER message_has AFTER UPDATE OF state ON message WHEN new.state >= 2 BEGIN
  DELETE FROM outgoing WHERE id = new.id AND reader = new.chat;
END;
-- While a message is in `outside`, what waits about it stays here and is not sent. When
-- it goes from there for good, and not back to `message`, that goes too.
CREATE TRIGGER outside_gone AFTER DELETE ON outside
WHEN NOT EXISTS (SELECT 1 FROM message WHERE id = old.id)
  AND NOT EXISTS (SELECT 1 FROM outside WHERE id = old.id) BEGIN
  DELETE FROM outgoing WHERE about = old.id;
  DELETE FROM older WHERE message = old.id AND chat = old.chat;
  DELETE FROM unconfirmed WHERE message = old.id;
END;

-- The older messages that a new member still has to get from us (GRP-043), and the deletes
-- that somebody missed: then the message is in `deleted`. Never the text:
-- that is read from `message` when it goes out. So what was deleted or is out of sight by
-- then does not go, and what comes back does.
CREATE TABLE older (
  -- Whatever is noted anew gets another one. So a late yes to a text counts for that, and not for
  -- a change or a delete that came since.
  number INTEGER PRIMARY KEY AUTOINCREMENT,
  chat TEXT NOT NULL,
  reader TEXT NOT NULL,
  message TEXT NOT NULL,
  -- When they were added, or we saw that they miss it: the date of what is sent. 0 if its
  -- writer sent it to them, and we do not know them yet.
  at INTEGER NOT NULL,
  kept_since INTEGER, -- as in `outside`, if it cannot go to them
  UNIQUE (chat, reader, message)
) STRICT;
CREATE INDEX older_message ON older (message);
-- To whom they can go: to who has not been out since, and if we were admin at that time. Every
-- member notes what somebody misses, because they may turn out to be admin.
CREATE VIEW older_due (number, chat, reader, at, message) AS
  SELECT number, older.chat, reader, at, message FROM older
  JOIN member ON member.chat = older.chat AND member.id = reader WHERE at > 0
    AND NOT EXISTS (SELECT 1 FROM away WHERE away.chat = older.chat AND who = reader AND until > at)
    AND EXISTS (SELECT 1 FROM own_reign AS own WHERE own.chat = older.chat
      AND at >= since AND at < until);
-- A message that was deleted, and they may not know it.
CREATE VIEW deletes_ready (number, chat, reader, at, id) AS
  SELECT due.number, due.chat, reader, due.at, message FROM older_due AS due
  JOIN deleted ON what = 'message' AND deleted.id = message AND deleted.chat = due.chat;
-- And which of them can go now. An own message
-- that failed goes when it is sent: nobody has it. One that is too large for any envelope (it is
-- a text in a text in a text there) can only be from somebody else's program. It goes when it
-- is edited to a shorter one. (Without the `|| ''` SQLite does not quote twice.)
CREATE VIEW older_ready (number, chat, reader, at, id, sender, text, written_at, reply_to, edited_at) AS
  SELECT due.number, due.chat, reader, at, m.id, sender, text, written_at, reply_to, edited_at
  FROM older_due AS due JOIN message AS m ON m.id = due.message AND m.chat = due.chat
  WHERE (state IS NULL OR state >= 0) AND length(CAST(text AS BLOB)) <= 32768
    AND length(CAST(json_quote(json_quote(json_quote(text) || '') || '') AS BLOB)) <= 39000;

-- Envelopes that need no second look.
CREATE TABLE handled (event TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

-- Whole envelopes that could not be read yet: from someone who is no contact, or of
-- a kind that this version does not know. A relay may not have them any more later.
-- `spare` ones go first when it is full: no key opens them, or they are dated ahead.
CREATE TABLE unread (
  number INTEGER PRIMARY KEY,
  id TEXT NOT NULL UNIQUE,
  spare INTEGER NOT NULL,
  chat TEXT, -- that it waits for, if it could be opened
  control_by TEXT, -- who sent it, if it changes a group
  bytes INTEGER NOT NULL AS (length(CAST(event AS BLOB))) STORED,
  event TEXT NOT NULL
) STRICT;
CREATE INDEX unread_size ON unread (spare, number, bytes);
CREATE INDEX unread_chat ON unread (chat, number);
CREATE INDEX unread_control ON unread (control_by) WHERE control_by IS NOT NULL;
CREATE TRIGGER was_read AFTER INSERT ON handled BEGIN
  DELETE FROM unread WHERE id = new.event;
END;

-- How far everything on a relay is in, in seconds, and how far back a look that
-- was not finished has come.
CREATE TABLE relay (
  url TEXT PRIMARY KEY,
  reached INTEGER, -- looks have come to here, past the seconds in `full`
  full TEXT NOT NULL, -- a list: more envelopes than the relay gives at once
  given_up INTEGER, -- the first that there was no room for in that list
  complete INTEGER -- all that reached the relay before this moment
    AS (min(reached, coalesce(json_extract(full, '$[0]'), reached), coalesce(given_up, reached))),
  look_started INTEGER,
  look_until INTEGER
) STRICT;

-- The last good list, and the one that came with the app at that time.
CREATE TABLE relay_list (
  shipped TEXT PRIMARY KEY,
  relays TEXT NOT NULL
) STRICT;

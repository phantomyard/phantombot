-- One file per account. Which rules each table serves is in ../README.md.
-- Times are milliseconds, except inside an `entry`, which is kept as it stands
-- in the sync record (app/behaviour/sync-format.md) with every unknown field.

CREATE TABLE account (
  only_row INTEGER PRIMARY KEY CHECK (only_row = 1),
  pubkey TEXT NOT NULL,
  device TEXT NOT NULL -- random, names this device's own part of the catalog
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
  entry TEXT NOT NULL -- a deleted or left group stays, as a deleted entry
) STRICT;

-- A chat that is in the list. The id is the contact's key or the group's id.
-- NULL is "never set", 0 is "switched off on purpose".
CREATE TABLE chat (
  id TEXT PRIMARY KEY,
  muted_at INTEGER,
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
  file TEXT, -- address, key and facts, as JSON
  reply_to TEXT, -- a message id, perhaps of one that is not here yet
  edited_at INTEGER,
  -- NULL from others. -1 failed, 0 sending, 1 sent, 2 delivered, 3 read.
  state INTEGER,
  unread INTEGER NOT NULL DEFAULT 0
) STRICT;
CREATE INDEX message_order ON message (chat, written_at, id);
CREATE INDEX message_unread ON message (chat, position) WHERE unread = 1;

-- Kept for ever. Deleting a chat adds the chat and each of its messages.
CREATE TABLE deleted (
  what TEXT NOT NULL CHECK (what IN ('chat', 'message')),
  id TEXT NOT NULL,
  at INTEGER NOT NULL,
  PRIMARY KEY (what, id)
) STRICT, WITHOUT ROWID;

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
-- attempt makes a new one.
CREATE TABLE outgoing (
  number INTEGER PRIMARY KEY,
  id TEXT NOT NULL,
  reader TEXT NOT NULL,
  event TEXT NOT NULL,
  UNIQUE (id, reader)
) STRICT;

-- Envelopes that need no second look.
CREATE TABLE handled (event TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

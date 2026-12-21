
CREATE TABLE IF NOT EXISTS meta (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
);

CREATE VIRTUAL TABLE IF NOT EXISTS notes USING fts5(
  path UNINDEXED,
  scope UNINDEXED,
  type,
  title,
  tags,
  aliases,
  headings,
  body,
  tokenize = 'porter unicode61'
);

CREATE TABLE IF NOT EXISTS files (
  path        TEXT PRIMARY KEY,
  scope       TEXT NOT NULL,
  mtime_ms    INTEGER NOT NULL,
  size        INTEGER NOT NULL,
  title       TEXT NOT NULL DEFAULT '',
  aliases     TEXT NOT NULL DEFAULT '',
  indexed_at  TEXT NOT NULL,
  -- 1 when the text was supplied from a table instead of read from disk.
  -- Virtual rows are exempt from the "not on disk any more" deletion sweep,
  -- and are the source of their own embedding text.
  virtual     INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_files_scope ON files(scope);

CREATE TABLE IF NOT EXISTS note_links (
  src_path     TEXT NOT NULL,
  target_raw   TEXT NOT NULL,
  kind         TEXT NOT NULL,
  target_path  TEXT
);
CREATE INDEX IF NOT EXISTS idx_note_links_src ON note_links(src_path);
CREATE INDEX IF NOT EXISTS idx_note_links_target ON note_links(target_path);

CREATE TABLE IF NOT EXISTS note_embeddings (
  path         TEXT NOT NULL,
  chunk_idx    INTEGER NOT NULL,
  vec          BLOB NOT NULL,
  text_sha     TEXT NOT NULL,
  space_fingerprint TEXT,
  embedded_at  TEXT NOT NULL,
  PRIMARY KEY (path, chunk_idx)
);
CREATE INDEX IF NOT EXISTS idx_note_embeddings_sha ON note_embeddings(text_sha);

CREATE VIRTUAL TABLE IF NOT EXISTS turn_docs USING fts5(
  path UNINDEXED,
  persona UNINDEXED,
  conversation UNINDEXED,
  role UNINDEXED,
  turn_id UNINDEXED,
  source UNINDEXED,
  audience UNINDEXED,
  origin UNINDEXED,
  content,
  tokenize = 'porter unicode61'
);

CREATE TABLE IF NOT EXISTS turn_embeddings (
  path         TEXT PRIMARY KEY,
  vec          BLOB NOT NULL,
  text_sha     TEXT NOT NULL,
  space_fingerprint TEXT,
  embedded_at  TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_turn_embeddings_sha ON turn_embeddings(text_sha);

CREATE TABLE IF NOT EXISTS turn_index_state (
  persona            TEXT NOT NULL,
  conversation       TEXT NOT NULL,
  last_turn_id       INTEGER NOT NULL,
  user_turns_indexed INTEGER NOT NULL,
  indexed_at         TEXT NOT NULL,
  PRIMARY KEY (persona, conversation)
);

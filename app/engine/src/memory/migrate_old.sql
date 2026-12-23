-- The tables as the first releases created them (test fixture).
CREATE TABLE turns (
  id INTEGER PRIMARY KEY AUTOINCREMENT, persona TEXT NOT NULL, conversation TEXT NOT NULL,
  role TEXT NOT NULL CHECK (role IN ('user','assistant')), text TEXT NOT NULL, created_at TEXT NOT NULL);
CREATE INDEX idx_turns_persona_conv_time ON turns (persona, conversation, created_at);
INSERT INTO turns (persona, conversation, role, text, created_at) VALUES
  ('a', 'c1', 'user', 'hi', '2026-01-01'),
  ('a', 'c1', 'assistant', '[notification] done', '2026-01-01'),
  ('a', 'tick:1', 'user', 'check', '2026-01-01'),
  ('a', 'system:nightly', 'assistant', 'ok', '2026-01-01');
CREATE TABLE durable_facts (
  id INTEGER PRIMARY KEY AUTOINCREMENT, persona TEXT NOT NULL, conversation TEXT NOT NULL,
  fact TEXT NOT NULL, fact_norm TEXT NOT NULL, confidence REAL NOT NULL DEFAULT 0.5,
  source_turn_id INTEGER, created_at TEXT NOT NULL, last_seen_at TEXT NOT NULL,
  UNIQUE (persona, conversation, fact_norm));
CREATE INDEX idx_durable_facts_rank ON durable_facts (persona, conversation, confidence DESC);
INSERT INTO durable_facts (persona, conversation, fact, fact_norm, confidence, source_turn_id, created_at, last_seen_at) VALUES
  ('a', 'c2', 'Likes tea', 'likes tea', 0.9, 3, '2026-02-01', '2026-02-01'),
  ('a', 'c1', 'likes tea', 'likes tea', 0.4, 1, '2026-01-01', '2026-03-01'),
  ('b', 'c1', 'likes tea', 'likes tea', 0.5, NULL, '2026-01-01', '2026-01-01');
CREATE TABLE durable_fact_extract_requests (
  persona TEXT NOT NULL, conversation TEXT NOT NULL, requested_at TEXT NOT NULL,
  PRIMARY KEY (persona, conversation));
INSERT INTO durable_fact_extract_requests VALUES ('a', 'c1', '2026-01-01');
CREATE TABLE tasks (
  id INTEGER PRIMARY KEY AUTOINCREMENT, persona TEXT NOT NULL, description TEXT NOT NULL,
  schedule TEXT NOT NULL, prompt TEXT NOT NULL, created_at TEXT NOT NULL, last_run_at TEXT,
  next_run_at TEXT NOT NULL, run_count INTEGER NOT NULL DEFAULT 0, next_review_at TEXT NOT NULL,
  review_count INTEGER NOT NULL DEFAULT 0, active INTEGER NOT NULL DEFAULT 1);
INSERT INTO tasks (persona, description, schedule, prompt, created_at, next_run_at, next_review_at) VALUES
  ('a', 'd', '0 * * * *', 'p', '2026-01-01T00:00:00.000Z', '2026-01-01T01:00:00.000Z', '2026-01-02T00:00:00.000Z');

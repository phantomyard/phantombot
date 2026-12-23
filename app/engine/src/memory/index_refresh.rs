//! Refresh a persona's search index in CODE (src/lib/indexRefresh.ts).
//!
//! Two passes over memory/ + kb/: fill the SQLite FTS5 table from any file
//! whose mtime moved, then embed the chunks whose text sha changed. Nothing
//! else in the system does this — a KB note written by the nightly is
//! invisible to `memory search` until it runs.
//!
//! This used to be a line inside the nightly's KB PROMPT
//! ("run `phantombot memory index --rebuild` at the end"), i.e. deterministic
//! work behind a probabilistic trigger: if the model forgot, or the turn died,
//! the index silently lagged a day. Two wins from moving it here:
//!
//!   - it is guaranteed to run, exactly once, AFTER both concurrent stages
//!     have joined — which is precisely the write/index race that made the
//!     stages unsafe to parallelise; and
//!   - it uses `refreshStale`, not `rebuild`. `rebuild` drops the tables and
//!     re-embeds EVERY file with force, which on a mature persona means
//!     re-embedding hundreds of unchanged daily files every single night.

use super::config::Embeddings;
use super::embed_job::{run_embed_job, ConfigEmbedder, RunEmbedJobInput};
use super::index_write;
use std::path::Path;

/// The slice of `Config` (`src/config.ts`) this refresh reads. The TypeScript
/// `Config` also reaches `defaultEmbedder` / `documentChunkChars`; both are
/// derived from the embeddings block alone.
pub struct RefreshPersonaIndexInput<'a> {
    pub embeddings: &'a Embeddings,
    /// Persona working directory (contains memory/ and kb/).
    pub persona_dir: &'a Path,
    /// Path to the persona's index db.
    pub index_path: &'a Path,
    /// Skip the embedding pass (FTS only).
    pub no_embed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RefreshPersonaIndexResult {
    pub indexed: i64,
    pub removed: i64,
    pub embedded: i64,
    pub embed_failed: i64,
    /// Non-fatal failure message, if the refresh could not complete.
    pub error: Option<String>,
}

/// Never throws: a failed index refresh must not fail the work that produced
/// the files. The error is logged and returned for the caller to report.
pub fn refresh_persona_index(input: &RefreshPersonaIndexInput<'_>) -> RefreshPersonaIndexResult {
    let mut result = RefreshPersonaIndexResult::default();
    let attempt = (|| -> Result<(), String> {
        let ix = index_write::open(input.index_path).map_err(|e| e.to_string())?;
        let fts = ix
            .refresh_stale(input.persona_dir, false)
            .map_err(|e| e.to_string())?;
        result.indexed = fts.indexed as i64;
        result.removed = fts.removed as i64;

        if input.no_embed {
            return Ok(());
        }
        // Keyword-only installs: valid, not a fault.
        let Some(embedder) = ConfigEmbedder::new(input.embeddings) else {
            return Ok(());
        };
        let max_chunk_chars = input
            .embeddings
            .document_chunk_chars()
            .unwrap_or(super::config::DEFAULT_GEMINI_MAX_CHUNK_CHARS);
        let r = run_embed_job(RunEmbedJobInput {
            persona_dir: input.persona_dir,
            index: &ix,
            embedder: &embedder,
            max_chunk_chars,
            force: false,
            space: embedder.space.as_ref(),
            on_progress: None,
        })?;
        result.embedded = r.embedded;
        result.embed_failed = r.failed;
        Ok(())
    })();

    if let Err(error) = attempt {
        result.error = Some(error.clone());
        crate::log::warn(
            "index refresh failed (non-fatal)",
            &[("error", serde_json::json!(error))],
        );
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::config::{Embeddings, DEFAULT_GEMINI_MAX_CHUNK_CHARS};
    use std::fs;
    use std::time::{Duration, SystemTime};

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "phantombot-ixref-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(dir.join("persona/memory")).unwrap();
        fs::create_dir_all(dir.join("persona/kb/concepts")).unwrap();
        dir
    }

    #[test]
    fn indexes_memory_and_kb_files() {
        let work = temp_dir("index");
        let persona = work.join("persona");
        fs::write(
            persona.join("memory/2026-05-01.md"),
            "a decision about proxies",
        )
        .unwrap();
        fs::write(persona.join("kb/concepts/proxy.md"), "# Proxy\nnotes").unwrap();
        let r = refresh_persona_index(&RefreshPersonaIndexInput {
            embeddings: &Embeddings::None,
            persona_dir: &persona,
            index_path: &work.join("index.sqlite"),
            no_embed: false,
        });
        assert_eq!(r.error, None);
        assert_eq!(r.indexed, 2);
        let _ = fs::remove_dir_all(&work);
    }

    // refreshStale, not rebuild: `rebuild` drops the tables and re-embeds every
    // file with force on every run — hundreds of unchanged dailies a night.
    #[test]
    fn a_second_call_re_indexes_nothing_when_no_file_changed() {
        let work = temp_dir("second");
        let persona = work.join("persona");
        fs::write(persona.join("memory/2026-05-01.md"), "x").unwrap();
        let input = RefreshPersonaIndexInput {
            embeddings: &Embeddings::None,
            persona_dir: &persona,
            index_path: &work.join("index.sqlite"),
            no_embed: false,
        };
        refresh_persona_index(&input);
        let second = refresh_persona_index(&input);
        assert_eq!(second.indexed, 0);
        assert_eq!(second.error, None);
        let _ = fs::remove_dir_all(&work);
    }

    #[test]
    fn a_changed_file_is_picked_up_on_the_next_call() {
        let work = temp_dir("changed");
        let persona = work.join("persona");
        let p = persona.join("memory/2026-05-01.md");
        fs::write(&p, "x").unwrap();
        let input = RefreshPersonaIndexInput {
            embeddings: &Embeddings::None,
            persona_dir: &persona,
            index_path: &work.join("index.sqlite"),
            no_embed: false,
        };
        refresh_persona_index(&input);
        fs::write(&p, "x and more").unwrap();
        // Staleness is decided on mtime alone, and this test runs in about a
        // millisecond: move the mtime forward explicitly rather than sleeping.
        let later = SystemTime::now() + Duration::from_secs(2);
        let f = fs::File::options().write(true).open(&p).unwrap();
        f.set_times(fs::FileTimes::new().set_modified(later))
            .unwrap();
        drop(f);
        let again = refresh_persona_index(&input);
        assert_eq!(again.indexed, 1);
        let _ = fs::remove_dir_all(&work);
    }

    // A failed refresh must never fail the distillation that produced the
    // files: the writes already landed, and the next refresh picks them up.
    #[test]
    fn an_unusable_index_path_is_reported_not_panicked() {
        let work = temp_dir("unusable");
        let persona = work.join("persona");
        let r = refresh_persona_index(&RefreshPersonaIndexInput {
            embeddings: &Embeddings::None,
            persona_dir: &persona,
            // A directory where the db file should be: sqlite can't open it.
            index_path: &persona.join("memory"),
            no_embed: false,
        });
        assert!(r.error.is_some());
        assert_eq!(r.indexed, 0);
        let _ = fs::remove_dir_all(&work);
    }

    // Keyword-only installs (no embeddings provider) are a valid
    // configuration, not a fault — FTS still refreshes.
    #[test]
    fn no_embeddings_provider_means_fts_only_no_error() {
        let work = temp_dir("noembed");
        let persona = work.join("persona");
        fs::write(persona.join("memory/2026-05-01.md"), "x").unwrap();
        let r = refresh_persona_index(&RefreshPersonaIndexInput {
            embeddings: &Embeddings::None,
            persona_dir: &persona,
            index_path: &work.join("index.sqlite"),
            no_embed: false,
        });
        assert_eq!(r.embedded, 0);
        assert_eq!(r.error, None);
        let _ = fs::remove_dir_all(&work);
    }

    #[test]
    fn no_embed_skips_the_embedding_pass() {
        let work = temp_dir("skip");
        let persona = work.join("persona");
        fs::write(persona.join("memory/2026-05-01.md"), "x").unwrap();
        let r = refresh_persona_index(&RefreshPersonaIndexInput {
            embeddings: &Embeddings::Gemini {
                api_key: "test-key".into(),
                model: "gemini-embedding-001".into(),
                dims: 1536,
            },
            persona_dir: &persona,
            index_path: &work.join("index.sqlite"),
            no_embed: true,
        });
        assert_eq!(r.indexed, 1);
        assert_eq!(r.embedded, 0);
        assert_eq!(r.error, None);
        let _ = fs::remove_dir_all(&work);
    }

    // The chunk guard the embedding pass uses is the provider's own; keep the
    // default in one place so the two cannot drift.
    #[test]
    fn document_chunk_chars_default_matches() {
        assert_eq!(Embeddings::None.document_chunk_chars(), None);
        assert_eq!(
            Embeddings::Gemini {
                api_key: String::new(),
                model: "m".into(),
                dims: 1,
            }
            .document_chunk_chars(),
            Some(DEFAULT_GEMINI_MAX_CHUNK_CHARS)
        );
    }
}

//! `phantombot memory index` (src/cli/memory.ts `runMemoryIndex`), R1 (#861).
//!
//! Taken: `memory index [--persona P] [--rebuild] [--no-embed] [--turns]
//! [--reembed]` with `--persona` and the four boolean flags. Everything else
//! goes to the TypeScript engine (the arg shapes the shared parser does not
//! take, a config/host state Rust may not act on, and every index write that
//! fails to open). Behind `PHANTOMYARD_CONTRACT_ROUTE=memory` until R9, like
//! the other R1 writes: the TypeScript engine stays the live writer of
//! `memory-index/<persona>.sqlite`.
//!
//! The backends are the merged R1 pieces: [`index_write::IndexWriter`]
//! (`rebuild` / `refresh_stale`), [`turn_index::flush_due_conversation_turns`],
//! [`embed_job::run_embed_job`] / [`embed_job::run_turn_embed_job`] and
//! [`embed_job::run_embedding_preflight`]. The output lines match the
//! TypeScript `runMemoryIndex` line for line.

use std::path::Path;

use super::config::{self, Embeddings, DEFAULT_GEMINI_MAX_CHUNK_CHARS};
use super::embed_job::{
    run_embed_job, run_embedding_preflight, run_turn_embed_job, ConfigEmbedder, EmbedJobResult,
    Embedder, RunEmbedJobInput, RunTurnEmbedJobInput, TurnEmbedJobResult,
};
use super::index_write::{self, Refreshed};
use super::turn_index::{
    flush_due_conversation_turns, turn_embed_max_chars, turn_indexing_from_retrieval,
    FlushDueConversationsInput, FlushDueConversationsResult,
};
use crate::vault::{err, out, parse, resolve};

/// `config.embeddings.provider`: the spelling the TypeScript messages print.
pub(crate) fn provider_name(e: &Embeddings) -> &'static str {
    match e {
        Embeddings::None => "none",
        Embeddings::Gemini { .. } => "gemini",
        Embeddings::OpenAi { .. } => "openai-compatible",
    }
}

/// The `--turns` summary line.
pub(crate) fn turn_flush_line(persona: &str, r: &FlushDueConversationsResult) -> String {
    let mut s = format!(
        "turn flush for '{persona}': {}/{} conversation(s) flushed, {} turn(s) indexed",
        r.triggered, r.conversations, r.indexed
    );
    if r.embedded > 0 {
        s.push_str(&format!(", {} embedded", r.embedded));
    }
    if r.embedding_failures > 0 {
        s.push_str(&format!(", {} embed failure(s)", r.embedding_failures));
    }
    if r.repaired > 0 {
        s.push_str(&format!(", {} re-embedded (repair)", r.repaired));
    }
    if r.repair_failures > 0 {
        s.push_str(&format!(", {} repair failure(s)", r.repair_failures));
    }
    s.push('\n');
    s
}

/// The FTS pass line (`rebuilt` / `refreshed`).
pub(crate) fn fts_line(persona: &str, rebuild: bool, indexed: usize, removed: usize) -> String {
    let mut s = format!(
        "{} FTS index for '{persona}': {indexed} file(s) (re)indexed",
        if rebuild { "rebuilt" } else { "refreshed" }
    );
    if removed > 0 {
        s.push_str(&format!(", {removed} removed"));
    }
    s.push('\n');
    s
}

/// The `--reembed` summary line.
pub(crate) fn reembed_line(
    notes: &EmbedJobResult,
    turns: &TurnEmbedJobResult,
    failures: i64,
) -> String {
    format!(
        "re-embedded {}/{} note chunks across {} files and {}/{} turns{}\n",
        notes.embedded_chunks,
        notes.total_chunks,
        notes.total_files,
        turns.embedded,
        turns.total_turns,
        if failures > 0 {
            format!("; failed {failures}")
        } else {
            String::new()
        }
    )
}

/// The default embed pass line.
pub(crate) fn embed_line(r: &EmbedJobResult) -> String {
    format!(
        "embedded {} chunks across {} note files, skipped {} (sha match), failed {}\n",
        r.embedded_chunks, r.total_files, r.skipped_chunks, r.failed_chunks
    )
}

/// `memory index [--persona P] [--rebuild] [--no-embed] [--turns] [--reembed]`
/// (without the leading `memory`). `None` hands the command to TypeScript.
pub fn run(rest: &[String]) -> Option<i32> {
    let a = parse(
        rest,
        0,
        &["persona"],
        &[],
        &["rebuild", "no-embed", "turns", "reembed"],
    )?;
    let host = resolve::host()?;
    let cfg = config::resolve(&host)?;
    // resolvePersona: --persona, then PHANTOMBOT_PERSONA, then the default.
    let persona = a
        .value("persona")
        .map(str::to_string)
        .or_else(|| host.env_persona.clone())
        .unwrap_or_else(|| host.default_persona.clone());
    if !resolve::plain_name(&persona) {
        return None;
    }
    let dir = host.personas_dir.join(&persona);
    if !dir.is_dir() {
        err(&format!(
            "persona '{persona}' not found at {}\n",
            dir.display()
        ));
        return Some(2);
    }
    let rebuild = a.has("rebuild");
    let no_embed = a.has("no-embed");
    let flush_turns = a.has("turns");
    let reembed = a.has("reembed");
    if reembed && flush_turns {
        err("--reembed and --turns cannot be used together\n");
        return Some(2);
    }
    if flush_turns {
        return flush_turns_command(&persona, &cfg);
    }
    index_command(&persona, &dir, &cfg, rebuild, no_embed, reembed)
}

/// `memory index --turns`: force-flush every conversation's unindexed tail
/// (`flushDueConversationTurns` with `force: true`).
fn flush_turns_command(persona: &str, cfg: &config::SearchConfig) -> Option<i32> {
    // TS reads `config.retrieval?.enabled` and `config.retrieval?.turnIndexing
    // ?.enabled` off the full `loadConfig()`.
    let full = crate::config::load(None).ok()?;
    let Some(settings) = turn_indexing_from_retrieval(full.retrieval.as_ref()) else {
        out("turn indexing is disabled in config; nothing to flush\n");
        return Some(0);
    };
    let store = super::store::open(&cfg.memory_db).ok()?;
    let embedder = ConfigEmbedder::new(&cfg.embeddings);
    let space = cfg.embeddings.space();
    let index_path = super::index_path(persona);
    let r = flush_due_conversation_turns(&FlushDueConversationsInput {
        persona,
        memory: &store,
        settings: &settings,
        index_path: &index_path,
        force: true,
        embedder: embedder.as_ref().map(|e| e as &dyn Embedder),
        space: space.as_ref(),
        turn_embed_max_chars: turn_embed_max_chars(cfg.embeddings.document_chunk_chars()),
        now_ms: crate::js::now_ms() as i64,
    });
    out(&turn_flush_line(persona, &r));
    Some(0)
}

fn index_command(
    persona: &str,
    dir: &Path,
    cfg: &config::SearchConfig,
    rebuild: bool,
    no_embed: bool,
    reembed: bool,
) -> Option<i32> {
    let ix = index_write::open(&super::index_path(persona)).ok()?;
    if reembed {
        return reembed_command(persona, dir, cfg, &ix);
    }
    let fts: Refreshed = if rebuild {
        let r = ix.rebuild(dir).ok()?;
        Refreshed {
            indexed: r.indexed,
            removed: 0,
        }
    } else {
        ix.refresh_stale(dir, false).ok()?
    };
    out(&fts_line(persona, rebuild, fts.indexed, fts.removed));

    if no_embed {
        out("(skipping embedding pass; --no-embed)\n");
        return Some(0);
    }
    let Some(embedder) = ConfigEmbedder::new(&cfg.embeddings) else {
        out(&format!(
            "(embeddings provider is \"{}\"; run `phantombot embedding` to configure it)\n",
            provider_name(&cfg.embeddings)
        ));
        return Some(0);
    };
    out("embedding…\n");
    let max_chunk_chars = cfg
        .embeddings
        .document_chunk_chars()
        .unwrap_or(DEFAULT_GEMINI_MAX_CHUNK_CHARS);
    let r = run_embed_job(RunEmbedJobInput {
        persona_dir: dir,
        index: &ix,
        embedder: &embedder,
        max_chunk_chars,
        force: rebuild,
        space: embedder.space.as_ref(),
        on_progress: None,
    })
    .ok()?;
    out(&embed_line(&r));
    if r.failed_chunks > 0 {
        for e in r.errors.iter().take(5) {
            err(&format!("  {}#{}: {}\n", e.path, e.chunk_idx, e.error));
        }
        if r.errors.len() > 5 {
            err(&format!("  ...and {} more\n", r.errors.len() - 5));
        }
    }
    Some(0)
}

/// `memory index --reembed`: probe the provider once, then rebuild only the
/// derived vectors (notes + turns) and drop obsolete embedding spaces.
fn reembed_command(
    persona: &str,
    dir: &Path,
    cfg: &config::SearchConfig,
    ix: &index_write::IndexWriter,
) -> Option<i32> {
    let Some(embedder) = ConfigEmbedder::new(&cfg.embeddings) else {
        err(&format!(
            "(embeddings provider is \"{}\"; configure an embedding provider before --reembed)\n",
            provider_name(&cfg.embeddings)
        ));
        return Some(1);
    };
    let space = embedder.space.clone().or_else(|| cfg.embeddings.space());
    let Some(space) = space else {
        err("cannot reembed: the configured provider has no known embedding dimensions; validate the provider first\n");
        return Some(1);
    };
    let max_chunk_chars = cfg
        .embeddings
        .document_chunk_chars()
        .unwrap_or(DEFAULT_GEMINI_MAX_CHUNK_CHARS);
    let preflight = run_embedding_preflight(dir, ix, &embedder, max_chunk_chars).ok()?;
    if !preflight.ok {
        let path = match &preflight.path {
            Some(p) if !p.is_empty() => format!(" for {p}"),
            _ => String::new(),
        };
        let error = preflight
            .error
            .clone()
            .unwrap_or_else(|| "unknown embedding failure".to_string());
        err(&format!("reembed preflight failed{path}: {error}\n"));
        return Some(1);
    }
    ix.refresh_stale(dir, false).ok()?;
    out(&format!(
        "rebuilding derived vectors for '{persona}' (source files, raw turns, and FTS are preserved)…\n"
    ));
    let notes = run_embed_job(RunEmbedJobInput {
        persona_dir: dir,
        index: ix,
        embedder: &embedder,
        max_chunk_chars,
        force: true,
        space: Some(&space),
        on_progress: None,
    })
    .ok()?;
    let turns = run_turn_embed_job(RunTurnEmbedJobInput {
        index: ix,
        embedder: &embedder,
        space: Some(&space),
        on_progress: None,
    })
    .ok()?;
    let failures = notes.failed_chunks + turns.failed;
    if failures == 0 {
        let _ = ix.remove_obsolete_embedding_spaces(&space);
    }
    out(&reembed_line(&notes, &turns, failures));
    // TS builds one list (note errors, then turn errors) and prints 5.
    let mut shown = 0usize;
    for e in notes.errors.iter().take(5) {
        err(&format!("  note {}: {}\n", e.path, e.error));
        shown += 1;
    }
    for e in turns.errors.iter().take(5usize.saturating_sub(shown)) {
        err(&format!("  turn {}: {}\n", e.path, e.error));
    }
    Some(if failures > 0 { 1 } else { 0 })
}

#[cfg(test)]
mod tests {
    use super::super::embed_job::EmbedError;
    use super::*;

    #[test]
    fn provider_names_match_the_typescript_spellings() {
        assert_eq!(provider_name(&Embeddings::None), "none");
        assert_eq!(
            provider_name(&Embeddings::Gemini {
                api_key: String::new(),
                model: "m".into(),
                dims: 1536,
            }),
            "gemini"
        );
        assert_eq!(
            provider_name(&Embeddings::OpenAi {
                base_url: String::new(),
                model: String::new(),
                api_key: String::new(),
                dims: 0,
                query_prefix: String::new(),
                document_prefix: String::new(),
                max_chunk_chars: None,
            }),
            "openai-compatible"
        );
    }

    #[test]
    fn turn_flush_line_adds_only_the_non_zero_parts() {
        let base = FlushDueConversationsResult {
            conversations: 4,
            triggered: 2,
            indexed: 7,
            ..Default::default()
        };
        assert_eq!(
            turn_flush_line("robbie", &base),
            "turn flush for 'robbie': 2/4 conversation(s) flushed, 7 turn(s) indexed\n"
        );
        let full = FlushDueConversationsResult {
            conversations: 4,
            triggered: 2,
            indexed: 7,
            embedded: 5,
            embedding_failures: 1,
            repaired: 2,
            repair_failures: 1,
            quarantined: 0,
        };
        assert_eq!(
            turn_flush_line("robbie", &full),
            "turn flush for 'robbie': 2/4 conversation(s) flushed, 7 turn(s) indexed, 5 embedded, 1 embed failure(s), 2 re-embedded (repair), 1 repair failure(s)\n"
        );
    }

    #[test]
    fn fts_line_matches_the_typescript_wording() {
        assert_eq!(
            fts_line("p", true, 12, 0),
            "rebuilt FTS index for 'p': 12 file(s) (re)indexed\n"
        );
        assert_eq!(
            fts_line("p", false, 12, 3),
            "refreshed FTS index for 'p': 12 file(s) (re)indexed, 3 removed\n"
        );
    }

    #[test]
    fn reembed_and_embed_lines_match_the_typescript() {
        let notes = EmbedJobResult {
            total_files: 9,
            total_chunks: 20,
            embedded_chunks: 18,
            failed_chunks: 2,
            ..Default::default()
        };
        let turns = TurnEmbedJobResult {
            total_turns: 6,
            embedded: 5,
            failed: 1,
            ..Default::default()
        };
        assert_eq!(
            reembed_line(&notes, &turns, 3),
            "re-embedded 18/20 note chunks across 9 files and 5/6 turns; failed 3\n"
        );
        assert_eq!(
            reembed_line(&notes, &turns, 0),
            "re-embedded 18/20 note chunks across 9 files and 5/6 turns\n"
        );
        let r = EmbedJobResult {
            total_files: 9,
            embedded_chunks: 18,
            skipped_chunks: 2,
            failed_chunks: 0,
            errors: vec![EmbedError {
                path: "memory/x.md".into(),
                chunk_idx: 1,
                error: "boom".into(),
            }],
            ..Default::default()
        };
        assert_eq!(
            embed_line(&r),
            "embedded 18 chunks across 9 note files, skipped 2 (sha match), failed 0\n"
        );
    }
}

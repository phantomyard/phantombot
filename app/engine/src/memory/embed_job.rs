//! The embedding job (src/lib/embedJob.ts): every indexed note/KB file and
//! every indexed turn is embedded through the configured provider and
//! written to `note_embeddings` / `turn_embeddings`. Chunks whose text hash
//! already matches the stored one are skipped — no API call.
//!
//! The loops are the TypeScript ones line for line: the same file order
//! (SQL `ORDER BY path`), the same chunk boundaries, the same hash, the same
//! counters, the same preflight candidate order.

use super::config::{Embeddings, Space};
use super::embed;
use super::index::walk_markdown;
use super::index_write::IndexWriter;
use sha2::{Digest, Sha256};
use std::path::Path;

/// `Embedder` (src/lib/embedder.ts): text in, vector or error out.
pub trait Embedder {
    fn embed(&self, text: &str) -> Result<Vec<f32>, String>;
}

/// The configured document embedder (`resolveEmbedders(config).document`),
/// or `None` where TypeScript resolves none (provider `none`, no key, no
/// space). `space` is the space its vectors belong to.
pub struct ConfigEmbedder {
    pub embeddings: Embeddings,
    pub space: Option<Space>,
}

impl ConfigEmbedder {
    pub fn new(embeddings: &Embeddings) -> Option<ConfigEmbedder> {
        let space = embeddings.space()?;
        let ready = match embeddings {
            Embeddings::None => false,
            Embeddings::Gemini { api_key, .. } => !api_key.is_empty(),
            Embeddings::OpenAi {
                base_url, model, ..
            } => !base_url.is_empty() && !model.is_empty(),
        };
        ready.then(|| ConfigEmbedder {
            embeddings: embeddings.clone(),
            space: Some(space),
        })
    }
}

impl Embedder for ConfigEmbedder {
    fn embed(&self, text: &str) -> Result<Vec<f32>, String> {
        embed::embed_text(&self.embeddings, true, text)
    }
}

/// `sha256(s)` — lowercase hex of the UTF-8 bytes.
pub fn sha256(s: &str) -> String {
    Sha256::digest(s.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `chunkText`: split on a paragraph, then a newline, in the second half of
/// the window — measured in UTF-16 code units, like `String.length`.
pub fn chunk_text(text: &str, max_chars: i64) -> Result<Vec<String>, String> {
    if max_chars <= 0 {
        return Err("chunkText: maxChars must be a positive finite number".into());
    }
    let u: Vec<u16> = text.encode_utf16().collect();
    let max = max_chars as usize;
    if u.len() <= max {
        return Ok(vec![text.to_string()]);
    }
    let mut out = Vec::new();
    let mut start = 0usize;
    while start < u.len() {
        let target_end = std::cmp::min(start + max, u.len());
        if target_end == u.len() {
            out.push(decode(&u[start..]));
            break;
        }
        let earliest_useful = start + std::cmp::max(1, max / 2);
        // lastIndexOf("\n\n", targetEnd): the last match starting at or
        // before targetEnd.
        let mut paragraph = None;
        if u.len() >= 2 {
            let hi = std::cmp::min(target_end, u.len() - 2);
            for k in (0..=hi).rev() {
                if u[k] == b'\n' as u16 && u[k + 1] == b'\n' as u16 {
                    paragraph = Some(k);
                    break;
                }
            }
        }
        if let Some(p) = paragraph {
            if p >= earliest_useful && p + 2 <= target_end {
                let end = p + 2;
                out.push(decode(&u[start..end]));
                start = end;
                continue;
            }
        }
        // lastIndexOf("\n", targetEnd - 1)
        let mut newline = None;
        for k in (0..target_end).rev() {
            if u[k] == b'\n' as u16 {
                newline = Some(k);
                break;
            }
        }
        if let Some(n) = newline {
            if n >= earliest_useful {
                let end = n + 1;
                out.push(decode(&u[start..end]));
                start = end;
                continue;
            }
        }
        out.push(decode(&u[start..target_end]));
        start = target_end;
    }
    Ok(out)
}

/// UTF-16 slice back to a string. A cut through a surrogate pair leaves a
/// lone code unit, which both engines encode as U+FFFD in UTF-8 (what the
/// hash and the provider see).
fn decode(u: &[u16]) -> String {
    String::from_utf16_lossy(u)
}

/// `text.slice(0, n)` in UTF-16 code units.
pub(crate) fn slice_utf16(text: &str, n: i64) -> String {
    if n < 0 {
        return String::new();
    }
    let n = n as usize;
    let u: Vec<u16> = text.encode_utf16().take(n).collect();
    String::from_utf16_lossy(&u)
}

pub(crate) fn len_utf16(text: &str) -> i64 {
    text.encode_utf16().count() as i64
}

#[derive(Debug, Clone, PartialEq)]
pub struct EmbedError {
    pub path: String,
    pub chunk_idx: i64,
    pub error: String,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct EmbedJobResult {
    pub total_files: i64,
    pub total_chunks: i64,
    pub embedded_chunks: i64,
    pub skipped_chunks: i64,
    pub failed_chunks: i64,
    /// Compatibility aliases for callers from before chunk accounting.
    pub total_notes: i64,
    pub embedded: i64,
    pub skipped: i64,
    pub failed: i64,
    pub errors: Vec<EmbedError>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EmbedProgress {
    pub done: i64,
    pub total: i64,
    pub path: String,
}

pub struct RunEmbedJobInput<'a> {
    pub persona_dir: &'a Path,
    pub index: &'a IndexWriter,
    pub embedder: &'a dyn Embedder,
    pub max_chunk_chars: i64,
    pub force: bool,
    pub space: Option<&'a Space>,
    pub on_progress: Option<&'a mut dyn FnMut(&EmbedProgress)>,
}

/// `runEmbedJob`. Never fails on one chunk: a provider error is counted and
/// recorded, and the run continues.
pub fn run_embed_job(input: RunEmbedJobInput) -> Result<EmbedJobResult, String> {
    let mut result = EmbedJobResult::default();
    let mut on_progress = input.on_progress;

    let files = input.index.all_note_paths().map_err(|e| e.to_string())?;
    let virtual_bodies = input
        .index
        .virtual_bodies(None)
        .map_err(|e| e.to_string())?;

    for path in &files {
        result.total_files += 1;
        result.total_notes += 1;
        let content = match std::fs::read(input.persona_dir.join(path)) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(_) => match virtual_bodies.get(path) {
                Some(v) => v.clone(),
                None => continue,
            },
        };
        let chunks = chunk_text(&content, input.max_chunk_chars)?;
        result.total_chunks += chunks.len() as i64;
        input
            .index
            .prune_note_embedding_chunks(path, chunks.len() as i64)
            .map_err(|e| e.to_string())?;
        for (i, chunk) in chunks.iter().enumerate() {
            let idx = i as i64;
            let sha = sha256(chunk);
            if !input.force {
                let recorded = input
                    .index
                    .embedding_sha(path, idx, input.space)
                    .map_err(|e| e.to_string())?;
                if recorded.as_deref() == Some(sha.as_str()) {
                    result.skipped_chunks += 1;
                    result.skipped += 1;
                    report(&mut on_progress, &result, path);
                    continue;
                }
            }
            match input.embedder.embed(chunk) {
                Err(error) => {
                    result.failed_chunks += 1;
                    result.failed += 1;
                    result.errors.push(EmbedError {
                        path: path.clone(),
                        chunk_idx: idx,
                        error,
                    });
                    report(&mut on_progress, &result, path);
                }
                Ok(values) => {
                    input
                        .index
                        .upsert_embedding(path, idx, &values, &sha, input.space)
                        .map_err(|e| e.to_string())?;
                    result.embedded_chunks += 1;
                    result.embedded += 1;
                    report(&mut on_progress, &result, path);
                }
            }
        }
    }
    Ok(result)
}

/// `report(path)`: a progress sink is a nicety and never fails the job.
fn report(
    on_progress: &mut Option<&mut dyn FnMut(&EmbedProgress)>,
    result: &EmbedJobResult,
    path: &str,
) {
    if let Some(f) = on_progress.as_mut() {
        f(&EmbedProgress {
            done: result.embedded_chunks + result.skipped_chunks + result.failed_chunks,
            total: result.total_chunks,
            path: path.to_string(),
        });
    }
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct TurnEmbedJobResult {
    pub total_turns: i64,
    pub embedded: i64,
    pub failed: i64,
    pub errors: Vec<EmbedError>,
}

pub struct RunTurnEmbedJobInput<'a> {
    pub index: &'a IndexWriter,
    pub embedder: &'a dyn Embedder,
    pub space: Option<&'a Space>,
    pub on_progress: Option<&'a mut dyn FnMut(&EmbedProgress)>,
}

/// `runTurnEmbedJob`: re-embed every indexed turn; deliberately ignores the
/// cursor state.
pub fn run_turn_embed_job(input: RunTurnEmbedJobInput) -> Result<TurnEmbedJobResult, String> {
    let mut result = TurnEmbedJobResult::default();
    let mut on_progress = input.on_progress;
    for (path, content) in input
        .index
        .all_turn_documents()
        .map_err(|e| e.to_string())?
    {
        result.total_turns += 1;
        match input.embedder.embed(&content) {
            Err(error) => {
                result.failed += 1;
                result.errors.push(EmbedError {
                    path,
                    chunk_idx: 0,
                    error,
                });
            }
            Ok(values) => {
                input
                    .index
                    .upsert_turn_embedding(&path, &values, &sha256(&content), input.space)
                    .map_err(|e| e.to_string())?;
                result.embedded += 1;
                if let Some(f) = on_progress.as_mut() {
                    f(&EmbedProgress {
                        done: result.embedded + result.failed,
                        total: result.total_turns,
                        path: path.clone(),
                    });
                }
            }
        }
    }
    Ok(result)
}

#[derive(Debug, Clone, PartialEq)]
pub struct EmbeddingPreflightResult {
    pub ok: bool,
    pub error: Option<String>,
    pub path: Option<String>,
}

/// `runEmbeddingPreflight`: one bounded real document request before a
/// destructive vector pass. Indexed notes first, then notes on disk that are
/// not indexed yet, then the first indexed turn.
pub fn run_embedding_preflight(
    persona_dir: &Path,
    index: &IndexWriter,
    embedder: &dyn Embedder,
    max_chunk_chars: i64,
) -> Result<EmbeddingPreflightResult, String> {
    let mut paths: Vec<String> = index.all_note_paths().map_err(|e| e.to_string())?;
    let live = walk_markdown(persona_dir).ok_or("cannot walk notes")?;
    for file in live {
        if !paths.contains(&file.path) {
            paths.push(file.path);
        }
    }
    for path in &paths {
        let content = match std::fs::read(persona_dir.join(path)) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            // An index row can outlive a note deleted from disk.
            Err(_) => continue,
        };
        let chunks = chunk_text(&content, max_chunk_chars)?;
        let chunk = match chunks.first() {
            Some(c) => c,
            None => continue,
        };
        return Ok(match embedder.embed(chunk) {
            Ok(_) => EmbeddingPreflightResult {
                ok: true,
                error: None,
                path: Some(path.clone()),
            },
            Err(error) => EmbeddingPreflightResult {
                ok: false,
                error: Some(error),
                path: Some(path.clone()),
            },
        });
    }
    let turns = index.all_turn_documents().map_err(|e| e.to_string())?;
    let (path, content) = match turns.into_iter().next() {
        Some(t) => t,
        None => {
            return Ok(EmbeddingPreflightResult {
                ok: true,
                error: None,
                path: None,
            })
        }
    };
    Ok(match embedder.embed(&content) {
        Ok(_) => EmbeddingPreflightResult {
            ok: true,
            error: None,
            path: Some(path),
        },
        Err(error) => EmbeddingPreflightResult {
            ok: false,
            error: Some(error),
            path: Some(path),
        },
    })
}

#[cfg(test)]
#[path = "embed_job_tests.rs"]
mod tests;

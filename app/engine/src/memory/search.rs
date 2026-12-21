//! The three searches `memory search` runs (src/lib/memoryIndex.ts `search`,
//! `searchExpanded`, `hybridSearch`), on the CLI's options: no conversation,
//! no time decay, no turn filter. One candidate pipeline serves all three:
//! the fielded BM25 pool, then either link-graph expansion or vector fusion.
//!
//! Orders are kept exactly: every sort is stable with the same key, maps keep
//! first-insertion order, and the SQL is TypeScript's text, so SQLite answers
//! in the same order. Any SQL error answers `None` (TypeScript then runs, and
//! fails or answers as it does).

use super::config::Space;
use super::index::Index;
use rusqlite::{params_from_iter, OptionalExtension};
use std::collections::{HashMap, HashSet};

/// `NOTE_FIELD_WEIGHTS.join(", ")` and `NOTES_BODY_COL`.
pub(crate) const BM25_NOTES: &str = "bm25(notes, 0, 0, 4, 8, 6, 6, 3, 1)";
const SNIPPET_NOTES: &str = "snippet(notes, 7, '«', '»', ' … ', 12)";
/// `TURN_DOCS_CONTENT_COL`.
const SNIPPET_TURNS: &str = "snippet(turn_docs, 8, '«', '»', ' … ', 16)";
const POOL: usize = 25;

/// A `SearchHit`, fields in the order TypeScript's objects end up with.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Hit {
    pub path: String,
    pub scope: String,
    pub fts_score: Option<f64>,
    pub vec_score: Option<f64>,
    pub rrf_score: Option<f64>,
    pub decay_factor: Option<f64>,
    pub source: Option<String>,
    pub audience: Option<String>,
    pub origin: Option<String>,
    pub snippet: Snip,
    pub expanded: bool,
}

/// A snippet as a JS string: `text`, plus the lone high surrogate a UTF-16
/// `slice` can leave at the end.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Snip {
    pub text: String,
    pub lone_high: Option<u16>,
}

impl From<String> for Snip {
    fn from(text: String) -> Snip {
        Snip {
            text,
            lone_high: None,
        }
    }
}

/// The comparator `(b, a) => b - a`: descending, and equal when the
/// difference is 0 (so -0 and 0 tie, as they do in JS).
fn desc(a: f64, b: f64) -> std::cmp::Ordering {
    b.partial_cmp(&a).unwrap_or(std::cmp::Ordering::Equal)
}

/// `sanitizeFtsQuery`.
pub fn sanitize_fts_query(q: &str) -> String {
    let cleaned: String = q
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == ' ' {
                c
            } else {
                ' '
            }
        })
        .collect();
    let tokens: Vec<String> = cleaned
        .split(' ')
        .filter(|t| !t.is_empty())
        .map(|t| format!("\"{t}\""))
        .collect();
    if tokens.is_empty() {
        "\"\"".into()
    } else {
        tokens.join(" ")
    }
}

/// JS `\s`, as `crate::js::trim` defines it.
fn js_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{FEFF}'
}

/// `text.replace(/\s+/g, " ").trim().slice(0, 240)`.
pub fn plain_snippet(text: &str) -> Snip {
    let mut collapsed = String::with_capacity(text.len());
    let mut in_space = false;
    for c in text.chars() {
        if js_space(c) {
            if !in_space {
                collapsed.push(' ');
            }
            in_space = true;
        } else {
            collapsed.push(c);
            in_space = false;
        }
    }
    let t = crate::js::trim(&collapsed);
    let mut out = String::new();
    let mut units = 0usize;
    for c in t.chars() {
        let n = c.len_utf16();
        if units + n > 240 {
            if units < 240 {
                // A pair cut in half: JS keeps the high surrogate.
                let mut buf = [0u16; 2];
                c.encode_utf16(&mut buf);
                return Snip {
                    text: out,
                    lone_high: Some(buf[0]),
                };
            }
            break;
        }
        out.push(c);
        units += n;
    }
    Snip {
        text: out,
        lone_high: None,
    }
}

/// `search()`: notes and turns by BM25, best first, `limit` of them.
pub fn search(ix: &Index, query: &str, scope: &str, limit: usize) -> Option<Vec<Hit>> {
    let limit = limit.clamp(1, 50);
    if crate::js::trim(query).is_empty() {
        return Some(vec![]);
    }
    let fts = sanitize_fts_query(query);
    let mut hits: Vec<Hit> = vec![];
    {
        let sql = if scope == "all" {
            format!("SELECT path, scope, {BM25_NOTES} AS rank, {SNIPPET_NOTES} AS snip FROM notes WHERE notes MATCH ? ORDER BY rank LIMIT ?")
        } else {
            format!("SELECT path, scope, {BM25_NOTES} AS rank, {SNIPPET_NOTES} AS snip FROM notes WHERE notes MATCH ? AND scope = ? ORDER BY rank LIMIT ?")
        };
        let mut q = ix.db.prepare(&sql).ok()?;
        let map = |r: &rusqlite::Row| -> rusqlite::Result<Hit> {
            Ok(Hit {
                path: r.get(0)?,
                scope: r.get(1)?,
                fts_score: Some(-r.get::<_, f64>(2)?),
                snippet: Snip::from(r.get::<_, String>(3)?),
                ..Hit::default()
            })
        };
        let rows: Vec<Hit> = if scope == "all" {
            q.query_map(rusqlite::params![fts, limit as i64], map)
                .ok()?
                .collect::<Result<_, _>>()
                .ok()?
        } else {
            q.query_map(rusqlite::params![fts, scope, limit as i64], map)
                .ok()?
                .collect::<Result<_, _>>()
                .ok()?
        };
        hits.extend(rows);
    }
    if scope == "all" || scope == "turns" {
        let sql = format!(
            "SELECT path, source, audience, origin, bm25(turn_docs) AS rank, {SNIPPET_TURNS} AS snip FROM turn_docs WHERE content MATCH ? ORDER BY rank LIMIT ?"
        );
        let mut q = ix.db.prepare(&sql).ok()?;
        let rows = q
            .query_map(rusqlite::params![fts, limit as i64], |r| {
                Ok(Hit {
                    path: r.get(0)?,
                    scope: "turns".into(),
                    fts_score: Some(-r.get::<_, f64>(4)?),
                    source: r.get(1)?,
                    audience: r.get(2)?,
                    origin: r.get(3)?,
                    snippet: Snip::from(r.get::<_, String>(5)?),
                    ..Hit::default()
                })
            })
            .ok()?
            .collect::<Result<Vec<_>, _>>()
            .ok()?;
        hits.extend(rows);
    }
    let key = |h: &Hit| h.fts_score.unwrap_or(0.0);
    hits.sort_by(|a, b| desc(key(a), key(b)));
    hits.truncate(limit);
    Some(hits)
}

fn lookup_scope(ix: &Index, path: &str) -> Option<Option<String>> {
    if path.starts_with("turns/") {
        return Some(Some("turns".into()));
    }
    ix.db
        .query_row("SELECT scope FROM files WHERE path = ?", [path], |r| {
            r.get(0)
        })
        .optional()
        .ok()
}

fn snippet_for_path(ix: &Index, path: &str) -> Option<Snip> {
    let sql = if path.starts_with("turns/") {
        "SELECT content AS text FROM turn_docs WHERE path = ? LIMIT 1"
    } else {
        "SELECT body AS text FROM notes WHERE path = ? LIMIT 1"
    };
    let text: Option<String> = ix.db.query_row(sql, [path], |r| r.get(0)).optional().ok()?;
    Some(plain_snippet(&text.unwrap_or_default()))
}

/// `linkedPaths`: outbound resolved targets that are indexed, then inbound
/// sources, first-seen order, without `src` itself.
fn linked_paths(ix: &Index, src: &str) -> Option<Vec<String>> {
    let mut out: Vec<String> = vec![];
    let mut seen = HashSet::new();
    let outbound: Vec<String> = ix
        .db
        .prepare(
            "SELECT target_path FROM note_links WHERE src_path = ? AND target_path IS NOT NULL",
        )
        .ok()?
        .query_map([src], |r| r.get(0))
        .ok()?
        .collect::<Result<_, _>>()
        .ok()?;
    for t in outbound {
        let exists = ix
            .db
            .query_row("SELECT 1 FROM files WHERE path = ? LIMIT 1", [&t], |_| {
                Ok(())
            })
            .optional()
            .ok()?
            .is_some();
        if exists && seen.insert(t.clone()) {
            out.push(t);
        }
    }
    let inbound: Vec<String> = ix
        .db
        .prepare("SELECT src_path FROM note_links WHERE target_path = ?")
        .ok()?
        .query_map([src], |r| r.get(0))
        .ok()?
        .collect::<Result<_, _>>()
        .ok()?;
    for s in inbound {
        if seen.insert(s.clone()) {
            out.push(s);
        }
    }
    out.retain(|p| p != src);
    Some(out)
}

/// `searchExpanded`: the BM25 hits, then up to `max_add` link-graph
/// neighbours of the note hits, nearest first.
pub fn search_expanded(
    ix: &Index,
    query: &str,
    scope: &str,
    limit: usize,
    hops: i64,
    max_add: i64,
) -> Option<Vec<Hit>> {
    let mut hits = search(ix, query, scope, limit)?;
    let max_add = max_add.max(0) as usize;
    if max_add == 0 {
        return Some(hits);
    }
    let seeds: Vec<String> = hits
        .iter()
        .filter(|h| h.scope != "turns")
        .map(|h| h.path.clone())
        .collect();
    if seeds.is_empty() {
        return Some(hits);
    }
    let present: HashSet<String> = hits.iter().map(|h| h.path.clone()).collect();
    // graphNeighbours
    let mut found: Vec<String> = vec![];
    let mut visited: HashSet<String> = seeds.iter().cloned().collect();
    let mut frontier = seeds;
    'walk: for _ in 0..hops.max(1) {
        if found.len() >= max_add {
            break;
        }
        let mut next = vec![];
        for src in &frontier {
            for path in linked_paths(ix, src)? {
                if !visited.insert(path.clone()) {
                    continue;
                }
                next.push(path.clone());
                if !present.contains(&path) {
                    found.push(path);
                    if found.len() >= max_add {
                        break 'walk;
                    }
                }
            }
        }
        frontier = next;
    }
    for path in found {
        // hitForPath: no indexed scope, no hit.
        let Some(scope) = lookup_scope(ix, &path)? else {
            continue;
        };
        hits.push(Hit {
            snippet: snippet_for_path(ix, &path)?,
            path,
            scope,
            expanded: true,
            ..Hit::default()
        });
    }
    Some(hits)
}

/// `allEmbeddings(space)` folded straight into `path → best cosine`, in
/// first-seen order, plus the count of rows of another dimension.
fn vector_scores(ix: &Index, query: &[f32], space: &Space) -> Option<(Vec<(String, f64)>, usize)> {
    let pred = if space.legacy_gemini {
        "(space_fingerprint = ? OR space_fingerprint IS NULL)"
    } else {
        "space_fingerprint = ?"
    };
    let mut order: Vec<(String, f64)> = vec![];
    let mut at: HashMap<String, usize> = HashMap::new();
    let mut incompatible = 0usize;
    // allEmbeddings' own SQL, so SQLite picks the same plan and row order.
    for sql in [
        format!("SELECT path, chunk_idx, vec, text_sha, space_fingerprint FROM note_embeddings WHERE {pred}"),
        format!("SELECT path, vec, text_sha, space_fingerprint FROM turn_embeddings WHERE {pred}"),
    ] {
        let note = sql.contains("chunk_idx");
        let (vec_col, fp_col) = if note { (2, 4) } else { (1, 3) };
        let mut q = ix.db.prepare(&sql).ok()?;
        let mut rows = q.query([&space.fingerprint]).ok()?;
        while let Some(r) = rows.next().ok()? {
            let fp: Option<String> = r.get(fp_col).ok()?;
            // embeddingRowMatchesSpace, applied again in TypeScript.
            if !(fp.as_deref() == Some(space.fingerprint.as_str()) || (fp.is_none() && space.legacy_gemini)) {
                continue;
            }
            let path: String = r.get(0).ok()?;
            let blob = r.get_ref(vec_col).ok()?.as_blob().ok()?;
            if blob.len() % 4 != 0 {
                // new Float32Array throws on this in TypeScript.
                return None;
            }
            let n = blob.len() / 4;
            if n == 0 {
                continue;
            }
            if n != query.len() {
                incompatible += 1;
                continue;
            }
            let s = cosine(query, blob);
            match at.get(&path) {
                None => {
                    at.insert(path.clone(), order.len());
                    order.push((path, s));
                }
                Some(&i) => {
                    if s > order[i].1 {
                        order[i].1 = s;
                    }
                }
            }
        }
    }
    Some((order, incompatible))
}

/// `cosineSimilarity` over f32 values widened to f64, in index order.
fn cosine(a: &[f32], b: &[u8]) -> f64 {
    let mut dot = 0f64;
    let mut na = 0f64;
    let mut nb = 0f64;
    for (i, ai) in a.iter().enumerate() {
        let bi = f32::from_ne_bytes([b[4 * i], b[4 * i + 1], b[4 * i + 2], b[4 * i + 3]]) as f64;
        let ai = *ai as f64;
        dot += ai * bi;
        na += ai * ai;
        nb += bi * bi;
    }
    let denom = na.sqrt() * nb.sqrt();
    if denom > 0.0 {
        dot / denom
    } else {
        0.0
    }
}

/// `hybridSearch`: the BM25 pool and the cosine ranking fused by RRF (k=60).
pub fn hybrid(
    ix: &Index,
    query: &str,
    vec: &[f32],
    scope: &str,
    limit: usize,
    space: &Space,
) -> Option<Vec<Hit>> {
    let limit = limit.clamp(1, 50);
    let fts_hits = search(ix, query, scope, POOL)?;
    let (mut scores, incompatible) = vector_scores(ix, vec, space)?;
    if incompatible > 0 {
        crate::log::emit(
            crate::log::Level::Warn,
            "memory index contains incompatible embedding dimensions; run `phantombot memory index --reembed`",
            &[
                ("queryDims", serde_json::Value::from(vec.len())),
                ("incompatible", serde_json::Value::from(incompatible)),
            ],
        );
    }
    if scope != "all" {
        let mut allowed: HashSet<String> = HashSet::new();
        if scope == "memory" || scope == "kb" {
            let mut q = ix
                .db
                .prepare("SELECT path FROM files WHERE scope = ?")
                .ok()?;
            for p in q.query_map([scope], |r| r.get::<_, String>(0)).ok()? {
                allowed.insert(p.ok()?);
            }
        }
        if scope == "turns" {
            let mut q = ix
                .db
                .prepare("SELECT path FROM turn_docs WHERE 1 = 1")
                .ok()?;
            for p in q.query_map([], |r| r.get::<_, String>(0)).ok()? {
                allowed.insert(p.ok()?);
            }
        }
        scores.retain(|(p, _)| allowed.contains(p));
    }
    let vec_score: HashMap<String, f64> = scores.iter().cloned().collect();
    scores.sort_by(|a, b| desc(a.1, b.1));
    scores.truncate(POOL);

    // rrfMerge([fts, vec]): first-insertion order, then a stable sort.
    let mut fused: Vec<(String, f64)> = vec![];
    let mut at: HashMap<String, usize> = HashMap::new();
    let lists: [Vec<&str>; 2] = [
        fts_hits.iter().map(|h| h.path.as_str()).collect(),
        scores.iter().map(|(p, _)| p.as_str()).collect(),
    ];
    for list in &lists {
        for (idx, path) in list.iter().enumerate() {
            let add = 1.0 / (60.0 + idx as f64 + 1.0);
            match at.get(*path) {
                Some(&i) => fused[i].1 += add,
                None => {
                    at.insert(path.to_string(), fused.len());
                    fused.push((path.to_string(), 0.0 + add));
                }
            }
        }
    }
    fused.sort_by(|a, b| desc(a.1, b.1));
    fused.truncate(limit);

    let mut merged: Vec<Hit> = vec![];
    for (path, rrf) in fused {
        let fts_hit = fts_hits.iter().find(|h| h.path == path);
        let scope = match fts_hit {
            Some(h) => h.scope.clone(),
            None => match lookup_scope(ix, &path)? {
                Some(s) => s,
                None if path.starts_with("turns/") => "turns".into(),
                None => "kb".into(),
            },
        };
        let (source, audience, origin) = match fts_hit {
            Some(h) if h.source.is_some() => {
                (h.source.clone(), h.audience.clone(), h.origin.clone())
            }
            _ => turn_meta(ix, &path)?,
        };
        let snippet = match fts_hit {
            Some(h) => h.snippet.clone(),
            None => snippet_for_path(ix, &path)?,
        };
        merged.push(Hit {
            fts_score: fts_hit.and_then(|h| h.fts_score),
            vec_score: vec_score.get(&path).copied(),
            rrf_score: Some(rrf),
            decay_factor: Some(1.0),
            path,
            scope,
            source,
            audience,
            origin,
            snippet,
            expanded: false,
        });
    }
    let vec_only: Vec<String> = merged
        .iter()
        .filter(|h| h.fts_score.is_none() && h.path.starts_with("turns/"))
        .map(|h| h.path.clone())
        .collect();
    if !vec_only.is_empty() {
        let ph = vec!["?"; vec_only.len()].join(", ");
        let sql = format!(
            "SELECT path, bm25(turn_docs) AS rank FROM turn_docs WHERE content MATCH ? AND path IN ({ph})  ORDER BY rank"
        );
        let mut params: Vec<String> = vec![sanitize_fts_query(query)];
        params.extend(vec_only);
        let mut q = ix.db.prepare(&sql).ok()?;
        let rows: Vec<(String, f64)> = q
            .query_map(params_from_iter(params.iter()), |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .ok()?
            .collect::<Result<_, _>>()
            .ok()?;
        for (path, rank) in rows {
            if let Some(h) = merged.iter_mut().find(|h| h.path == path) {
                h.fts_score = Some(-rank);
            }
        }
    }
    Some(merged)
}

/// `turnMetaForPath`.
fn turn_meta(ix: &Index, path: &str) -> Option<(Option<String>, Option<String>, Option<String>)> {
    if !path.starts_with("turns/") {
        return Some((None, None, None));
    }
    let row = ix
        .db
        .query_row(
            "SELECT source, audience, origin FROM turn_docs WHERE path = ? LIMIT 1",
            [path],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .ok()?;
    Some(row.unwrap_or((None, None, None)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_matches_typescript() {
        assert_eq!(sanitize_fts_query("Hello, world!"), "\"Hello\" \"world\"");
        assert_eq!(sanitize_fts_query("a-b_c  d\te"), "\"a-b_c\" \"d\" \"e\"");
        assert_eq!(sanitize_fts_query("¿qué?"), "\"qu\"");
        assert_eq!(sanitize_fts_query("!!!"), "\"\"");
        assert_eq!(sanitize_fts_query("NEAR AND"), "\"NEAR\" \"AND\"");
    }

    #[test]
    fn plain_snippet_is_js_replace_trim_slice() {
        assert_eq!(
            plain_snippet("  a \n\t b\u{a0}c \u{85}").text,
            "a b c \u{85}"
        );
        let long = "x".repeat(239) + "😀z";
        let s = plain_snippet(&long);
        assert_eq!(s.text, "x".repeat(239));
        assert_eq!(s.lone_high, Some(0xD83D));
        let exact = "x".repeat(238) + "😀z";
        let s = plain_snippet(&exact);
        assert_eq!(s.text, "x".repeat(238) + "😀");
        assert_eq!(s.lone_high, None);
    }

    #[test]
    fn cosine_matches_the_typescript_formula() {
        let a = [1.0f32, 2.0, 3.0];
        let b: Vec<u8> = [1.0f32, 2.0, 3.0]
            .iter()
            .flat_map(|x| x.to_ne_bytes())
            .collect();
        assert!((cosine(&a, &b) - 1.0).abs() < 1e-12);
        let z: Vec<u8> = [0.0f32; 3].iter().flat_map(|x| x.to_ne_bytes()).collect();
        assert_eq!(cosine(&a, &z), 0.0);
    }
}

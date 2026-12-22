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
    /// Set only by tier-2 cross-conversation selection; never written by search.
    pub cross_conversation: Option<String>,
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
pub(crate) fn js_space(c: char) -> bool {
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

/// `TurnFilter`: SQL-side candidate filter for conversation-turn rows.
/// Applied before `LIMIT` so the pool contains only eligible hits.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TurnFilter {
    /// Exclude this exact conversation key.
    pub exclude_conversation: Option<String>,
    /// Tier-2 exclude list: full key or channel prefix ("telegram" →
    /// every "telegram:*" conversation).
    pub exclude: Vec<String>,
    /// Allowed audience classes; empty = no audience clause.
    pub allowed_audiences: Vec<String>,
}

/// `TurnDecay`: time-decay for raw conversation-turn ranking.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TurnDecay {
    pub half_life_days: f64,
    pub floor: f64,
    pub now_ms: f64,
}

/// Options for the three searches beyond the CLI's defaults.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SearchOptions {
    /// Restrict conversation-turn rows to this conversation; notes stay
    /// global. `None` searches turns across all conversations (CLI).
    pub conversation: Option<String>,
    /// Decay conversation-turn scores by age; notes are immune.
    pub decay: Option<TurnDecay>,
    /// SQL-side turn candidate filter.
    pub turn_filter: Option<TurnFilter>,
}

/// `DECAY_CANDIDATE_POOL`.
const DECAY_CANDIDATE_POOL: usize = 25;

/// `turnFilterSql`: the AND-clauses and bound params for a `TurnFilter`.
fn turn_filter_sql(filter: Option<&TurnFilter>) -> (String, Vec<String>) {
    let Some(f) = filter else {
        return (String::new(), vec![]);
    };
    let mut clauses: Vec<String> = vec![];
    let mut params: Vec<String> = vec![];
    if let Some(c) = &f.exclude_conversation {
        clauses.push("conversation != ?".into());
        params.push(c.clone());
    }
    for e in &f.exclude {
        clauses.push("conversation != ? AND substr(conversation, 1, ?) != ?".into());
        params.push(e.clone());
        params.push((e.encode_utf16().count() + 1).to_string());
        params.push(format!("{e}:"));
    }
    if !f.allowed_audiences.is_empty() {
        let ph = vec!["?"; f.allowed_audiences.len()].join(", ");
        clauses.push(format!("audience IN ({ph})"));
        params.extend(f.allowed_audiences.iter().cloned());
    }
    if clauses.is_empty() {
        return (String::new(), vec![]);
    }
    (format!(" AND {}", clauses.join(" AND ")), params)
}

/// `turnDecayFactor`: `0.5^(age/half)`, clamped to `[floor, 1]`; a
/// half-life of 0 or less disables decay.
pub fn turn_decay_factor(age_days: f64, decay: &TurnDecay) -> f64 {
    if decay.half_life_days <= 0.0 {
        return 1.0;
    }
    let f = 0.5f64.powf(age_days.max(0.0) / decay.half_life_days);
    decay.floor.max(f.min(1.0))
}

/// `parseTurnCreatedAtMs`: the ISO timestamp inside `[<role> <ISO>]\n…`.
pub fn parse_turn_created_at_ms(content: &str) -> Option<f64> {
    let mut chars = content.chars().peekable();
    if chars.next()? != '[' {
        return None;
    }
    let mut first = String::new();
    while let Some(&c) = chars.peek() {
        if js_space(c) {
            break;
        }
        first.push(c);
        chars.next();
    }
    if first.is_empty() || chars.next()? != ' ' {
        return None;
    }
    let mut tok = String::new();
    while let Some(&c) = chars.peek() {
        if js_space(c) {
            break;
        }
        tok.push(c);
        chars.next();
    }
    let tok = tok.strip_suffix(']')?;
    if tok.is_empty() {
        return None;
    }
    crate::js::parse_iso(tok)
}

/// `turnDecayFactors`: path → decay multiplier for turn candidates.
fn turn_decay_factors(
    ix: &Index,
    paths: &[String],
    decay: &TurnDecay,
) -> Option<HashMap<String, f64>> {
    let mut factors = HashMap::new();
    let turn_paths: Vec<&String> = paths.iter().filter(|p| p.starts_with("turns/")).collect();
    if turn_paths.is_empty() {
        return Some(factors);
    }
    let ph = vec!["?"; turn_paths.len()].join(", ");
    let sql = format!("SELECT path, content FROM turn_docs WHERE path IN ({ph})");
    let mut q = ix.db.prepare(&sql).ok()?;
    let rows: Vec<(String, String)> = q
        .query_map(params_from_iter(turn_paths.iter()), |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .ok()?
        .collect::<Result<_, _>>()
        .ok()?;
    for (path, content) in rows {
        let Some(created_ms) = parse_turn_created_at_ms(&content) else {
            continue;
        };
        let age_days = (decay.now_ms - created_ms) / 86_400_000.0;
        factors.insert(path, turn_decay_factor(age_days, decay));
    }
    Some(factors)
}

/// `search()`: notes and turns by BM25, best first, `limit` of them.
pub fn search(ix: &Index, query: &str, scope: &str, limit: usize) -> Option<Vec<Hit>> {
    search_with(ix, query, scope, limit, &SearchOptions::default())
}

/// `search()` with conversation scoping, decay and turn filter.
pub fn search_with(
    ix: &Index,
    query: &str,
    scope: &str,
    limit: usize,
    opts: &SearchOptions,
) -> Option<Vec<Hit>> {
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
        let turn_limit = if opts.decay.is_some() {
            limit.max(DECAY_CANDIDATE_POOL)
        } else {
            limit
        };
        let (tf_where, tf_params) = turn_filter_sql(opts.turn_filter.as_ref());
        let (sql, mut params): (String, Vec<rusqlite::types::Value>) = match &opts.conversation {
            Some(conv) => (
                format!("SELECT path, source, audience, origin, bm25(turn_docs) AS rank, {SNIPPET_TURNS} AS snip FROM turn_docs WHERE content MATCH ? AND conversation = ?{tf_where} ORDER BY rank LIMIT ?"),
                vec![
                    rusqlite::types::Value::Text(fts.clone()),
                    rusqlite::types::Value::Text(conv.clone()),
                ],
            ),
            None => (
                format!("SELECT path, source, audience, origin, bm25(turn_docs) AS rank, {SNIPPET_TURNS} AS snip FROM turn_docs WHERE content MATCH ?{tf_where} ORDER BY rank LIMIT ?"),
                vec![rusqlite::types::Value::Text(fts.clone())],
            ),
        };
        params.extend(tf_params.into_iter().map(rusqlite::types::Value::Text));
        params.push(rusqlite::types::Value::Integer(turn_limit as i64));
        let mut q = ix.db.prepare(&sql).ok()?;
        let mut turn_rows: Vec<Hit> = q
            .query_map(params_from_iter(params.iter()), |r| {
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
        let factors = match opts.decay {
            Some(d) => {
                let paths: Vec<String> = turn_rows.iter().map(|h| h.path.clone()).collect();
                Some(turn_decay_factors(ix, &paths, &d)?)
            }
            None => None,
        };
        for h in &mut turn_rows {
            if let Some(f) = factors.as_ref().and_then(|m| m.get(&h.path)) {
                if let Some(s) = h.fts_score {
                    h.fts_score = Some(s * f);
                }
            }
        }
        hits.extend(turn_rows);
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

/// `searchExpanded` on the CLI's defaults.
pub fn search_expanded(
    ix: &Index,
    query: &str,
    scope: &str,
    limit: usize,
    hops: i64,
    max_add: i64,
) -> Option<Vec<Hit>> {
    search_expanded_with(
        ix,
        query,
        scope,
        limit,
        hops,
        max_add,
        &SearchOptions::default(),
    )
}

/// `searchExpanded` with conversation scoping, decay and turn filter.
pub fn search_expanded_with(
    ix: &Index,
    query: &str,
    scope: &str,
    limit: usize,
    hops: i64,
    max_add: i64,
    opts: &SearchOptions,
) -> Option<Vec<Hit>> {
    let mut hits = search_with(ix, query, scope, limit, opts)?;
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
fn vector_scores(
    ix: &Index,
    query: &[f32],
    space: Option<&Space>,
) -> Option<(Vec<(String, f64)>, usize)> {
    let pred = match space {
        Some(s) if s.legacy_gemini => {
            Some(" WHERE (space_fingerprint = ? OR space_fingerprint IS NULL)")
        }
        Some(_) => Some(" WHERE space_fingerprint = ?"),
        None => None,
    };
    let mut order: Vec<(String, f64)> = vec![];
    let mut at: HashMap<String, usize> = HashMap::new();
    let mut incompatible = 0usize;
    // allEmbeddings' own SQL, so SQLite picks the same plan and row order.
    for sql in [
        format!(
            "SELECT path, chunk_idx, vec, text_sha, space_fingerprint FROM note_embeddings{}",
            pred.unwrap_or("")
        ),
        format!(
            "SELECT path, vec, text_sha, space_fingerprint FROM turn_embeddings{}",
            pred.unwrap_or("")
        ),
    ] {
        let note = sql.contains("chunk_idx");
        let (vec_col, fp_col) = if note { (2, 4) } else { (1, 3) };
        let mut q = ix.db.prepare(&sql).ok()?;
        let mut rows = match space {
            Some(s) => q.query([&s.fingerprint]).ok()?,
            None => q.query([]).ok()?,
        };
        while let Some(r) = rows.next().ok()? {
            let fp: Option<String> = r.get(fp_col).ok()?;
            // embeddingRowMatchesSpace, applied again in TypeScript.
            if let Some(space) = space {
                if !(fp.as_deref() == Some(space.fingerprint.as_str())
                    || (fp.is_none() && space.legacy_gemini))
                {
                    continue;
                }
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

/// `hybridSearch` on the CLI's defaults.
pub fn hybrid(
    ix: &Index,
    query: &str,
    vec: &[f32],
    scope: &str,
    limit: usize,
    space: &Space,
) -> Option<Vec<Hit>> {
    hybrid_with(
        ix,
        query,
        Some(vec),
        scope,
        limit,
        Some(space),
        &SearchOptions::default(),
    )
}

/// `hybridSearch`: the BM25 pool and the cosine ranking fused by RRF (k=60),
/// with conversation scoping, turn decay and turn filter support.
pub fn hybrid_with(
    ix: &Index,
    query: &str,
    query_vec: Option<&[f32]>,
    scope: &str,
    limit: usize,
    space: Option<&Space>,
    opts: &SearchOptions,
) -> Option<Vec<Hit>> {
    let limit = limit.clamp(1, 50);
    let inner = SearchOptions {
        conversation: opts.conversation.clone(),
        decay: None,
        turn_filter: opts.turn_filter.clone(),
    };
    let fts_hits = search_with(ix, query, scope, POOL, &inner)?;

    // No vector → FTS-only fallback. Still honour decay here.
    let Some(vec) = query_vec.filter(|v| !v.is_empty()) else {
        let Some(decay) = opts.decay else {
            return Some(fts_hits.into_iter().take(limit).collect());
        };
        let paths: Vec<String> = fts_hits.iter().map(|h| h.path.clone()).collect();
        let factors = turn_decay_factors(ix, &paths, &decay)?;
        let key =
            |h: &Hit| h.fts_score.unwrap_or(0.0) * factors.get(&h.path).copied().unwrap_or(1.0);
        let mut out = fts_hits;
        out.sort_by(|a, b| desc(key(a), key(b)));
        out.truncate(limit);
        for h in &mut out {
            h.decay_factor = Some(factors.get(&h.path).copied().unwrap_or(1.0));
        }
        return Some(out);
    };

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
    if scope != "all" || opts.conversation.is_some() || opts.turn_filter.is_some() {
        let mut allowed: HashSet<String> = HashSet::new();
        let search_scope = scope;
        if search_scope == "all" {
            let mut q = ix.db.prepare("SELECT path FROM files").ok()?;
            for p in q.query_map([], |r| r.get::<_, String>(0)).ok()? {
                allowed.insert(p.ok()?);
            }
        } else if search_scope == "memory" || search_scope == "kb" {
            let mut q = ix
                .db
                .prepare("SELECT path FROM files WHERE scope = ?")
                .ok()?;
            for p in q
                .query_map([search_scope], |r| r.get::<_, String>(0))
                .ok()?
            {
                allowed.insert(p.ok()?);
            }
        }
        if search_scope == "all" || search_scope == "turns" {
            let (tf_where, tf_params) = turn_filter_sql(opts.turn_filter.as_ref());
            let (sql, mut params): (String, Vec<rusqlite::types::Value>) = match &opts.conversation
            {
                Some(conv) => (
                    format!("SELECT path FROM turn_docs WHERE conversation = ?{tf_where}"),
                    vec![rusqlite::types::Value::Text(conv.clone())],
                ),
                None => (
                    format!("SELECT path FROM turn_docs WHERE 1 = 1{tf_where}"),
                    vec![],
                ),
            };
            params.extend(tf_params.into_iter().map(rusqlite::types::Value::Text));
            let mut q = ix.db.prepare(&sql).ok()?;
            for p in q
                .query_map(params_from_iter(params.iter()), |r| r.get::<_, String>(0))
                .ok()?
            {
                allowed.insert(p.ok()?);
            }
        }
        scores.retain(|(p, _)| allowed.contains(p));
    }
    let vec_score: HashMap<String, f64> = scores.iter().cloned().collect();
    scores.sort_by(|a, b| desc(a.1, b.1));
    scores.truncate(POOL);

    // rrfMerge([fts, vec]): first-insertion order.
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

    // Time-decay the fused scores of turn paths before the slice.
    let factors = match opts.decay {
        Some(d) => {
            let paths: Vec<String> = fused.iter().map(|(p, _)| p.clone()).collect();
            Some(turn_decay_factors(ix, &paths, &d)?)
        }
        None => None,
    };
    let order_key = |path: &str, rrf: f64| -> f64 {
        rrf * factors
            .as_ref()
            .and_then(|m| m.get(path))
            .copied()
            .unwrap_or(1.0)
    };
    fused.sort_by(|a, b| desc(order_key(&a.0, a.1), order_key(&b.0, b.1)));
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
        let decay_factor = factors
            .as_ref()
            .and_then(|m| m.get(&path))
            .copied()
            .unwrap_or(1.0);
        merged.push(Hit {
            fts_score: fts_hit.and_then(|h| h.fts_score),
            vec_score: vec_score.get(&path).copied(),
            rrf_score: Some(rrf),
            decay_factor: Some(decay_factor),
            path,
            scope,
            source,
            audience,
            origin,
            snippet,
            expanded: false,
            cross_conversation: None,
        });
    }
    let vec_only: Vec<String> = merged
        .iter()
        .filter(|h| h.fts_score.is_none() && h.path.starts_with("turns/"))
        .map(|h| h.path.clone())
        .collect();
    if !vec_only.is_empty() {
        let ph = vec!["?"; vec_only.len()].join(", ");
        let (tf_where, tf_params) = turn_filter_sql(opts.turn_filter.as_ref());
        let sql = format!(
            "SELECT path, bm25(turn_docs) AS rank FROM turn_docs WHERE content MATCH ? AND path IN ({ph}){tf_where} ORDER BY rank"
        );
        let mut params: Vec<rusqlite::types::Value> =
            vec![rusqlite::types::Value::Text(sanitize_fts_query(query))];
        params.extend(vec_only.into_iter().map(rusqlite::types::Value::Text));
        params.extend(tf_params.into_iter().map(rusqlite::types::Value::Text));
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
    fn test_ix() -> Index {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(crate::memory::index_write::SCHEMA)
            .unwrap();
        Index { db }
    }

    fn add_note(ix: &Index, path: &str, scope: &str, title: &str, body: &str) {
        ix.db
            .execute(
                "INSERT INTO notes(path, scope, type, title, tags, aliases, headings, body) VALUES (?, ?, 'concept', ?, '', '', '', ?)",
                rusqlite::params![path, scope, title, body],
            )
            .unwrap();
    }

    fn add_turn(ix: &Index, path: &str, conversation: &str, content: &str, audience: &str) {
        ix.db
            .execute(
                "INSERT INTO turn_docs(path, persona, conversation, role, turn_id, source, audience, origin, content) VALUES (?, 'p', ?, 'user', 1, 'user', ?, 'user', ?)",
                rusqlite::params![path, conversation, audience, content],
            )
            .unwrap();
    }

    fn seal(_path: &str, iso: &str, text: &str) -> String {
        format!("[user {iso}]\n{text}")
    }

    #[test]
    fn turn_created_at_and_decay_match_typescript() {
        let c = seal("turns/p/c/1", "2026-12-01T00:00:00.000Z", "hello");
        let ms = parse_turn_created_at_ms(&c).unwrap();
        assert_eq!(
            ms,
            crate::js::parse_iso("2026-12-01T00:00:00.000Z").unwrap()
        );
        assert_eq!(parse_turn_created_at_ms("[user]\nhi"), None);
        assert_eq!(parse_turn_created_at_ms("no bracket"), None);
        assert_eq!(parse_turn_created_at_ms("[user notadate]\nhi"), None);
        let d = TurnDecay {
            half_life_days: 30.0,
            floor: 0.02,
            now_ms: 0.0,
        };
        assert_eq!(turn_decay_factor(0.0, &d), 1.0);
        assert!((turn_decay_factor(30.0, &d) - 0.5).abs() < 1e-12);
        assert_eq!(turn_decay_factor(10_000.0, &d), 0.02);
        assert_eq!(turn_decay_factor(-5.0, &d), 1.0);
        let off = TurnDecay {
            half_life_days: 0.0,
            ..d
        };
        assert_eq!(turn_decay_factor(100.0, &off), 1.0);
    }

    #[test]
    fn search_scopes_turns_to_conversation_and_applies_turn_filter() {
        let ix = test_ix();
        add_note(&ix, "kb/alpha.md", "kb", "alpha", "alpha note");
        add_turn(
            &ix,
            "turns/p/phantomchat%3Aaaa/1",
            "phantomchat:aaa",
            &seal("a", "2026-12-20T00:00:00.000Z", "alpha aaa"),
            "private",
        );
        add_turn(
            &ix,
            "turns/p/phantomchat%3Abbb/1",
            "phantomchat:bbb",
            &seal("b", "2026-12-20T00:00:00.000Z", "alpha bbb"),
            "private",
        );
        add_turn(
            &ix,
            "turns/p/telegram%3A-100/1",
            "telegram:-100",
            &seal("c", "2026-12-20T00:00:00.000Z", "alpha group"),
            "multi-party",
        );

        let all = search(&ix, "alpha", "all", 10).unwrap();
        assert_eq!(all.len(), 4, "default searches every conversation");

        let scoped = search_with(
            &ix,
            "alpha",
            "all",
            10,
            &SearchOptions {
                conversation: Some("phantomchat:aaa".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let paths: Vec<&str> = scoped.iter().map(|h| h.path.as_str()).collect();
        assert!(paths.contains(&"kb/alpha.md"));
        assert!(paths.contains(&"turns/p/phantomchat%3Aaaa/1"));
        assert!(!paths.contains(&"turns/p/phantomchat%3Abbb/1"));

        let excl = search_with(
            &ix,
            "alpha",
            "all",
            10,
            &SearchOptions {
                turn_filter: Some(TurnFilter {
                    exclude_conversation: Some("phantomchat:aaa".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .unwrap();
        let paths: Vec<&str> = excl.iter().map(|h| h.path.as_str()).collect();
        assert!(!paths.contains(&"turns/p/phantomchat%3Aaaa/1"));
        assert!(paths.contains(&"turns/p/phantomchat%3Abbb/1"));
        assert!(paths.contains(&"kb/alpha.md"));

        let prefix = search_with(
            &ix,
            "alpha",
            "all",
            10,
            &SearchOptions {
                turn_filter: Some(TurnFilter {
                    exclude: vec!["phantomchat".into()],
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .unwrap();
        let paths: Vec<&str> = prefix.iter().map(|h| h.path.as_str()).collect();
        assert!(!paths.contains(&"turns/p/phantomchat%3Aaaa/1"));
        assert!(!paths.contains(&"turns/p/phantomchat%3Abbb/1"));
        assert!(paths.contains(&"turns/p/telegram%3A-100/1"));

        let mp = search_with(
            &ix,
            "alpha",
            "turns",
            10,
            &SearchOptions {
                turn_filter: Some(TurnFilter {
                    allowed_audiences: vec!["multi-party".into()],
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .unwrap();
        let paths: Vec<&str> = mp.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(paths, vec!["turns/p/telegram%3A-100/1"]);
    }

    #[test]
    fn search_and_fts_fallback_decay_age_turns() {
        let ix = test_ix();
        let now = crate::js::parse_iso("2026-12-21T00:00:00.000Z").unwrap();
        let decay = TurnDecay {
            half_life_days: 30.0,
            floor: 0.02,
            now_ms: now,
        };
        add_turn(
            &ix,
            "turns/p/fresh/1",
            "fresh",
            &seal("a", "2026-12-20T00:00:00.000Z", "alpha fresh"),
            "private",
        );
        add_turn(
            &ix,
            "turns/p/stale/1",
            "stale",
            &seal("b", "2026-01-01T00:00:00.000Z", "alpha stale"),
            "private",
        );
        // Give the stale turn a better raw BM25 so decay has to overcome it.
        add_turn(
            &ix,
            "turns/p/stale/2",
            "stale",
            &seal("c", "2026-01-01T00:00:00.000Z", "alpha alpha alpha alpha"),
            "private",
        );
        let raw = search(&ix, "alpha", "turns", 5).unwrap();
        let raw_order: Vec<&str> = raw.iter().map(|h| h.path.as_str()).collect();
        let decayed = search_with(
            &ix,
            "alpha",
            "turns",
            5,
            &SearchOptions {
                decay: Some(decay),
                ..Default::default()
            },
        )
        .unwrap();
        let decayed_order: Vec<&str> = decayed.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(raw_order.first(), Some(&"turns/p/stale/2"));
        assert_eq!(decayed_order.first(), Some(&"turns/p/fresh/1"));

        let hybrid = hybrid_with(
            &ix,
            "alpha",
            None,
            "turns",
            5,
            Some(&Space {
                fingerprint: "fp".into(),
                legacy_gemini: false,
            }),
            &SearchOptions {
                decay: Some(decay),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(hybrid[0].path, "turns/p/fresh/1");
        let fresh = hybrid.iter().find(|h| h.path == "turns/p/fresh/1").unwrap();
        assert!((fresh.decay_factor.unwrap() - turn_decay_factor(1.0, &decay)).abs() < 1e-12);
        let stale = hybrid.iter().find(|h| h.path == "turns/p/stale/2").unwrap();
        assert!(stale.decay_factor.unwrap() < 0.05);
    }

    #[test]
    fn hybrid_filters_vectors_by_conversation_and_turn_filter() {
        let ix = test_ix();
        let space = Space {
            fingerprint: "fp".into(),
            legacy_gemini: false,
        };
        let blob: Vec<u8> = [1.0f32, 0.0].iter().flat_map(|x| x.to_ne_bytes()).collect();
        for (path, conv) in [
            ("turns/p/phantomchat%3Aaaa/1", "phantomchat:aaa"),
            ("turns/p/phantomchat%3Abbb/1", "phantomchat:bbb"),
        ] {
            add_turn(
                &ix,
                path,
                conv,
                &seal("t", "2026-12-20T00:00:00.000Z", "alpha"),
                "private",
            );
            ix.db
                .execute(
                    "INSERT INTO turn_embeddings(path, vec, text_sha, space_fingerprint, embedded_at) VALUES (?, ?, 'sha', 'fp', '2026-12-20')",
                    rusqlite::params![path, blob],
                )
                .unwrap();
        }
        let hits = hybrid_with(
            &ix,
            "alpha",
            Some(&[1.0f32, 0.0]),
            "turns",
            10,
            Some(&space),
            &SearchOptions {
                conversation: Some("phantomchat:aaa".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let paths: Vec<&str> = hits.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(paths, vec!["turns/p/phantomchat%3Aaaa/1"]);

        let hits = hybrid_with(
            &ix,
            "alpha",
            Some(&[1.0f32, 0.0]),
            "turns",
            10,
            Some(&space),
            &SearchOptions {
                turn_filter: Some(TurnFilter {
                    exclude: vec!["phantomchat".into()],
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            hits.is_empty(),
            "turn filter applies before the vector pool"
        );
    }
}

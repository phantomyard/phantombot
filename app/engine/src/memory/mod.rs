//! `phantombot memory search` (src/cli/memory.ts `runMemorySearch`), ported
//! read-only (#852 S3 memory, D; invariant 103).
//!
//! Rust searches the index and never writes it: the TypeScript engine stays
//! the only writer of `memory-index/<persona>.sqlite` and of memory.sqlite.
//! TypeScript refreshes the index before every search; Rust instead checks
//! that the refresh would do nothing ([`index`]) and hands the command over
//! when it would do something. One search pipeline ([`search`]) serves the
//! three modes TypeScript picks between: hybrid BM25 + vector when an
//! embedder is configured and the index holds vectors of its space, BM25 with
//! link-graph expansion when that is on, plain BM25 otherwise.
//!
//! Taken: `memory search <query>` with `--persona`, `--scope
//! memory|kb|turns|all` and `--limit <digits>`. Everything else goes to the
//! TypeScript engine: other forms and `--help`, a sandboxed session (which
//! forwards to its broker), a bootstrap or config TypeScript would act on or
//! warn about ([`config`]), a missing persona or index, a stale index, and any
//! failed query embedding ([`embed`]). The other `memory` subcommands are not
//! ported yet.

pub mod api;
pub mod backup;
mod commands;
pub(crate) mod config;
pub mod drawer_export;
pub mod drawer_index;
pub mod drawer_ingest;
pub mod drawer_retire;
pub mod drawer_sync;
pub mod drawers;
mod embed;
pub mod embed_job;
pub mod heartbeat;
pub mod index;
pub mod index_write;
pub mod journal;
pub mod journal_ingest;
pub mod journal_render;
mod json;
pub mod nightly_maintenance;
pub mod okf;
mod search;
pub mod store;
pub mod turn_index;

#[cfg(test)]
#[path = "heartbeat_tests.rs"]
mod heartbeat_tests;

use crate::vault::{out, parse, resolve};

pub fn run(args: &[String]) -> Option<i32> {
    let (sub, rest) = args.split_first()?;
    match sub.as_str() {
        "search" => search_command(rest),
        // R1 write commands are not routed before R9 (app/PLAN.md); only the
        // contract runner sets this gate.
        "capture" if crate::contract_route("memory") => commands::capture(rest),
        "backup" if crate::contract_route("memory") => commands::backup(rest),
        "restore" if crate::contract_route("memory") => commands::restore(rest),
        _ => None,
    }
}

/// `memoryIndexPath(persona)`.
pub(crate) fn index_path(persona: &str) -> std::path::PathBuf {
    crate::paths::xdg_data_home()
        .join("phantombot")
        .join("memory-index")
        .join(format!("{persona}.sqlite"))
}

fn search_command(rest: &[String]) -> Option<i32> {
    // forwardToSandboxSession: a sandboxed turn's search goes to its broker.
    if std::env::var_os("PHANTOMBOT_SECURITY_SESSION").is_some() {
        return None;
    }
    let a = parse(rest, 1, &["persona", "scope"], &["limit"], &[])?;
    let query = *a.positionals.first()?;
    let scope = match a.value("scope").unwrap_or("all") {
        s @ ("memory" | "kb" | "turns" | "all") => s,
        _ => return None,
    };
    let limit = match a.value("limit") {
        None => 5,
        Some(v) => match v.parse::<usize>().ok()? {
            0 => 5,
            n => n,
        },
    };
    let host = resolve::host()?;
    let cfg = config::resolve(&host)?;
    // resolvePersona: --persona, then PHANTOMBOT_PERSONA, then the default.
    let persona = a
        .value("persona")
        .or(host.env_persona.as_deref())
        .unwrap_or(&host.default_persona)
        .to_string();
    if !resolve::plain_name(&persona) {
        return None;
    }
    let dir = host.personas_dir.join(&persona);
    if !dir.is_dir() {
        return None;
    }
    let ix = index::open(&index_path(&persona))?;
    if !ix.files_fresh(&dir)? {
        return None;
    }
    if let Some(desired) = index::desired_drawers(&cfg.memory_db, &persona)? {
        if !ix.drawers_fresh(&desired)? {
            return None;
        }
    }

    let space = cfg.embeddings.space();
    let hybrid_space = match &space {
        Some(s) if cfg.embeddings.has_query_embedder() && embedding_count(&ix, s)? > 0 => Some(s),
        _ => None,
    };
    let hits = match hybrid_space {
        Some(s) => {
            let req = embed::request(&cfg.embeddings, query)?;
            let vec = embed::embed(&req)?;
            search::hybrid(&ix, query, &vec, scope, limit, s)?
        }
        None if cfg.graph.enabled => {
            search::search_expanded(&ix, query, scope, limit, cfg.graph.hops, cfg.graph.max_add)?
        }
        None => search::search(&ix, query, scope, limit)?,
    };
    out(&json::output(&persona, query, &hits));
    Some(0)
}

/// `embeddingCount(space)`.
fn embedding_count(ix: &index::Index, s: &config::Space) -> Option<i64> {
    let pred = if s.legacy_gemini {
        "(space_fingerprint = ? OR space_fingerprint IS NULL)"
    } else {
        "space_fingerprint = ?"
    };
    let mut n = 0;
    for t in ["note_embeddings", "turn_embeddings"] {
        n += ix
            .db
            .query_row(
                &format!("SELECT COUNT(*) AS c FROM {t} WHERE {pred}"),
                [&s.fingerprint],
                |r| r.get::<_, i64>(0),
            )
            .ok()?;
    }
    Some(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn other_forms_go_to_the_engine() {
        for args in [
            vec!["search"],
            vec!["search", "q", "--scope", "notes"],
            vec!["search", "q", "--limit", "1.5"],
            vec!["search", "q", "--limit", "-1"],
            vec!["search", "q", "x"],
            vec!["search", "007"],
            vec!["search", "--help"],
            vec!["search", "q", "--json"],
            vec!["get", "MEMORY.md"],
            vec!["index"],
        ] {
            assert!(run(&a(&args)).is_none(), "{args:?}");
        }
    }
}

//! `phantombot memory` (src/cli/memory.ts), native.
//!
//! The command tree, its help, usage errors and argument parser live in
//! `crate::cli`. `get`, `list`, `today`, `journal` and `drawers` always run
//! here. `search`, `index`, `capture`, `backup` and `restore` write (search
//! refreshes the index first), and until R9 the TypeScript engine stays the
//! live writer of `memory-index/<persona>.sqlite` and memory.sqlite, so at the
//! front door they run here only under `PHANTOMYARD_CONTRACT_ROUTE=memory`
//! (app/PLAN.md). The `pbot_memory` tool calls the same actions directly.
//!
//! One exception until R9: a plain `memory search` whose index is already
//! fresh is answered here read-only ([`live_search`]), and handed over when a
//! refresh would do something.
//!
//! One search pipeline ([`search`]) serves the three modes TypeScript picks
//! between: hybrid BM25 + vector when an embedder is configured and the index
//! holds vectors of its space, BM25 with link-graph expansion when that is on,
//! plain BM25 otherwise.

pub mod api;
pub mod backup;
pub mod capture;
pub(crate) mod config;
pub mod drawer_export;
pub mod drawer_import;
pub mod drawer_index;
pub mod drawer_ingest;
pub mod drawer_retire;
pub mod drawer_sync;
pub mod drawers;
mod drawers_cli;
pub(crate) mod embed;
pub mod embed_job;
pub mod heartbeat;
pub mod index;
pub(crate) mod index_cli;
pub mod index_refresh;
pub mod index_write;
pub mod journal;
pub mod journal_ingest;
pub mod journal_render;
pub(crate) mod json;
pub mod ledger;
mod migrate;
pub mod nightly_maintenance;
pub mod okf;
pub mod retrieval;
mod search;
pub mod store;
pub mod turn_index;

#[cfg(test)]
#[path = "heartbeat_tests.rs"]
mod heartbeat_tests;

use crate::cli::{self, ArgDef, ArgKind, CommandDef, Parent, Parsed, RawStr};
use crate::sandbox::sandbox_cli::forward_own_session;
use crate::vault::resolve::stopped;
use crate::vault::{err, out, parse, resolve};
use crate::version;

use api::Journal as _;

const HAND_OVER: i32 = i32::MIN;

pub fn run(args: &[String]) -> Option<i32> {
    let help = args.iter().any(|a| a == "--help" || a == "-h");
    if !help && !writes_routed() {
        if let Some((sub, rest)) = args.split_first() {
            if sub == "search" {
                return live_search(rest);
            }
        }
    }
    let code = cli::run_command(
        &MEMORY,
        args,
        Some(Parent {
            name: "phantombot",
            version: Some(version::VERSION),
        }),
    );
    if code == HAND_OVER {
        None
    } else {
        Some(code)
    }
}

/// Whether the front door runs the writing commands here (module docs).
fn writes_routed() -> bool {
    crate::contract_route("memory")
}

fn routed(p: &Parsed, action: fn(&Parsed) -> Option<i32>) -> i32 {
    if !writes_routed() {
        return HAND_OVER;
    }
    action(p).unwrap_or(HAND_OVER)
}

fn search_run(p: &Parsed) -> i32 {
    routed(p, |p| search_action(&search_input(p)))
}

fn index_run(p: &Parsed) -> i32 {
    routed(p, index_cli::run)
}

fn capture_run(p: &Parsed) -> i32 {
    routed(p, capture::run)
}

fn backup_run(p: &Parsed) -> i32 {
    routed(p, backup::backup_command)
}

fn restore_run(p: &Parsed) -> i32 {
    routed(p, backup::restore_command)
}

/// `resolvePersonaDir` plus the `existsSync` check: `--persona`, then
/// `PHANTOMBOT_PERSONA`, then the default. `Err` is the exit code after the
/// "not found" line; a name that is not a plain folder name is never found.
fn target(
    host: &resolve::Host,
    explicit: Option<&str>,
) -> Result<(String, std::path::PathBuf), i32> {
    let persona = explicit
        .or(host.env_persona.as_deref())
        .unwrap_or(&host.default_persona)
        .to_string();
    let dir = host.personas_dir.join(&persona);
    if !resolve::plain_name(&persona) || !dir.is_dir() {
        err(&format!(
            "persona '{persona}' not found at {}\n",
            dir.display()
        ));
        return Err(2);
    }
    Ok((persona, dir))
}

/// `resolvePersonaDir`: the persona and its directory, or `None` when
/// the host or the persona name cannot be used, with the error recorded.
fn context(p: &Parsed) -> Option<(String, std::path::PathBuf, config::SearchConfig)> {
    let host = resolve::host()?;
    let cfg = config::resolve()?;
    let explicit = match p.str_value("persona") {
        RawStr::Other => {
            resolve::fail("--persona takes one name".into());
            return None;
        }
        RawStr::Str(s) if !s.is_empty() => Some(s.to_string()),
        _ => None,
    };
    let persona = explicit
        .or(host.env_persona.clone())
        .unwrap_or_else(|| host.default_persona.clone());
    resolve::check_name(&persona)?;
    let dir = host.personas_dir.join(&persona);
    Some((persona, dir, cfg))
}

/// `safeJoin`: refuse absolute paths and anything that escapes the persona
/// directory, and keep the normalised relative form the "not found" message
/// and the drawer lookup read.
fn safe_join(dir: &std::path::Path, rel: &str) -> Option<(std::path::PathBuf, String)> {
    // `path.isAbsolute` is platform-specific: only Windows treats a leading
    // backslash or a `C:` drive as absolute; on Unix `C:foo` is a plain name.
    let absolute = rel.starts_with('/')
        || (cfg!(windows) && (rel.starts_with('\\') || rel.as_bytes().get(1) == Some(&b':')));
    if absolute {
        return None;
    }
    let sep = if cfg!(windows) { '\\' } else { '/' };
    let mut parts: Vec<&str> = Vec::new();
    for part in rel.split(|c| c == '/' || (cfg!(windows) && c == '\\')) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            p => parts.push(p),
        }
    }
    let shown = parts.join(&sep.to_string());
    // TypeScript: `relative(dir, target).startsWith("..")`.
    if shown.starts_with("..") {
        return None;
    }
    let mut target = dir.to_path_buf();
    for p in &parts {
        target.push(p);
    }
    Some((target, shown))
}

fn get_run(p: &Parsed) -> i32 {
    let Some((persona, dir, cfg)) = context(p) else {
        return HAND_OVER;
    };
    let rel = p.text("path").unwrap_or_default();
    let Some((target, shown)) = safe_join(&dir, &rel) else {
        err(&format!("refusing path outside persona dir: {rel}\n"));
        return 2;
    };
    if !target.exists() {
        // `drawers/<kind>/<id>.md` is what search returns for a drawer row,
        // and it exists only in the index — read the row itself.
        let slashed = shown.replace('\\', "/");
        if let Some(text) = read_drawer_path(&cfg.memory_db, &persona, &slashed) {
            out(&text);
            return 0;
        }
        err(&format!("not found: {shown}\n"));
        return 1;
    }
    let bytes = match std::fs::read(&target) {
        Ok(b) => b,
        Err(e) => return stopped(e),
    };
    out(&String::from_utf8_lossy(&bytes));
    0
}

/// `readDrawerPath` + `renderDrawerEntry`: the row a `drawers/...` path names,
/// as `memory get` prints it, or `None` when the path names no row of this
/// persona.
fn read_drawer_path(db: &std::path::Path, persona: &str, rel: &str) -> Option<String> {
    let rest = rel.strip_prefix("drawers/")?;
    let (kind, file) = rest.split_once('/')?;
    if kind.is_empty() || !kind.bytes().all(|b| b.is_ascii_lowercase()) {
        return None;
    }
    let id = file.strip_suffix(".md")?;
    if id.is_empty() || id.contains('/') {
        return None;
    }
    let kind = api::DrawerKind::parse(kind)?;
    // TypeScript's `if (!existsSync(dbPath)) return undefined;`: a read must
    // not create the host database (or its -wal/-shm sidecars).
    if !db.exists() {
        return None;
    }
    let st = store::open(db).ok()?;
    let entry = st.drawer_get(id).ok()??;
    if entry.persona != persona || entry.kind != kind {
        return None;
    }
    let body = format!(
        "{} [{}]\n\n{}\n",
        entry.kind.as_str(),
        entry.id,
        crate::js::trim(&entry.content)
    );
    Some(format!(
        "{}\n\nstatus: {}\n",
        body.trim_end(),
        entry.status.as_str()
    ))
}

fn list_run(p: &Parsed) -> i32 {
    let Some((_persona, dir, _cfg)) = context(p) else {
        return HAND_OVER;
    };
    let rel = p.text("path").unwrap_or_default();
    let Some((target, shown)) = safe_join(&dir, &rel) else {
        err(&format!("refusing path outside persona dir: {rel}\n"));
        return 2;
    };
    if !target.exists() {
        err(&format!("not found: {shown}\n"));
        return 1;
    }
    let rd = match std::fs::read_dir(&target) {
        Ok(r) => r,
        Err(e) => return stopped(e),
    };
    let mut text = String::new();
    for entry in rd {
        let e = match entry {
            Ok(e) => e,
            Err(e) => return stopped(e),
        };
        let name = e.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') {
            continue;
        }
        text.push_str(if e.file_type().is_ok_and(|t| t.is_dir()) {
            "d  "
        } else {
            "f  "
        });
        text.push_str(&name);
        text.push('\n');
    }
    out(&text);
    0
}

fn today_run(p: &Parsed) -> i32 {
    let Some((persona, dir, _cfg)) = context(p) else {
        return HAND_OVER;
    };
    if !dir.is_dir() {
        err(&format!(
            "persona '{persona}' not found at {}\n",
            dir.display()
        ));
        return 2;
    }
    let iso = crate::js::iso(crate::js::now_ms());
    let date = &iso[..10];
    let mem_dir = dir.join("memory");
    if let Err(e) = std::fs::create_dir_all(&mem_dir) {
        return stopped(e);
    }
    out(&format!(
        "{}\n",
        mem_dir.join(format!("{date}.md")).display()
    ));
    0
}

/// `runMemoryJournal` (src/cli/memory.ts): `--absorb` a day's markdown into
/// rows, `--render` the closed days, `--export <dir>` every day back out as
/// markdown, or print one day (`# <date>` + one rendered row per line).
/// Behind `PHANTOMYARD_CONTRACT_ROUTE=memory` until R9, like the other R1
/// writes: the TypeScript engine stays the live writer of the memory db.
fn journal_run(p: &Parsed) -> i32 {
    if !crate::contract_route("memory") {
        return HAND_OVER;
    }
    let Some((persona, dir, cfg)) = context(p) else {
        return HAND_OVER;
    };
    if !dir.is_dir() {
        err(&format!(
            "persona '{persona}' not found at {}\n",
            dir.display()
        ));
        return 2;
    }
    let date_arg = match p.str_value("date") {
        RawStr::Absent => None,
        RawStr::Str(s) => Some(s.to_string()),
        RawStr::Other => return stopped("--date takes one value"),
    };
    let today: String = crate::js::iso(crate::js::now_ms())
        .chars()
        .take(10)
        .collect();
    let st = match store::open(&cfg.memory_db) {
        Ok(s) => s,
        Err(e) => return stopped(e),
    };
    let json = p.truthy("json");

    if p.truthy("absorb") {
        let date = date_arg.clone().unwrap_or_else(|| today.clone());
        let r = match journal_ingest::absorb_day(&st, &dir, &persona, &date) {
            Ok(r) => r,
            Err(e) => return stopped(e),
        };
        if json {
            out(&format!("{}\n", json::journal_ingest(r.as_ref())));
        } else {
            match &r {
                None => out(&format!("no memory/{date}.md to absorb\n")),
                Some(r) => out(&format!(
                    "{}.md: {} parsed, {} new, {} already filed\n",
                    r.date, r.parsed, r.inserted, r.merged
                )),
            }
        }
        return 0;
    }

    if p.truthy("render") {
        let now = std::time::SystemTime::now();
        let r = match journal_render::render_closed_days(&st, &dir, &persona, &today, now, None) {
            Ok(r) => r,
            Err(e) => return stopped(e),
        };
        if json {
            out(&format!("{}\n", json::journal_render(&r)));
        } else {
            out(&format!(
                "rendered {}, pruned {}, failed {}, backlog {} day(s)\n",
                r.rendered.len(),
                r.pruned.len(),
                r.failed.len(),
                r.backlog_days
            ));
            for d in &r.rendered {
                out(&format!("  rendered memory/{d}.md\n"));
            }
            for d in &r.pruned {
                out(&format!("  pruned rows for {d}\n"));
            }
            for d in &r.failed {
                out(&format!("  FAILED {d} (rows kept)\n"));
            }
        }
        return if r.failed.is_empty() { 0 } else { 1 };
    }

    if let Some(target) = p.truthy_text("export") {
        if let Err(e) = std::fs::create_dir_all(&target) {
            return stopped(e);
        }
        let dates = match st.journal_dates(&persona) {
            Ok(d) => d,
            Err(e) => return stopped(e),
        };
        let mut days = 0usize;
        for date in dates {
            let entries = match st.by_date(&persona, &date) {
                Ok(e) => e,
                Err(e) => return stopped(e),
            };
            let path = std::path::Path::new(&target).join(format!("{date}.md"));
            if let Err(e) = std::fs::write(&path, journal::render_day(&date, &entries)) {
                return stopped(e);
            }
            days += 1;
            out(&format!("{date}.md: {} entries\n", entries.len()));
        }
        out(&format!("exported {days} day(s) to {target}\n"));
        return 0;
    }

    let date = date_arg.unwrap_or_else(|| today.clone());
    let entries = match st.by_date(&persona, &date) {
        Ok(e) => e,
        Err(e) => return stopped(e),
    };
    if json {
        out(&format!("{}\n", json::journal_entries(&entries)));
        return 0;
    }
    if entries.is_empty() {
        // Not an error: an empty day is the normal state of a day that has not
        // happened yet. Say which day, so a mistyped date is obvious.
        out(&format!(
            "no journal entries for {date} (persona {persona})\n"
        ));
        return 0;
    }
    out(&format!("# {date}\n"));
    for e in &entries {
        out(&format!("{}\n", journal::render_entry(e)));
    }
    0
}

const SEARCH_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "query",
        kind: ArgKind::Positional,
        required: true,
        description: "What to search for.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "persona",
        kind: ArgKind::String,
        required: false,
        description:
            "Persona name (default: PHANTOMBOT_PERSONA env, then the configured default persona).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "scope",
        kind: ArgKind::String,
        required: false,
        description: "memory | kb | all (default: all)",
        default: Some("all"),
        alias: None,
    },
    ArgDef {
        name: "limit",
        kind: ArgKind::String,
        required: false,
        description: "max results (default 5)",
        default: Some("5"),
        alias: None,
    },
];

const PATH_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "path",
        kind: ArgKind::Positional,
        required: true,
        description: "Persona-relative path.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "persona",
        kind: ArgKind::String,
        required: false,
        description: "Persona name.",
        default: None,
        alias: None,
    },
];

const LIST_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "path",
        kind: ArgKind::Positional,
        required: true,
        description: "Persona-relative subdir.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "persona",
        kind: ArgKind::String,
        required: false,
        description: "Persona name.",
        default: None,
        alias: None,
    },
];

const PERSONA_ARGS: &[ArgDef] = &[ArgDef {
    name: "persona",
    kind: ArgKind::String,
    required: false,
    description: "Persona name.",
    default: None,
    alias: None,
}];

const JOURNAL_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "persona",
        kind: ArgKind::String,
        required: false,
        description: "Persona name.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "date",
        kind: ArgKind::String,
        required: false,
        description: "Day to print (YYYY-MM-DD). Default today.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "export",
        kind: ArgKind::String,
        required: false,
        description: "Write every day back out as markdown into this directory.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "absorb",
        kind: ArgKind::Boolean,
        required: false,
        description: "Absorb memory/<date>.md into rows now (default today).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "render",
        kind: ArgKind::Boolean,
        required: false,
        description: "Render + prune closed days now instead of waiting for the nightly.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "json",
        kind: ArgKind::Boolean,
        required: false,
        description: "JSON output.",
        default: None,
        alias: None,
    },
];

const INDEX_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "persona",
        kind: ArgKind::String,
        required: false,
        description: "Persona name.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "rebuild",
        kind: ArgKind::Boolean,
        required: false,
        description: "Drop and re-index from scratch.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "no-embed",
        kind: ArgKind::Boolean,
        required: false,
        description: "Skip embedding pass (FTS only).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "turns",
        kind: ArgKind::Boolean,
        required: false,
        description: "Force-flush unindexed conversation turn tails (all conversations) instead of the notes/KB index.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "reembed",
        kind: ArgKind::Boolean,
        required: false,
        description: "Clear and rebuild only note/turn embeddings; preserve source files, raw turns, and FTS.",
        default: None,
        alias: None,
    },
];

const CAPTURE_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "text",
        kind: ArgKind::Positional,
        required: true,
        description: "The thing worth keeping.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "tag",
        kind: ArgKind::String,
        required: true,
        description: "Tag (decision | lesson | person | commitment | norm). Repeatable for multi-tag. `norm` records what is ROUTINE in the owner's world — it briefs the threat judge so it doesn't cry wolf on normal operations.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "persona",
        kind: ArgKind::String,
        required: false,
        description: "Persona name.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "conversation",
        kind: ArgKind::String,
        required: false,
        description: "Conversation key this capture belongs to (default cli:default).",
        default: None,
        alias: None,
    },
];

const BACKUP_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "list",
        kind: ArgKind::Boolean,
        required: false,
        description: "List restore points with each one's integrity verdict.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "keep",
        kind: ArgKind::String,
        required: false,
        description: "How many restore points to keep.",
        default: None,
        alias: None,
    },
];

const RESTORE_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "from",
        kind: ArgKind::String,
        required: false,
        description: "Restore point to restore from.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "list",
        kind: ArgKind::Boolean,
        required: false,
        description: "List restore points instead of restoring.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "yes",
        kind: ArgKind::Boolean,
        required: false,
        description: "Confirm the swap. Without it, nothing is written.",
        default: None,
        alias: None,
    },
];

const DRAWERS_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "persona",
        kind: ArgKind::String,
        required: false,
        description: "Persona name.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "kind",
        kind: ArgKind::String,
        required: false,
        description: "One drawer (people | decisions | lessons | commitments | norms). Default: all five.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "limit",
        kind: ArgKind::String,
        required: false,
        description: "Max entries per drawer.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "offset",
        kind: ArgKind::String,
        required: false,
        description: "Skip this many ranked entries per drawer (page with --limit).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "sync",
        kind: ArgKind::Boolean,
        required: false,
        description: "Project the markdown drawers into rows before listing.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "force",
        kind: ArgKind::Boolean,
        required: false,
        description: "Re-ingest even when a drawer's content hash is unchanged.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "file",
        kind: ArgKind::String,
        required: false,
        description: "File one entry into the drawer named by --kind. Idempotent: re-filing the same text reaffirms it.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "discharge",
        kind: ArgKind::String,
        required: false,
        description: "Close the commitment with this id as MET. It stays queryable but stops being injected.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "expire",
        kind: ArgKind::String,
        required: false,
        description: "Close the commitment with this id as MISSED (its window passed unmet).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "export",
        kind: ArgKind::String,
        required: false,
        description: "Render the drawer(s) back to markdown into this directory, or '-' for stdout.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "with-id",
        kind: ArgKind::Boolean,
        required: false,
        description: "With --export: append a <!-- id: kind:hexid --> marker to every entry, so the file can be hand-edited and re-filed with --import.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "import",
        kind: ArgKind::String,
        required: false,
        description: "Read drawer markdown back in from this directory (as produced by --export --with-id), or '-' for stdin. Unmarked or unchanged lines file/reaffirm as usual; a changed marked line supersedes the row it names.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "retire",
        kind: ArgKind::Boolean,
        required: false,
        description: "Archive and remove the markdown drawer file(s) whose content is proven filed and re-renderable.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "json",
        kind: ArgKind::Boolean,
        required: false,
        description: "JSON output.",
        default: None,
        alias: None,
    },
];

const SEARCH: CommandDef = CommandDef {
    name: "search",
    description: "Search memory/ and kb/: hybrid BM25+vector when an embedding provider is set, else OKF field-weighted BM25 with link-graph expansion.",
    args: SEARCH_ARGS,
    subcommands: &[],
    run: Some(search_run),
};

const GET: CommandDef = CommandDef {
    name: "get",
    description: "Cat a persona-relative file.",
    args: PATH_ARGS,
    subcommands: &[],
    run: Some(get_run),
};

const LIST: CommandDef = CommandDef {
    name: "list",
    description: "List files in a persona-relative subdir.",
    args: LIST_ARGS,
    subcommands: &[],
    run: Some(list_run),
};

const TODAY: CommandDef = CommandDef {
    name: "today",
    description: "Print today's daily-file path (creates memory/ if absent).",
    args: PERSONA_ARGS,
    subcommands: &[],
    run: Some(today_run),
};

const JOURNAL: CommandDef = CommandDef {
    name: "journal",
    description: "The daily journal table: print a day, --export it as markdown, --absorb a hand-edited daily file, or --render closed days now.",
    args: JOURNAL_ARGS,
    subcommands: &[],
    run: Some(journal_run),
};

const INDEX: CommandDef = CommandDef {
    name: "index",
    description: "Refresh FTS5 + embeddings (incremental by default; --rebuild for from-scratch; --reembed for a full derived-vector rebuild; --no-embed to skip vectors).",
    args: INDEX_ARGS,
    subcommands: &[],
    run: Some(index_run),
};

const CAPTURE: CommandDef = CommandDef {
    name: "capture",
    description: "Append a tagged line to today's daily file and record the capture (decision | lesson | person | commitment | norm).",
    args: CAPTURE_ARGS,
    subcommands: &[],
    run: Some(capture_run),
};

const BACKUP: CommandDef = CommandDef {
    name: "backup",
    description:
        "Take a verified snapshot of the memory database, or --list the restore points that exist.",
    args: BACKUP_ARGS,
    subcommands: &[],
    run: Some(backup_run),
};

const RESTORE: CommandDef = CommandDef {
    name: "restore",
    description: "Restore the memory database from a snapshot (stop phantombot first).",
    args: RESTORE_ARGS,
    subcommands: &[],
    run: Some(restore_run),
};

const DRAWERS: CommandDef = CommandDef {
    name: "drawers",
    description: "Show the ranked drawer rows every turn is shown; file, close (--discharge/--expire), export or import entries.",
    args: DRAWERS_ARGS,
    subcommands: &[],
    run: Some(drawers_run),
};

/// `phantombot memory drawers`: the ranked rows, file/close/export/import/
/// retire/sync ([`drawers_cli`]).
fn drawers_run(p: &Parsed) -> i32 {
    drawers_cli::run(p)
}

const MEMORY: CommandDef = CommandDef {
    name: "memory",
    description: "Search, read, capture, list, index or back up this persona's memory.",
    args: &[],
    subcommands: &[
        SEARCH, GET, LIST, TODAY, JOURNAL, INDEX, CAPTURE, DRAWERS, BACKUP, RESTORE,
    ],
    run: None,
};

/// `memoryIndexPath(persona)`.
pub(crate) fn index_path(persona: &str) -> std::path::PathBuf {
    crate::paths::xdg_data_home()
        .join("phantombot")
        .join("memory-index")
        .join(format!("{persona}.sqlite"))
}

/// The plain form only, read-only, over an index a refresh would leave as it
/// is; `None` hands every other search to TypeScript.
fn live_search(rest: &[String]) -> Option<i32> {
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
    let cfg = config::resolve()?;
    let persona = a
        .value("persona")
        .or(host.env_persona.as_deref())
        .unwrap_or(&host.default_persona)
        .to_string();
    resolve::check_name(&persona)?;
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
    // A failed query embed is TypeScript's to ask again and report.
    let vector = match vector_space(&ix, &cfg)? {
        None => None,
        Some(space) => {
            let req = embed::request(&cfg.embeddings, query)?;
            Some((space, embed::embed(&req)?))
        }
    };
    let hits = find(&ix, &cfg, query, scope, limit, vector)?;
    out(&json::output(&persona, query, &hits));
    Some(0)
}

/// `RunSearchInput` for [`search_action`].
#[derive(Clone, Debug, PartialEq)]
pub struct SearchInput {
    pub query: String,
    pub scope: Option<String>,
    pub limit: usize,
    pub persona: Option<String>,
}

fn search_input(p: &Parsed) -> SearchInput {
    let limit = crate::mcp::js_number(&p.text("limit").unwrap_or_default());
    SearchInput {
        query: p.text("query").unwrap_or_default(),
        scope: p.text("scope"),
        limit: if limit.is_finite() && limit > 0.0 {
            limit.floor() as usize
        } else {
            5
        },
        persona: p.truthy_text("persona"),
    }
}

/// `runMemorySearch`: bring the index up to date, then search it. `None` = a
/// host or config state the shared resolver does not take.
pub(crate) fn search_action(input: &SearchInput) -> Option<i32> {
    let mut operation = serde_json::json!({ "kind": "memory-search", "query": input.query });
    if input.limit > 0 {
        operation["limit"] = input.limit.into();
    }
    if let Some(code) = forward_own_session(&operation) {
        return Some(code);
    }
    let host = resolve::host()?;
    let cfg = config::resolve()?;
    let (persona, dir) = match target(&host, input.persona.as_deref()) {
        Ok(t) => t,
        Err(code) => return Some(code),
    };
    Some(search_persona(&cfg, &persona, &dir, input))
}

/// The search itself, on a config already loaded: prints the JSON answer and
/// returns the exit code.
pub(crate) fn search_persona(
    cfg: &config::SearchConfig,
    persona: &str,
    dir: &std::path::Path,
    input: &SearchInput,
) -> i32 {
    let ix_path = index_path(persona);
    if let Err(e) = refresh_for_search(&ix_path, dir, &cfg.memory_db, persona) {
        cli::show_thrown(&format!("memory index refresh failed: {e}"));
        return 1;
    }
    let query = input.query.as_str();
    let scope = input.scope.as_deref().unwrap_or("all");
    let hits = index::open(&ix_path).and_then(|ix| {
        let vector = match vector_space(&ix, cfg)? {
            None => None,
            Some(space) => match embed::embed_text(&cfg.embeddings, false, query) {
                Ok(vec) => Some((space, vec)),
                Err(e) => {
                    err(&format!(
                        "(query embed failed: {e}; falling back to FTS-only)\n"
                    ));
                    None
                }
            },
        };
        find(&ix, cfg, query, scope, input.limit, vector)
    });
    let Some(hits) = hits else {
        cli::show_thrown(&format!(
            "the memory index could not be read: {}",
            ix_path.display()
        ));
        return 1;
    };
    out(&json::output(persona, query, &hits));
    0
}

/// The space to search vectors in: `Some(None)` when there is no query
/// embedder or the index holds no vectors of its space.
fn vector_space(ix: &index::Index, cfg: &config::SearchConfig) -> Option<Option<config::Space>> {
    Some(match cfg.embeddings.space() {
        Some(s) if cfg.embeddings.has_query_embedder() && embedding_count(ix, &s)? > 0 => Some(s),
        _ => None,
    })
}

/// Hybrid with a query vector, else BM25 (graph-expanded when that is on).
fn find(
    ix: &index::Index,
    cfg: &config::SearchConfig,
    query: &str,
    scope: &str,
    limit: usize,
    vector: Option<(config::Space, Vec<f32>)>,
) -> Option<Vec<search::Hit>> {
    match vector {
        Some((s, vec)) => search::hybrid(ix, query, &vec, scope, limit, &s),
        None if cfg.graph.enabled => {
            search::search_expanded(ix, query, scope, limit, cfg.graph.hops, cfg.graph.max_add)
        }
        None => search::search(ix, query, scope, limit),
    }
}

/// `ix.refreshStale(dir)` then `syncDrawersInto`. A drawer sync that fails is
/// skipped: the search still runs over files and turns.
fn refresh_for_search(
    index_path: &std::path::Path,
    persona_dir: &std::path::Path,
    memory_db: &std::path::Path,
    persona: &str,
) -> Result<(), String> {
    let ix = index_write::open(index_path).map_err(|e| e.to_string())?;
    ix.refresh_stale(persona_dir, false)
        .map_err(|e| e.to_string())?;
    if memory_db.exists() {
        if let Ok(st) = store::open(memory_db) {
            let _ = drawer_index::sync_drawer_index(&ix, &st, persona);
        }
    }
    Ok(())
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
            vec!["search", "q", "--json"],
            vec!["journal"],
            vec!["drawers", "--json"],
            vec!["index"],
        ] {
            assert!(run(&a(&args)).is_none(), "{args:?}");
        }
    }

    #[test]
    fn help_renders_from_the_tree() {
        // citty renders usage for the deepest named subcommand; the exit is 0.
        for args in [vec!["--help"], vec!["get", "--help"], vec!["search", "-h"]] {
            assert_eq!(run(&a(&args)), Some(0), "{args:?}");
        }
    }

    #[test]
    fn a_search_refresh_leaves_files_and_drawers_fresh() {
        let root = std::env::temp_dir().join(format!(
            "phantombot-search-refresh-{}-{}",
            std::process::id(),
            crate::js::now_ms()
        ));
        let (dir, db, ix) = (
            root.join("p"),
            root.join("memory.sqlite"),
            root.join("ix.sqlite"),
        );
        std::fs::create_dir_all(dir.join("kb")).unwrap();
        std::fs::write(dir.join("kb/a.md"), "# Alpha\nzebra crossing\n").unwrap();
        store::open(&db)
            .unwrap()
            .drawer_file_entry(&drawers::FileDrawerEntry {
                persona: "p".into(),
                kind: Some(api::DrawerKind::Lessons),
                content: "never feed the giraffe".into(),
                ..Default::default()
            })
            .unwrap();
        refresh_for_search(&ix, &dir, &db, "p").unwrap();
        let reader = index::open(&ix).unwrap();
        assert_eq!(reader.files_fresh(&dir), Some(true));
        let desired = index::desired_drawers(&db, "p").unwrap().unwrap();
        assert_eq!(desired.len(), 1);
        assert_eq!(reader.drawers_fresh(&desired), Some(true));
        let paths = |q: &str| -> Vec<String> {
            search::search(&reader, q, "all", 5)
                .unwrap()
                .iter()
                .map(|h| h.path.clone())
                .collect()
        };
        assert_eq!(paths("zebra"), vec!["kb/a.md"]);
        assert_eq!(paths("giraffe").len(), 1);
        drop(reader);

        // A second file written later is found by the next refresh.
        std::fs::write(dir.join("kb/b.md"), "# Beta\nwalrus\n").unwrap();
        refresh_for_search(&ix, &dir, &db, "p").unwrap();
        let reader = index::open(&ix).unwrap();
        assert_eq!(reader.files_fresh(&dir), Some(true));
        let _ = std::fs::remove_dir_all(&root);
    }
}

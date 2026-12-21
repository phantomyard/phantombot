//! R1 write commands not owned by a read path: `memory capture`,
//! `memory backup` and `memory restore` (src/cli/memory.ts +
//! src/memory/dbBackup.ts), routed only behind `PHANTOMYARD_CONTRACT_ROUTE`
//! (app/PLAN.md: R1-R8 are not routed before R9).

use std::path::Path;
use std::time::SystemTime;

use super::api::{AppendJournal, JournalSource, TurnStore};
use super::backup::{
    backup_memory_db, check_integrity, list_restore_points, restore_memory_db, BackupInput,
    BackupStatus,
};
use super::config;
use super::config::{SearchConfig, DEFAULT_GEMINI_MAX_CHUNK_CHARS};
use super::embed_job::{run_embed_job, ConfigEmbedder, RunEmbedJobInput};
use super::heartbeat::tag_to_drawer;
use super::index_write;
use super::journal_ingest::write_journal_entry;
use super::store;
use crate::js;
use crate::vault::{err, out, parse, resolve};

/// `TAG_TO_DRAWER` keys, sorted (the error message lists them).
const VALID_TAGS: [&str; 10] = [
    "commitment",
    "commitments",
    "decision",
    "decisions",
    "lesson",
    "lessons",
    "norm",
    "norms",
    "people",
    "person",
];

struct CaptureArgs<'a> {
    text: &'a str,
    tags: Vec<&'a str>,
    persona: Option<&'a str>,
    conversation: Option<&'a str>,
}

/// citty's `capture` shape: one positional and repeatable `--tag`, plus
/// optional `--persona` / `--conversation`. Any other shape is TypeScript's.
fn parse_capture(args: &[String]) -> Option<CaptureArgs<'_>> {
    let mut positionals: Vec<&str> = Vec::new();
    let mut tags: Vec<&str> = Vec::new();
    let mut persona: Option<&str> = None;
    let mut conversation: Option<&str> = None;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if let Some(flag) = a.strip_prefix("--") {
            let (name, inline) = match flag.split_once('=') {
                Some((n, v)) => (n, Some(v)),
                None => (flag, None),
            };
            let value = match inline {
                Some(v) => v,
                None => {
                    i += 1;
                    args.get(i).map(String::as_str)?
                }
            };
            if !crate::vault::plain_value(value) {
                return None;
            }
            match name {
                "tag" => tags.push(value),
                "persona" => {
                    if persona.is_some() {
                        return None;
                    }
                    persona = Some(value);
                }
                "conversation" => {
                    if conversation.is_some() {
                        return None;
                    }
                    conversation = Some(value);
                }
                _ => return None,
            }
        } else {
            if !crate::vault::plain_value(a) || !positionals.is_empty() {
                return None;
            }
            positionals.push(a);
        }
        i += 1;
    }
    let text = *positionals.first()?;
    Some(CaptureArgs {
        text,
        tags,
        persona,
        conversation,
    })
}

/// `memory capture <text> --tag <tag>...`
pub fn capture(rest: &[String]) -> Option<i32> {
    // forwardToSandboxSession: a sandboxed turn's capture goes to its broker.
    if std::env::var_os("PHANTOMBOT_SECURITY_SESSION").is_some() {
        return None;
    }
    let a = parse_capture(rest)?;
    let host = resolve::host()?;
    let cfg = config::resolve(&host)?;

    let persona = a
        .persona
        .or(host.env_persona.as_deref())
        .unwrap_or(&host.default_persona)
        .to_string();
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

    let text = js::trim(a.text);
    if text.is_empty() {
        err("memory capture: empty text\n");
        return Some(2);
    }

    let tags: Vec<String> = a
        .tags
        .iter()
        .map(|t| js::trim(t).to_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    if tags.is_empty() {
        err("memory capture: at least one --tag is required\n");
        return Some(2);
    }
    for tag in &tags {
        if tag_to_drawer(tag).is_none() {
            err(&format!(
                "memory capture: unknown tag '{tag}'. Valid tags: {}\n",
                VALID_TAGS.join(", ")
            ));
            return Some(2);
        }
    }

    let now_ms = js::now_ms();
    let iso = js::iso(now_ms);
    let date = iso[..10].to_string();
    let mem_dir = dir.join("memory");
    let _ = std::fs::create_dir_all(&mem_dir);
    let daily_path = mem_dir.join(format!("{date}.md"));

    let env_conv = std::env::var("PHANTOMBOT_CONVERSATION").ok();
    let conversation = a
        .conversation
        .map(str::to_string)
        .or_else(|| {
            env_conv
                .as_deref()
                .map(js::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "cli:default".into());

    let wrote = write_journal_entry(
        &cfg.memory_db,
        &dir,
        &AppendJournal {
            persona: persona.clone(),
            date: date.clone(),
            content: text.to_string(),
            tags: tags.clone(),
            source: JournalSource::SelfWritten,
            conversation: Some(conversation.clone()),
            created_at: Some(SystemTime::now()),
        },
        None,
        false,
    );
    if !wrote {
        if !daily_path.exists() {
            let _ = std::fs::write(&daily_path, format!("# {date}\n"));
        }
        let stamp = format!("{}Z", &iso[11..16]);
        let line = format!("- [{}] {text} · {stamp}\n", tags.join(","));
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&daily_path)
        {
            let _ = f.write_all(line.as_bytes());
        }
    }

    // Record the capture so the nudge counter and `doctor` can see it.
    match store::open(&cfg.memory_db) {
        Ok(s) => {
            if let Err(e) = s.append_capture(&persona, &conversation, &tags) {
                err(&format!("memory capture: capture log failed: {e}\n"));
                return Some(1);
            }
        }
        Err(e) => {
            err(&format!("memory capture: capture log failed: {e}\n"));
            return Some(1);
        }
    }

    index_after_capture(&cfg, &persona, &dir);

    out(&format!(
        "memory capture: tags={} conv={conversation} persona={persona} ok\n",
        tags.join(",")
    ));
    Some(0)
}

/// `indexAfterCapture`: refresh the FTS index and, when embeddings are
/// configured, embed the new chunk. Never fails the capture.
fn index_after_capture(cfg: &SearchConfig, persona: &str, dir: &Path) {
    let path = super::index_path(persona);
    let result = (|| -> Result<(), String> {
        let ix = index_write::open(&path).map_err(|e| e.to_string())?;
        ix.refresh_stale(dir, false).map_err(|e| e.to_string())?;
        if let Some(embedder) = ConfigEmbedder::new(&cfg.embeddings) {
            let max = cfg
                .embeddings
                .document_chunk_chars()
                .unwrap_or(DEFAULT_GEMINI_MAX_CHUNK_CHARS);
            let space = embedder.space.clone();
            run_embed_job(RunEmbedJobInput {
                persona_dir: dir,
                index: &ix,
                embedder: &embedder,
                max_chunk_chars: max,
                force: false,
                space: space.as_ref(),
                on_progress: None,
            })?;
        }
        Ok(())
    })();
    if let Err(msg) = result {
        crate::log::warn(
            &format!("memory capture: index-on-write failed (non-fatal): {msg}"),
            &[],
        );
    }
}

fn open_config() -> Option<SearchConfig> {
    let host = resolve::host()?;
    config::resolve(&host)
}

fn kb(bytes: u64) -> f64 {
    (bytes as f64 / 1024.0).round()
}

fn list_restore_points_output(db_path: &Path) -> i32 {
    let health = check_integrity(db_path);
    let status = if health.ok {
        "ok".to_string()
    } else {
        format!("UNHEALTHY ({})", health.detail)
    };
    out(&format!("live: {} — {status}\n", db_path.display()));
    let points = list_restore_points(db_path);
    if points.is_empty() {
        out("no restore points yet — the nightly takes one per sweep\n");
        return 0;
    }
    for p in points {
        let v = check_integrity(&p.path);
        let verdict = if v.ok {
            "ok".to_string()
        } else {
            format!("UNHEALTHY ({})", v.detail)
        };
        out(&format!(
            "{}  {} KB  {}  {}\n",
            js::iso(p.taken_at as f64),
            kb(p.bytes) as i64,
            verdict,
            p.path.display()
        ));
    }
    0
}

/// `memory backup [--list] [--keep N]`
pub fn backup(rest: &[String]) -> Option<i32> {
    let a = parse(rest, 0, &[], &["keep"], &["list"])?;
    let cfg = open_config()?;
    let db_path = cfg.memory_db;
    if a.has("list") {
        return Some(list_restore_points_output(&db_path));
    }
    let keep = a.value("keep").and_then(|v| {
        let n: f64 = v.parse().ok()?;
        (n.is_finite() && n > 0.0).then(|| n.floor() as usize)
    });
    let r = backup_memory_db(BackupInput {
        db_path: &db_path,
        keep,
        now_ms: js::now_ms() as i64,
        coalesce_ms: None,
        lock_wait_ms: None,
    });
    match r.status {
        BackupStatus::Taken => {
            let pruned = if r.pruned.is_empty() {
                String::new()
            } else {
                format!(", {} rotated out", r.pruned.len())
            };
            out(&format!(
                "snapshot {} ({} KB){pruned}\n",
                r.path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default(),
                kb(r.bytes.unwrap_or(0)) as i64
            ));
            Some(0)
        }
        BackupStatus::Fresh => {
            out(&format!(
                "another snapshot of {} is already in flight — nothing taken. Check 'phantombot memory backup --list'.\n",
                db_path.display()
            ));
            Some(0)
        }
        BackupStatus::Skipped => {
            out(&format!("no memory database at {}\n", db_path.display()));
            Some(1)
        }
        BackupStatus::Refused => {
            out(&format!(
                "REFUSED: {} fails its integrity check ({}).\nExisting restore points were left untouched — recover with 'phantombot memory restore --list'.\n",
                db_path.display(),
                r.integrity.detail
            ));
            Some(1)
        }
    }
}

/// `memory restore --from <point> --yes | --list`
pub fn restore(rest: &[String]) -> Option<i32> {
    let a = parse(rest, 0, &["from"], &[], &["list", "yes"])?;
    let from = a.value("from");
    if a.has("list") || from.is_none() {
        if !a.has("list") {
            out("--from <restore point> is required. Available points:\n");
        }
        let cfg = open_config()?;
        return Some(list_restore_points_output(&cfg.memory_db));
    }
    let from = from.unwrap();
    let cfg = open_config()?;
    let db_path = cfg.memory_db;
    if !a.has("yes") {
        out(&format!(
            "This replaces {} with {from}.\nStop phantombot first ('phantombot stop'), then re-run with --yes.\nThe current database is moved aside, not deleted.\n",
            db_path.display()
        ));
        return Some(1);
    }
    match restore_memory_db(&db_path, Path::new(from), js::now_ms() as i64) {
        Ok(r) => {
            out(&format!(
                "restored {} from {} ({} KB)\n",
                db_path.display(),
                r.restored_from.display(),
                kb(r.bytes) as i64
            ));
            if let Some(prev) = &r.previous_at {
                out(&format!("previous database kept at {}\n", prev.display()));
            }
            out("start phantombot again with 'phantombot start'\n");
            Some(0)
        }
        Err(msg) => {
            out(&format!("restore failed: {msg}\n"));
            Some(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn capture_parses_repeatable_tags_and_hands_off_the_rest() {
        let argv = a(&[
            "hello world",
            "--tag",
            "decision",
            "--tag=lesson",
            "--persona",
            "kai",
            "--conversation",
            "tick:1",
        ]);
        let got = parse_capture(&argv).unwrap();
        assert_eq!(got.text, "hello world");
        assert_eq!(got.tags, vec!["decision", "lesson"]);
        assert_eq!(got.persona, Some("kai"));
        assert_eq!(got.conversation, Some("tick:1"));
        for bad in [
            vec!["hello", "--tag"],
            vec!["hello", "--tag", "decision", "extra"],
            vec!["hello", "--tag", "decision", "--tag"],
            vec!["hello", "--tag", "decision", "--unknown", "x"],
            vec![
                "hello",
                "--tag",
                "decision",
                "--persona",
                "a",
                "--persona",
                "b",
            ],
            vec!["007", "--tag", "decision"],
        ] {
            let argv = a(&bad);
            assert!(parse_capture(&argv).is_none(), "{bad:?}");
        }
    }
}

//! `phantombot memory capture` (src/cli/memory.ts `runMemoryCapture`), ported
//! for R1 (#861) behind `PHANTOMYARD_CONTRACT_ROUTE=memory`.
//!
//! A sandboxed session forwards the capture to its broker. `None` is left for
//! host and config states the shared resolver does not take
//! ([`super::config`], [`crate::vault::resolve`]).
//!
//! One row, whatever the tag count: [`write_journal_entry`] files the journal
//! row and publishes the open day to the search index; the capture is then
//! recorded in `capture_log` and the index gets its incremental refresh plus
//! the embed job, best-effort (a failure there never fails the capture).

use std::io::Write;
use std::path::Path;
use std::time::SystemTime;

use serde_json::json;

use super::api::{AppendJournal, JournalSource, TurnStore};
use super::config::{SearchConfig, DEFAULT_GEMINI_MAX_CHUNK_CHARS};
use super::embed_job::{run_embed_job, ConfigEmbedder, RunEmbedJobInput};
use super::heartbeat::tag_to_drawer;
use super::journal_ingest::write_journal_entry;
use super::store;
use crate::cli::{show_thrown, Parsed};
use crate::sandbox::sandbox_cli::forward_own_session;
use crate::vault::{err, out, resolve};

/// `RunCaptureInput`: the typed request, whichever front door it came from.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Capture {
    pub text: String,
    pub tags: Vec<String>,
    pub persona: Option<String>,
    pub conversation: Option<String>,
}

/// `memory capture <text> --tag <tag>...`. citty collapses repeated `--tag`
/// into a list; a single one stays a string.
pub(super) fn run(p: &Parsed) -> Option<i32> {
    capture(&input(p))
}

fn input(p: &Parsed) -> Capture {
    Capture {
        text: p.text("text").unwrap_or_default(),
        tags: p.texts("tag"),
        persona: p.truthy_text("persona"),
        conversation: p.truthy_text("conversation"),
    }
}

/// `runMemoryCapture` on typed arguments (the `pbot_memory` tool's entry).
/// `None` = a host or config state Rust does not take.
pub(crate) fn capture(a: &Capture) -> Option<i32> {
    let operation = json!({ "kind": "memory-capture", "text": a.text, "tags": a.tags });
    if let Some(code) = forward_own_session(&operation) {
        return Some(code);
    }
    let host = resolve::host()?;
    let cfg = super::config::resolve()?;

    let (persona, dir) = match super::target(&host, a.persona.as_deref()) {
        Ok(t) => t,
        Err(code) => return Some(code),
    };
    Some(capture_for(&cfg, &persona, &dir, a))
}

/// The capture itself, on a config already loaded; returns the exit code.
pub(crate) fn capture_for(cfg: &SearchConfig, persona: &str, dir: &Path, a: &Capture) -> i32 {
    let text = crate::js::trim(&a.text).to_string();
    if text.is_empty() {
        err("memory capture: empty text\n");
        return 2;
    }
    let tags: Vec<String> = a
        .tags
        .iter()
        .map(|t| crate::js::trim(t).to_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    if tags.is_empty() {
        err("memory capture: at least one --tag is required\n");
        return 2;
    }
    for tag in &tags {
        if tag_to_drawer(tag).is_none() {
            err(&format!(
                "memory capture: unknown tag '{tag}'. Valid tags: {}\n",
                valid_tags().join(", ")
            ));
            return 2;
        }
    }

    let now = SystemTime::now();
    let iso = crate::js::iso(crate::js::ms_of(now));
    let date = iso.chars().take(10).collect::<String>();
    let conversation = conversation(a.conversation.as_deref());

    let wrote = write_journal_entry(
        &cfg.memory_db,
        dir,
        &AppendJournal {
            persona: persona.to_owned(),
            date: date.clone(),
            content: text.clone(),
            tags: tags.clone(),
            source: JournalSource::SelfWritten,
            conversation: Some(conversation.clone()),
            created_at: Some(now),
        },
        None,
        false,
    );
    if !wrote {
        // The table refused the write: append markdown instead, so a capture
        // that reaches neither layer is not lost (the heartbeat absorbs it).
        fallback_markdown(dir, &date, &tags, &text, &iso);
    }

    // Record the capture so the nudge counter and `doctor` can see it.
    let logged = store::open(&cfg.memory_db)
        .map_err(|e| e.to_string())
        .and_then(|st| {
            st.append_capture(persona, &conversation, &tags)
                .map_err(|e| e.to_string())
        });
    if let Err(e) = logged {
        show_thrown(&e);
        return 1;
    }

    index_after_capture(cfg, persona, dir);

    out(&format!(
        "memory capture: tags={} conv={conversation} persona={persona} ok\n",
        tags.join(",")
    ));
    0
}

/// `TAG_TO_DRAWER` keys, sorted — the valid-tag list in the error message.
fn valid_tags() -> Vec<String> {
    let mut v: Vec<String> = [
        "decision",
        "decisions",
        "lesson",
        "lessons",
        "person",
        "people",
        "commitment",
        "commitments",
        "norm",
        "norms",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    v.sort();
    v
}

/// `captureConversation`: the explicit flag, else the turn that ran the
/// command (PHANTOMBOT_CONVERSATION), else `cli:default`.
fn conversation(explicit: Option<&str>) -> String {
    match explicit {
        Some(v) if !v.is_empty() => v.to_string(),
        _ => match crate::js::env_trimmed("PHANTOMBOT_CONVERSATION") {
            Some(v) if !v.is_empty() => v,
            _ => "cli:default".into(),
        },
    }
}

/// The recovery path when the journal table refuses the write: append one
/// tagged markdown line to today's daily file, as TypeScript does.
fn fallback_markdown(dir: &Path, date: &str, tags: &[String], text: &str, iso: &str) {
    let mem_dir = dir.join("memory");
    if std::fs::create_dir_all(&mem_dir).is_err() {
        return;
    }
    let daily = mem_dir.join(format!("{date}.md"));
    if !daily.exists() {
        let _ = std::fs::write(&daily, format!("# {date}\n"));
    }
    let stamp: String = iso.chars().skip(11).take(5).collect();
    if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(&daily) {
        let _ = f.write_all(format!("- [{}] {text} · {stamp}Z\n", tags.join(",")).as_bytes());
    }
}

/// `indexAfterCapture`: incremental FTS refresh, then the embed job when an
/// embedder is configured. Never fails the capture.
fn index_after_capture(cfg: &SearchConfig, persona: &str, dir: &Path) {
    let result = (|| -> Result<(), String> {
        let ix =
            super::index_write::open(&super::index_path(persona)).map_err(|e| e.to_string())?;
        ix.refresh_stale(dir, false).map_err(|e| e.to_string())?;
        if let Some(embedder) = ConfigEmbedder::new(&cfg.embeddings) {
            let max = cfg
                .embeddings
                .document_chunk_chars()
                .unwrap_or(DEFAULT_GEMINI_MAX_CHUNK_CHARS);
            run_embed_job(RunEmbedJobInput {
                persona_dir: dir,
                index: &ix,
                embedder: &embedder,
                max_chunk_chars: max,
                force: false,
                space: embedder.space.as_ref(),
                on_progress: None,
            })?;
        }
        Ok(())
    })();
    if let Err(e) = result {
        crate::log::warn(
            &format!("memory capture: index-on-write failed (non-fatal): {e}"),
            &[],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the CLI makes of `memory capture <argv>`.
    fn cli(argv: &[&str]) -> Result<Capture, String> {
        let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
        crate::cli::parse_args(&argv, super::super::CAPTURE_ARGS).map(|p| input(&p))
    }

    #[test]
    fn the_cli_reads_its_arguments_as_typescript_does() {
        let c = cli(&["hello", "--tag", "decision", "--tag=lesson"]).unwrap();
        assert_eq!(c.text, "hello");
        assert_eq!(c.tags, vec!["decision", "lesson"]);
        assert!(c.persona.is_none() && c.conversation.is_none());

        let c = cli(&[
            "  spaced  ",
            "--tag",
            "norm",
            "--persona",
            "kai",
            "--conversation",
            "tick:1",
        ])
        .unwrap();
        assert_eq!(c.text, "  spaced  ");
        assert_eq!(c.persona.as_deref(), Some("kai"));
        assert_eq!(c.conversation.as_deref(), Some("tick:1"));

        // An extra positional is ignored; an empty flag counts as not given.
        let c = cli(&["a", "b", "--tag", "decision", "--persona", ""]).unwrap();
        assert_eq!((c.text.as_str(), c.persona), ("a", None));

        assert!(cli(&["hello"]).is_err(), "--tag is required");
        assert!(cli(&["--tag", "decision"]).is_err(), "text is required");
    }

    #[test]
    fn valid_tag_list_is_sorted() {
        assert_eq!(
            valid_tags(),
            vec![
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
            ]
        );
    }

    #[test]
    fn conversation_defaults_to_cli() {
        std::env::remove_var("PHANTOMBOT_CONVERSATION");
        assert_eq!(conversation(None), "cli:default");
        assert_eq!(conversation(Some("tick:9")), "tick:9");
    }
}

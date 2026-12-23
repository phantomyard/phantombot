//! `phantombot memory capture` (src/cli/memory.ts `runMemoryCapture`), ported
//! for R1 (#861) behind `PHANTOMYARD_CONTRACT_ROUTE=memory`.
//!
//! Taken: `memory capture "<text>" --tag <tag> [--tag <tag> ...]` with
//! `--persona` and `--conversation`. Everything else goes to the TypeScript
//! engine: `--help`, a missing `--tag`, an unknown flag, a flag-like or
//! numeric-looking positional, a sandboxed session (which forwards to its
//! broker), and any state the config/loader would warn about or rewrite
//! ([`super::config`], [`crate::vault::resolve`]).
//!
//! One row, whatever the tag count: [`write_journal_entry`] files the journal
//! row and publishes the open day to the search index; the capture is then
//! recorded in `capture_log` and the index gets its incremental refresh plus
//! the embed job, best-effort (a failure there never fails the capture).

use std::io::Write;
use std::path::Path;
use std::time::SystemTime;

use super::api::{AppendJournal, JournalSource, TurnStore};
use super::config::{SearchConfig, DEFAULT_GEMINI_MAX_CHUNK_CHARS};
use super::embed_job::{run_embed_job, ConfigEmbedder, RunEmbedJobInput};
use super::heartbeat::tag_to_drawer;
use super::journal_ingest::write_journal_entry;
use super::store;
use crate::vault::resolve;
use crate::vault::{err, out, plain_value};

/// `RunCaptureInput`: the typed request, whichever front door it came from.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Capture {
    pub text: String,
    pub tags: Vec<String>,
    pub persona: Option<String>,
    pub conversation: Option<String>,
}

/// `memory capture <text> --tag <tag>...` (without the leading `memory`).
/// `None` = a form the TypeScript parser keeps, or state Rust does not take.
pub fn run(rest: &[String]) -> Option<i32> {
    // forwardToSandboxSession: a sandboxed turn's capture goes to its broker.
    if std::env::var_os("PHANTOMBOT_SECURITY_SESSION").is_some() {
        return None;
    }
    capture(&parse(rest)?)
}

/// `runMemoryCapture` on typed arguments (the `pbot_memory` tool's entry).
pub(crate) fn capture(a: &Capture) -> Option<i32> {
    if std::env::var_os("PHANTOMBOT_SECURITY_SESSION").is_some() {
        return None;
    }
    let host = resolve::host()?;
    let cfg = super::config::resolve(&host)?;

    // resolvePersonaDir: --persona, then PHANTOMBOT_PERSONA, then the default.
    let persona = a
        .persona
        .clone()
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

    let text = crate::js::trim(&a.text).to_string();
    if text.is_empty() {
        err("memory capture: empty text\n");
        return Some(2);
    }
    let tags: Vec<String> = a
        .tags
        .iter()
        .map(|t| crate::js::trim(t).to_lowercase())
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
                valid_tags().join(", ")
            ));
            return Some(2);
        }
    }

    let now = SystemTime::now();
    let iso = crate::js::iso(crate::js::ms_of(now));
    let date = iso.chars().take(10).collect::<String>();
    let conversation = conversation(a.conversation.as_deref());

    let wrote = write_journal_entry(
        &cfg.memory_db,
        &dir,
        &AppendJournal {
            persona: persona.clone(),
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
        fallback_markdown(&dir, &date, &tags, &text, &iso);
    }

    // Record the capture so the nudge counter and `doctor` can see it.
    let store = store::open(&cfg.memory_db).ok()?;
    if store
        .append_capture(&persona, &conversation, &tags)
        .is_err()
    {
        return None;
    }

    index_after_capture(&cfg, &persona, &dir);

    out(&format!(
        "memory capture: tags={} conv={conversation} persona={persona} ok\n",
        tags.join(",")
    ));
    Some(0)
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

/// The plain form only: one positional (the text), repeatable `--tag`, and
/// single `--persona` / `--conversation`. Anything a shell or the TypeScript
/// parser would read differently answers `None`.
fn parse(rest: &[String]) -> Option<Capture> {
    let mut text: Option<String> = None;
    let mut tags: Vec<String> = Vec::new();
    let mut persona: Option<String> = None;
    let mut conv: Option<String> = None;
    let mut i = 0;
    while i < rest.len() {
        let arg = rest[i].as_str();
        if let Some(flag) = arg.strip_prefix("--") {
            let (name, inline) = match flag.split_once('=') {
                Some((n, v)) => (n, Some(v)),
                None => (flag, None),
            };
            let single = matches!(name, "persona" | "conversation");
            if !matches!(name, "tag" | "persona" | "conversation") {
                return None;
            }
            if single
                && (persona.is_some() && name == "persona"
                    || conv.is_some() && name == "conversation")
            {
                return None;
            }
            let value = match inline {
                Some(v) => v,
                None => {
                    i += 1;
                    rest.get(i).map(String::as_str)?
                }
            };
            // An empty `--tag` is TypeScript's "at least one --tag is
            // required" refusal, not a form change.
            let empty_tag = name == "tag" && value.is_empty();
            if !empty_tag && !plain_value(value) {
                return None;
            }
            match name {
                "tag" => tags.push(value.to_string()),
                "persona" => persona = Some(value.to_string()),
                _ => conv = Some(value.to_string()),
            }
        } else {
            if text.is_some() || !plain_value(arg) {
                return None;
            }
            text = Some(arg.to_string());
        }
        i += 1;
    }
    let text = text?;
    if tags.is_empty() {
        // citty's own "required" error is TypeScript's to print.
        return None;
    }
    Some(Capture {
        text,
        tags,
        persona,
        conversation: conv,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn plain_forms_parse() {
        let c = parse(&a(&["hello", "--tag", "decision", "--tag=lesson"])).unwrap();
        assert_eq!(c.text, "hello");
        assert_eq!(c.tags, vec!["decision", "lesson"]);
        assert!(c.persona.is_none());

        let c = parse(&a(&[
            "  spaced  ",
            "--tag",
            "norm",
            "--persona",
            "kai",
            "--conversation",
            "tick:1",
        ]))
        .unwrap();
        assert_eq!(c.text, "  spaced  ");
        assert_eq!(c.persona.as_deref(), Some("kai"));
        assert_eq!(c.conversation.as_deref(), Some("tick:1"));
    }

    #[test]
    fn other_forms_go_to_the_engine() {
        for args in [
            vec!["--help"],
            vec!["hello"],
            vec!["hello", "--tag"],
            vec!["hello", "--tag", "decision", "--tag"],
            vec!["hello", "--tag", "decision", "extra"],
            vec![
                "hello",
                "--tag",
                "decision",
                "--persona",
                "kai",
                "--persona",
                "kai",
            ],
            vec!["hello", "--tag", "decision", "--unknown", "x"],
            vec!["-leading", "--tag", "decision"],
            vec!["007", "--tag", "decision"],
            vec!["hello", "--", "--tag", "decision"],
        ] {
            assert!(parse(&a(&args)).is_none(), "{args:?}");
        }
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

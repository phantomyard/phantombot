//! Backfill the split identity files (`SOUL.md` + `IDENTITY.md`) into
//! personas that predate them (`src/lib/personaBackfill.ts`, R7).
//!
//! Personas created before the split — or copied in by hand — may have
//! neither file, or a single combined `BOOT.md`. Per persona, only the gaps
//! are filled:
//!
//! - `SOUL.md` missing        → write the default shared SOUL template.
//! - No facts file at all     → write an `IDENTITY.md` stub.
//!   (no `BOOT.md`, no `IDENTITY.md`)
//!
//! It NEVER overwrites an existing `SOUL.md`, `IDENTITY.md`, or `BOOT.md` —
//! a legacy `BOOT.md` keeps its content and simply gains a `SOUL.md` beside
//! it. Safe to re-run (idempotent).

use std::fs;
use std::io;
use std::path::Path;

use crate::config::Config;
use crate::persona_default::list_persona_dirs;
use crate::persona_template::{generate_identity_stub, generate_soul_md};

/// `PersonaBackfillResult`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersonaBackfillResult {
    /// Persona directory name.
    pub name: String,
    /// True if `SOUL.md` was written (was missing).
    pub wrote_soul: bool,
    /// True if an `IDENTITY.md` stub was written (no facts file existed).
    pub wrote_identity_stub: bool,
}

/// `backfillPersonaDir`: backfill a single persona directory. Only writes
/// missing files; both flags false = already complete, nothing written.
pub fn backfill_persona_dir(name: &str, dir: &Path) -> io::Result<PersonaBackfillResult> {
    let mut result = PersonaBackfillResult {
        name: name.to_string(),
        wrote_soul: false,
        wrote_identity_stub: false,
    };

    if !dir.join("SOUL.md").exists() {
        fs::write(dir.join("SOUL.md"), generate_soul_md())?;
        result.wrote_soul = true;
    }

    // A "facts" file is either the legacy combined BOOT.md or a modern
    // IDENTITY.md. Only stub one in when neither exists — never clobber the
    // persona's real identity.
    let has_facts = dir.join("BOOT.md").exists() || dir.join("IDENTITY.md").exists();
    if !has_facts {
        fs::write(dir.join("IDENTITY.md"), generate_identity_stub(name))?;
        result.wrote_identity_stub = true;
    }

    Ok(result)
}

/// `backfillAllPersonas`: backfill every persona under `config.personasDir`.
/// Idempotent; returns one result per persona, including no-op ones.
pub fn backfill_all_personas(config: &Config) -> io::Result<Vec<PersonaBackfillResult>> {
    let mut results = Vec::new();
    for name in list_persona_dirs(config) {
        results.push(backfill_persona_dir(
            &name,
            &config.personas_dir.join(&name),
        )?);
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ClaudeHarness, Config, Harnesses, PiHarness};
    use serde_json::Value;

    fn config_with(personas_dir: &Path) -> Config {
        Config {
            default_persona: "phantom".into(),
            autostart_personas: None,
            autostart_modes: None,
            persona_layer: None,
            harness_idle_timeout_ms: 600_000,
            harness_hard_timeout_ms: 600_000,
            harness_soft_timeout_ms: None,
            harness_nudge_cap: None,
            harness_tool_timeout_ms: None,
            harness_thinking_timeout_ms: None,
            harness_startup_timeout_ms: 600_000,
            personas_dir: personas_dir.to_path_buf(),
            memory_db_path: personas_dir.join("memory.sqlite"),
            config_path: personas_dir.join("config.toml"),
            harnesses: Harnesses {
                chain: vec!["claude".into()],
                personas: None,
                own_bins: None,
                instances: None,
                claude: ClaudeHarness {
                    bin: "claude".into(),
                    model: "opus".into(),
                    fallback_model: "sonnet".into(),
                },
                pi: PiHarness::default(),
                codex: None,
            },
            channels: Value::Null,
            telegram_streaming: None,
            prompt_cache: None,
            tick: None,
            chattiness: None,
            update_channel: None,
            vault_agent_env: None,
            embeddings: Value::Null,
            retrieval: None,
            durable_facts: None,
            voice: Value::Null,
            jev: None,
            p2p: None,
        }
    }

    fn make_persona(root: &Path, name: &str, files: &[(&str, &str)]) -> std::path::PathBuf {
        let dir = root.join("personas").join(name);
        fs::create_dir_all(&dir).unwrap();
        for (f, content) in files {
            fs::write(dir.join(f), content).unwrap();
        }
        dir
    }

    #[test]
    fn legacy_boot_persona_gains_soul_and_keeps_boot() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = make_persona(
            tmp.path(),
            "willem",
            &[("BOOT.md", "# Willem\nOriginal identity")],
        );
        let r = backfill_persona_dir("willem", &dir).unwrap();

        assert!(r.wrote_soul);
        assert!(!r.wrote_identity_stub);
        assert_eq!(
            fs::read_to_string(dir.join("BOOT.md")).unwrap(),
            "# Willem\nOriginal identity"
        );
        assert!(dir.join("SOUL.md").exists());
        assert!(!dir.join("IDENTITY.md").exists());
        // The SOUL.md written is the default shared template.
        assert_eq!(
            fs::read_to_string(dir.join("SOUL.md")).unwrap(),
            generate_soul_md()
        );
    }

    #[test]
    fn bare_persona_gains_both_soul_and_identity_stub() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = make_persona(tmp.path(), "naked", &[("MEMORY.md", "just memory")]);
        let r = backfill_persona_dir("naked", &dir).unwrap();

        assert!(r.wrote_soul);
        assert!(r.wrote_identity_stub);
        let identity = fs::read_to_string(dir.join("IDENTITY.md")).unwrap();
        assert_eq!(identity, generate_identity_stub("naked"));
        assert!(identity.contains("# naked"));
        assert!(identity.contains("Who you work for"));
    }

    #[test]
    fn already_complete_persona_is_a_noop() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = make_persona(
            tmp.path(),
            "done",
            &[
                ("SOUL.md", "custom soul — do not touch"),
                ("IDENTITY.md", "custom identity — do not touch"),
            ],
        );
        let r = backfill_persona_dir("done", &dir).unwrap();

        assert!(!r.wrote_soul);
        assert!(!r.wrote_identity_stub);
        assert_eq!(
            fs::read_to_string(dir.join("SOUL.md")).unwrap(),
            "custom soul — do not touch"
        );
        assert_eq!(
            fs::read_to_string(dir.join("IDENTITY.md")).unwrap(),
            "custom identity — do not touch"
        );
    }

    #[test]
    fn identity_only_persona_gains_soul_but_no_stub() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = make_persona(tmp.path(), "modern", &[("IDENTITY.md", "real identity")]);
        let r = backfill_persona_dir("modern", &dir).unwrap();

        assert!(r.wrote_soul);
        assert!(!r.wrote_identity_stub);
        assert_eq!(
            fs::read_to_string(dir.join("IDENTITY.md")).unwrap(),
            "real identity"
        );
    }

    #[test]
    fn second_run_changes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = make_persona(tmp.path(), "willem", &[("BOOT.md", "# Willem")]);
        backfill_persona_dir("willem", &dir).unwrap();
        let soul_after_first = fs::read_to_string(dir.join("SOUL.md")).unwrap();

        let r2 = backfill_persona_dir("willem", &dir).unwrap();
        assert!(!r2.wrote_soul);
        assert!(!r2.wrote_identity_stub);
        assert_eq!(
            fs::read_to_string(dir.join("SOUL.md")).unwrap(),
            soul_after_first
        );
    }

    #[test]
    fn walks_every_persona_and_reports_per_persona_results() {
        let tmp = tempfile::tempdir().unwrap();
        make_persona(tmp.path(), "a", &[("BOOT.md", "# A")]);
        make_persona(tmp.path(), "b", &[("MEMORY.md", "m")]);
        make_persona(tmp.path(), "c", &[("SOUL.md", "s"), ("IDENTITY.md", "i")]);
        // A stray file (not a directory) is not a persona.
        fs::write(tmp.path().join("personas").join("not-a-dir.txt"), "x").unwrap();
        let cfg = config_with(&tmp.path().join("personas"));

        let results = backfill_all_personas(&cfg).unwrap();
        let names: Vec<&str> = results.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["a", "b", "c"]);

        let by_name = |n: &str| results.iter().find(|r| r.name == n).unwrap();
        assert!(by_name("a").wrote_soul);
        assert!(!by_name("a").wrote_identity_stub);
        assert!(by_name("b").wrote_soul);
        assert!(by_name("b").wrote_identity_stub);
        assert!(!by_name("c").wrote_soul);
        assert!(!by_name("c").wrote_identity_stub);
    }

    #[test]
    fn missing_personas_dir_yields_no_results() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = config_with(&tmp.path().join("personas"));
        assert!(backfill_all_personas(&cfg).unwrap().is_empty());
    }
}

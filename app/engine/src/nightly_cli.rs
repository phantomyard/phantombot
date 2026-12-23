//! `phantombot nightly` (src/cli/nightly.ts, R7): the cognitive distillation
//! pass — the sweep the heartbeat's day-rollover trigger spawns
//! (`turn::nightly_trigger`), or a person runs by hand.
//!
//! The sweep itself is `turn::nightly_driver` (R1/R3). This module is the CLI
//! head the driver leaves out, mirroring the TypeScript `runNightly` preamble:
//! resolve the TARGET persona and its effective config (phantombot#439),
//! resolve harness binaries against the live filesystem the same way `run`
//! and `ask` do (#181 §1), build the harness chain, and hand the driver the
//! memory database, the persona's index path and the options.
//!
//! Exit codes match the TypeScript: 0 ok (or a skipped sweep), 1 config or
//! partial-sweep error, 2 persona missing or no harnesses configured.

use std::io::Write;
use std::sync::Arc;
use std::time::SystemTime;

use crate::config::{self, Config};
use crate::turn::chain::build_harness_chain;
use crate::turn::harness::Harness;
use crate::turn::nightly_driver::{
    run_nightly, ProcessAliveFn, RefreshIndexFn, RunNightlyInput, RunStageFn,
};

pub struct RunNightlyCliInput<'a> {
    /// Injected config (tests / seams); `None` → load the persona's effective
    /// config via `load_for_persona`, as `runNightly({persona})` does.
    pub config: Option<&'a Config>,
    pub persona: Option<&'a str>,
    /// `--date`: process ONE date (YYYY-MM-DD), ledger state ignored.
    pub today: Option<&'a str>,
    /// `--max-dates`: cap dates processed this run (fractional caps count — TS
    /// keeps the raw `Number()` and only truncates at `slice(0, cap)`).
    pub max_dates: Option<f64>,
    /// `--force`: run even if another sweep holds the in-flight marker.
    pub force: bool,
    /// `--no-compact`: skip the compaction stage.
    pub skip_compaction: bool,
    /// `--no-review`: skip the commitment review stage.
    pub skip_commitment_review: bool,
    pub now: SystemTime,
    pub out: &'a mut dyn Write,
    pub err: &'a mut dyn Write,
    /// Injected harness chain (tests); `None` → resolved from PATH + config.
    pub harnesses: Option<&'a [Arc<dyn Harness>]>,
    /// Test seam — run a stage without a real harness (nightly_driver's).
    pub run_stage: Option<RunStageFn<'a>>,
    /// Test seam — skip the real index refresh.
    pub refresh_index: Option<RefreshIndexFn<'a>>,
    /// Test seam — process-liveness probe.
    pub is_process_alive: Option<ProcessAliveFn<'a>>,
}

/// `runNightly` (src/cli/nightly.ts) with injectable config and seams.
pub fn run_nightly_cli(input: RunNightlyCliInput<'_>) -> i32 {
    let RunNightlyCliInput {
        config: injected_config,
        persona: explicit_persona,
        today,
        max_dates,
        force,
        skip_compaction,
        skip_commitment_review,
        now,
        out,
        err,
        harnesses: injected_harnesses,
        run_stage,
        refresh_index,
        is_process_alive,
    } = input;

    // Target persona first, THEN its effective config (phantombot#439): the
    // nightly runs a full harness turn, so the chain, timeouts, retrieval and
    // durable-fact policy must be the ones that persona actually runs with.
    let loaded: Option<Config> = match injected_config {
        Some(_) => None,
        None => match config::load_for_persona(explicit_persona.unwrap_or("")) {
            Ok(c) => Some(c),
            Err(e) => {
                let _ = writeln!(err, "phantombot nightly: {e}");
                return 1;
            }
        },
    };
    let config: &Config = match injected_config {
        Some(c) => c,
        None => loaded.as_ref().expect("config loaded above"),
    };
    let persona = match injected_config {
        // TS: resolvePersona(input.persona, input.config).
        Some(_) => crate::ask::resolve_persona(explicit_persona, config),
        // TS: loadConfigForPersona already resolved the target persona.
        None => config
            .persona_layer
            .clone()
            .unwrap_or_else(|| config.default_persona.clone()),
    };

    let dir = config.personas_dir.join(&persona);
    if !dir.exists() {
        let _ = writeln!(err, "persona '{persona}' not found at {}", dir.display());
        return 2;
    }

    // Resolve harness binaries against the live filesystem like `run` does.
    // Without this the nightly oneshot relied solely on the systemd unit's
    // narrow Environment=PATH and a PATH-relative `pi` could fail with
    // `exit 127` every night (#181 §1). A stage seam (`runStage`) replaces the
    // chain entirely, exactly as the TypeScript does.
    let chain: Vec<Arc<dyn Harness>> = match injected_harnesses {
        Some(h) => h.to_vec(),
        None => {
            if run_stage.is_some() {
                Vec::new()
            } else {
                let path_env = std::env::var("PATH").unwrap_or_default();
                let resolved = crate::config::harness_availability::resolve_harness_bins_for_config(
                    config, &path_env,
                );
                if let Some(warn) =
                    crate::config::harness_availability::missing_warning(&resolved.missing)
                {
                    let _ = err.write_all(warn.as_bytes());
                }
                build_harness_chain(&resolved.config, err, Some(&persona))
            }
        }
    };
    if run_stage.is_none() && chain.is_empty() {
        let _ = err.write_all(b"no harnesses configured\n");
        return 2;
    }

    let index_path = crate::memory::index_path(&persona);
    run_nightly(RunNightlyInput {
        persona: &persona,
        persona_dir: &dir,
        memory_db_path: &config.memory_db_path,
        index_path: Some(&index_path),
        harnesses: &chain,
        prompt_cache: Some(config.prompt_cache_or_default()),
        today,
        max_dates,
        force,
        skip_compaction,
        skip_commitment_review,
        now,
        out,
        err,
        run_stage,
        refresh_index,
        is_process_alive,
        start_token: None,
        registry_dir: None,
        digest_dir: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::nightly_driver::{StageRequest, TurnResult};
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::time::{Duration, UNIX_EPOCH};

    fn test_config(root: &Path) -> Config {
        // A minimal injected Config: only the fields the nightly head reads.
        Config {
            default_persona: "p".into(),
            autostart_personas: None,
            autostart_modes: None,
            persona_layer: Some("p".into()),
            harness_idle_timeout_ms: 60_000,
            harness_hard_timeout_ms: 600_000,
            harness_soft_timeout_ms: None,
            harness_nudge_cap: None,
            harness_tool_timeout_ms: None,
            harness_thinking_timeout_ms: None,
            harness_startup_timeout_ms: 60_000,
            personas_dir: root.join("personas"),
            memory_db_path: root.join("memory.sqlite"),
            config_path: root.join("config.toml"),
            harnesses: crate::config::Harnesses {
                chain: Vec::new(),
                personas: None,
                own_bins: None,
                instances: None,
                claude: crate::config::ClaudeHarness {
                    bin: "claude".into(),
                    model: "opus".into(),
                    fallback_model: "sonnet".into(),
                },
                pi: crate::config::PiHarness::default(),
                codex: None,
            },
            channels: serde_json::json!({}),
            telegram_streaming: None,
            prompt_cache: None,
            tick: None,
            chattiness: None,
            update_channel: None,
            vault_agent_env: None,
            embeddings: serde_json::json!({"provider": "none"}),
            retrieval: None,
            durable_facts: None,
            voice: serde_json::json!({}),
            jev: None,
            p2p: None,
        }
    }

    fn at(iso: &str) -> SystemTime {
        UNIX_EPOCH + Duration::from_millis(crate::js::parse_iso(iso).unwrap() as u64)
    }

    fn seeded(root: &Path) -> Config {
        let config = test_config(root);
        let dir = config.personas_dir.join("p");
        std::fs::create_dir_all(dir.join("memory")).unwrap();
        std::fs::create_dir_all(dir.join("kb")).unwrap();
        std::fs::write(dir.join("IDENTITY.md"), "# Identity\n").unwrap();
        config
    }

    fn input<'a>(
        config: &'a Config,
        out: &'a mut Vec<u8>,
        err: &'a mut Vec<u8>,
    ) -> RunNightlyCliInput<'a> {
        RunNightlyCliInput {
            config: Some(config),
            // Explicit so the test never reads the caller's
            // PHANTOMBOT_PERSONA (which would resolve the host's persona).
            persona: Some("p"),
            today: None,
            max_dates: None,
            force: false,
            skip_compaction: false,
            skip_commitment_review: false,
            now: at("2026-05-10T02:00:00.000Z"),
            out,
            err,
            harnesses: None,
            run_stage: None,
            refresh_index: None,
            is_process_alive: None,
        }
    }

    #[test]
    fn a_missing_persona_dir_exits_two() {
        let tmp = tempfile::tempdir().unwrap();
        let config = seeded(tmp.path());
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut i = input(&config, &mut out, &mut err);
        i.persona = Some("nobody");
        let code = run_nightly_cli(i);
        assert_eq!(code, 2);
        let text = String::from_utf8_lossy(&err);
        assert!(text.contains("persona 'nobody' not found"), "{text}");
    }

    #[test]
    fn an_empty_chain_exits_two_with_the_ts_message() {
        let tmp = tempfile::tempdir().unwrap();
        let config = seeded(tmp.path());
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_nightly_cli(input(&config, &mut out, &mut err));
        assert_eq!(code, 2);
        assert_eq!(String::from_utf8_lossy(&err), "no harnesses configured\n");
    }

    #[test]
    fn an_unknown_harness_id_warns_then_reports_no_harnesses() {
        let tmp = tempfile::tempdir().unwrap();
        let mut config = seeded(tmp.path());
        config.harnesses.chain = vec!["nope".into()];
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_nightly_cli(input(&config, &mut out, &mut err));
        assert_eq!(code, 2);
        let text = String::from_utf8_lossy(&err);
        assert!(
            text.contains("warning: unknown harness 'nope', skipping"),
            "{text}"
        );
        assert!(text.ends_with("no harnesses configured\n"), "{text}");
    }

    #[test]
    fn a_date_backfill_runs_through_the_stage_seam() {
        let tmp = tempfile::tempdir().unwrap();
        let config = seeded(tmp.path());
        let persona_dir: PathBuf = config.personas_dir.join("p");
        std::fs::write(persona_dir.join("memory").join("2026-05-09.md"), "notes").unwrap();
        let calls = Mutex::new(Vec::<String>::new());
        let stage = |a: &StageRequest| {
            calls
                .lock()
                .unwrap()
                .push(format!("{}:{}", a.date, a.stage.as_str()));
            TurnResult {
                final_reply: "done".into(),
                errored: None,
                duration_ms: 1.0,
            }
        };
        let refresh = |_: &Path| Some(String::new());
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut i = input(&config, &mut out, &mut err);
        i.today = Some("2026-05-09");
        i.max_dates = Some(1.0);
        i.run_stage = Some(&stage);
        i.refresh_index = Some(&refresh);
        let code = run_nightly_cli(i);
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("2026-05-09"), "{text}");
        // A --date backfill skips compaction and the commitment review.
        let seen = calls.lock().unwrap().clone();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert!(
            seen.iter()
                .all(|c| c.ends_with(":distill") || c.ends_with(":kb")),
            "{seen:?}"
        );
        assert!(code == 0 || code == 1, "code {code}");
    }

    #[test]
    fn an_empty_queue_reports_nothing_pending() {
        let tmp = tempfile::tempdir().unwrap();
        let config = seeded(tmp.path());
        let stage = |_: &StageRequest| TurnResult {
            final_reply: String::new(),
            errored: None,
            duration_ms: 0.0,
        };
        let refresh = |_: &Path| Some(String::new());
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut i = input(&config, &mut out, &mut err);
        i.run_stage = Some(&stage);
        i.refresh_index = Some(&refresh);
        i.skip_compaction = true;
        i.skip_commitment_review = true;
        let code = run_nightly_cli(i);
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("nothing pending"), "{text}");
        assert!(text.contains("nightly ok: 0 date(s)"), "{text}");
        assert_eq!(code, 0);
    }
}

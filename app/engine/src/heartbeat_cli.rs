//! `phantombot heartbeat` (src/cli/heartbeat.ts, R7): the short, mechanical
//! 30-minute maintenance pass the systemd / launchd / Task Scheduler timer
//! fires. No model call.
//!
//! It is also the clock the nightly hangs off: when the UTC calendar day
//! changed since the persona's previous fire, yesterday's daily file has
//! closed, so the heartbeat spawns a detached nightly sweep
//! (`turn::nightly_trigger`) — which is why there is no nightly timer any
//! more.
//!
//! Order of the passes (identical to `runHeartbeatCli`):
//!   1. `runHeartbeat` — promote tagged captures, sync/retire drawers, ingest
//!      the closed day, check `## Recent` staleness, refresh FTS
//!      (`memory::heartbeat`),
//!      then the "new version available" check
//!      (`update::notify::check_and_notify_once`);
//!   2. turn-tail flush sweep — drain sub-threshold conversation tails
//!      (`memory::turn_index::flush_due_conversation_turns`);
//!   3. incremental note embed pass — embed chunks whose text hash changed
//!      (`memory::embed_job::run_embed_job`);
//!   4. service-manager self-heal (`maintenance_heal::heal_maintenance_units`);
//!   5. service-log rotation (`log_rotate::rotate_service_logs`);
//!   6. day-rollover nightly trigger (`turn::nightly_trigger`);
//!   7. record the fire marker (`timer_health::record_heartbeat_fired`) and
//!      print the one-line summary.
//!
//! Every pass after the first is guarded: a hiccup is logged and never fails
//! the heartbeat, exactly as the TypeScript try/catch blocks do. The test
//! seams of the TypeScript (`healSystemd`, `embedNotes`, `triggerNightly`,
//! `rotateLogs`) are the [`HeartbeatCliSeams`] fields.
//!
//! TypeScript also refreshed the embedded pi's model catalogue here; the native
//! engine asks the provider itself.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use serde_json::json;

use crate::config::{self, Config};
use crate::log_rotate::{rotate_service_logs, RotateLogDirResult, RotateServiceLogsInput};
use crate::maintenance_heal::{
    current_binary_path, heal_maintenance_units, served_personas, HealPlatform,
    MaintenanceHealSource,
};
use crate::memory::embed_job::{run_embed_job, ConfigEmbedder, RunEmbedJobInput};
use crate::memory::turn_index::{
    flush_due_conversation_turns, turn_indexing_from_retrieval, FlushDueConversationsInput,
    TURN_EMBED_FALLBACK_MAX_CHARS,
};
use crate::timer_health::{load_persona_heartbeat_last_fired, record_heartbeat_fired};
use crate::turn::nightly_trigger::{
    day_rolled_over, detect_nightly_host_env, spawn_nightly_sweep, NightlyTriggerReason,
};
use crate::update::flow_host::SystemHeartbeatNotifyDeps;
use crate::update::notify::{
    check_and_notify_once, CheckAndNotifyOnceInput, CheckAndNotifyOnceResult, CheckStatus,
};

/// A TypeScript test seam: `false` → skip the pass, a function → substitute
/// it, absent → the production path.
#[derive(Default)]
pub enum Seam<'a, F: ?Sized + 'a> {
    #[default]
    Default,
    Skip,
    Custom(&'a mut F),
}

type UpdateSeam<'a> = Seam<'a, dyn FnMut(&Config) -> CheckAndNotifyOnceResult>;
type HealSeam<'a> = Seam<'a, dyn FnMut(&Config, &str)>;
type EmbedSeam<'a> = Seam<'a, dyn FnMut(&Config, &Path, &str) -> Option<EmbedNotesResult>>;
type NightlySeam<'a> = Seam<'a, dyn FnMut(&str, NightlyTriggerReason)>;
type RotateSeam<'a> = Seam<'a, dyn FnMut() -> Option<RotateLogDirResult>>;

/// The TypeScript `RunHeartbeatCliInput` test seams.
#[derive(Default)]
pub struct HeartbeatCliSeams<'a> {
    /// `fetchImpl` / `transport`: the "new version available" check.
    pub update_check: UpdateSeam<'a>,
    /// `healSystemd`: the in-process service-manager self-heal.
    pub heal_systemd: HealSeam<'a>,
    /// `embedNotes`: the incremental note-embed pass.
    pub embed_notes: EmbedSeam<'a>,
    /// `triggerNightly`: the day-rollover sweep.
    pub trigger_nightly: NightlySeam<'a>,
    /// `rotateLogs`: the service-log rotation pass.
    pub rotate_logs: RotateSeam<'a>,
}

/// One `runHeartbeatCli` call.
pub struct RunHeartbeatCliInput<'a> {
    /// Injected config (tests); `None` loads the persona's effective config.
    pub config: Option<&'a Config>,
    /// The `--persona` flag.
    pub persona: Option<&'a str>,
    /// Injected clock (ms since the epoch).
    pub now_ms: i64,
    /// Injected memory-index path; `None` → `memory::index_path(persona)`.
    pub index_path: Option<&'a Path>,
    pub out: &'a mut dyn Write,
    pub err: &'a mut dyn Write,
    pub seams: HeartbeatCliSeams<'a>,
}

/// Outcome of the heartbeat's incremental note-embed pass (the TS
/// `EmbedNotesResult`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EmbedNotesResult {
    pub embedded_chunks: i64,
    pub skipped_chunks: i64,
    pub failed_chunks: i64,
}

/// `phantombot heartbeat [--persona P]` from the real environment.
pub fn run_heartbeat_cli(persona: Option<&str>) -> i32 {
    let mut out = std::io::stdout();
    let mut err = std::io::stderr();
    run_heartbeat_cli_with(RunHeartbeatCliInput {
        config: None,
        persona,
        now_ms: crate::js::now_ms() as i64,
        index_path: None,
        out: &mut out,
        err: &mut err,
        seams: HeartbeatCliSeams::default(),
    })
}

/// `defaultEmbedNotes`: build the configured embedder and run an incremental
/// embed job over the note index. `None` when no embedder is configured or
/// the index cannot be opened; never throws.
fn default_embed_notes(config: &Config, dir: &Path, index_path: &Path) -> Option<EmbedNotesResult> {
    let embeddings = crate::memory::config::Embeddings::of(config);
    let embedder = ConfigEmbedder::new(&embeddings)?;
    let max_chunk_chars = embeddings
        .document_chunk_chars()
        .unwrap_or(crate::memory::config::DEFAULT_GEMINI_MAX_CHUNK_CHARS);
    let ix = match crate::memory::index_write::open(index_path) {
        Ok(ix) => ix,
        Err(e) => {
            crate::log::warn(
                "heartbeat: note-embed pass threw unexpectedly",
                &[("error", json!(e.to_string()))],
            );
            return None;
        }
    };
    let _ = config;
    match run_embed_job(RunEmbedJobInput {
        persona_dir: dir,
        index: &ix,
        embedder: &embedder,
        max_chunk_chars,
        force: false,
        space: embedder.space.as_ref(),
        on_progress: None,
    }) {
        Ok(e) => Some(EmbedNotesResult {
            embedded_chunks: e.embedded_chunks,
            skipped_chunks: e.skipped_chunks,
            failed_chunks: e.failed_chunks,
        }),
        Err(e) => {
            crate::log::warn(
                "heartbeat: note-embed pass threw unexpectedly",
                &[("error", json!(e))],
            );
            None
        }
    }
}

/// `runHeartbeatCli` with injectable seams; exit code 0 (or 1 config error, 2
/// persona missing).
pub fn run_heartbeat_cli_with(input: RunHeartbeatCliInput<'_>) -> i32 {
    let RunHeartbeatCliInput {
        config: injected_config,
        persona: explicit_persona,
        now_ms,
        index_path: injected_index_path,
        out,
        err,
        mut seams,
    } = input;

    // Resolve the TARGET persona first, then load ITS effective config
    // (phantombot#439): the heartbeat's retrieval/embedding settings are
    // persona-scoped, and loading the default layer first would silently run
    // every persona's heartbeat on the default persona's settings.
    let loaded: Option<Config> = match injected_config {
        Some(_) => None,
        None => match config::load_for_persona(explicit_persona.unwrap_or("")) {
            Ok(c) => Some(c),
            Err(e) => {
                let _ = writeln!(err, "phantombot heartbeat: {e}");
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

    let now_ms = now_ms.max(0);
    let now = UNIX_EPOCH + Duration::from_millis(now_ms as u64);
    let today: String = crate::js::iso(now_ms as f64).chars().take(10).collect();
    let index_path: PathBuf = injected_index_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| crate::memory::index_path(&persona));

    // 1. The primary mechanical pass. TS: runHeartbeat({personaDir, indexPath,
    //    memoryDbPath, persona, config, currentVersion}).
    let r = match crate::memory::store::open(&config.memory_db_path) {
        Ok(store) => crate::memory::heartbeat::run_heartbeat(
            &store,
            &dir,
            &persona,
            &today,
            now,
            Some(&index_path),
        ),
        Err(e) => {
            let _ = writeln!(err, "phantombot heartbeat: {e}");
            return 1;
        }
    };

    // Tell the Telegram allowlist once about a release this host does not run
    // yet. A failed lookup is a line in the summary, never a failed heartbeat.
    let update = match &mut seams.update_check {
        Seam::Skip => None,
        Seam::Custom(f) => Some(f(config)),
        Seam::Default => Some(check_and_notify_once(
            &CheckAndNotifyOnceInput {
                config,
                current_version: crate::version::VERSION,
                last_notified_path: None,
                bin_path: None,
                env: None,
                proc_platform: None,
                proc_arch: None,
                now_ms: Some(now_ms as f64),
            },
            &mut SystemHeartbeatNotifyDeps::new(),
        )),
    };
    let update_line = match update {
        Some(u) if u.status == CheckStatus::Notified => {
            let version = u.latest_version.unwrap_or_default();
            crate::log::info(
                "heartbeat: notified update available",
                &[
                    ("version", json!(version)),
                    ("recipients", json!(u.notified_recipients)),
                ],
            );
            format!(", notified update {version}")
        }
        Some(u) if u.status == CheckStatus::ReleaseCheckFailed => {
            format!(", update-check failed ({})", u.error.unwrap_or_default())
        }
        _ => String::new(),
    };

    // 2. Drain sub-threshold conversation turn tails on the heartbeat's
    //    regular cadence. Wrapped so a turn-flush hiccup never breaks the
    //    primary heartbeat work.
    if let Some(settings) = turn_indexing_from_retrieval(config.retrieval.as_ref()) {
        match crate::memory::store::open(&config.memory_db_path) {
            Ok(store) => {
                let embeddings = crate::memory::config::Embeddings::of(config);
                let embedder = ConfigEmbedder::new(&embeddings);
                let space = embedder.as_ref().and_then(|e| e.space.clone());
                let max_chars = embeddings
                    .document_chunk_chars()
                    .unwrap_or(TURN_EMBED_FALLBACK_MAX_CHARS);
                let flush = flush_due_conversation_turns(&FlushDueConversationsInput {
                    persona: &persona,
                    memory: &store,
                    settings: &settings,
                    index_path: &index_path,
                    force: false,
                    embedder: embedder
                        .as_ref()
                        .map(|e| e as &dyn crate::memory::embed_job::Embedder),
                    space: space.as_ref(),
                    turn_embed_max_chars: max_chars,
                    now_ms,
                });
                if flush.triggered > 0 || flush.repaired > 0 {
                    crate::log::info(
                        "heartbeat: flushed conversation turn tails",
                        &[
                            ("conversations", json!(flush.conversations)),
                            ("triggered", json!(flush.triggered)),
                            ("indexed", json!(flush.indexed)),
                            ("embedded", json!(flush.embedded)),
                            ("repaired", json!(flush.repaired)),
                        ],
                    );
                }
            }
            Err(e) => {
                crate::log::warn(
                    "heartbeat: turn-flush sweep threw unexpectedly",
                    &[("error", json!(e.to_string()))],
                );
            }
        }
    }

    // 3. Embed newly-written notes so a capture or drawer promotion becomes
    //    semantically recallable within ~30 min. An embed hiccup must never
    //    break the primary heartbeat work.
    let e = match &mut seams.embed_notes {
        Seam::Skip => None,
        Seam::Custom(f) => f(config, &dir, &persona),
        Seam::Default => default_embed_notes(config, &dir, &index_path),
    };
    let mut note_embed_line = String::new();
    if let Some(e) = e {
        if e.embedded_chunks > 0 || e.failed_chunks > 0 {
            note_embed_line = format!(", embedded {} chunks", e.embedded_chunks);
            crate::log::info(
                "heartbeat: embedded fresh notes",
                &[
                    ("embeddedChunks", json!(e.embedded_chunks)),
                    ("skippedChunks", json!(e.skipped_chunks)),
                    ("failedChunks", json!(e.failed_chunks)),
                ],
            );
        }
    }

    // 4. Self-heal the service-manager units: the long-uptime cure for the
    //    drifted-unit class of bug.
    match &mut seams.heal_systemd {
        Seam::Skip => {}
        Seam::Custom(f) => f(config, &persona),
        Seam::Default => {
            let personas = served_personas(
                &config.default_persona,
                config.autostart_personas.as_deref().unwrap_or(&[]),
            );
            heal_maintenance_units(
                HealPlatform::current(),
                &current_binary_path(),
                &personas,
                Some(&persona),
                MaintenanceHealSource::Heartbeat,
            );
        }
    }

    // 5. Cap the service logs on the same cadence (launchd and the Windows
    //    task wrapper append to plain files forever).
    let rotation: Option<RotateLogDirResult> = match &mut seams.rotate_logs {
        Seam::Skip => None,
        Seam::Custom(f) => f(),
        Seam::Default => match crate::binary_identity::is_current_phantombot_binary() {
            true => rotate_service_logs(&RotateServiceLogsInput::default()).unwrap_or(None),
            false => None,
        },
    };
    if let Some(r) = rotation {
        if !r.rotated.is_empty() {
            crate::log::info(
                "heartbeat: rotated service logs",
                &[
                    ("dir", json!(r.dir.to_string_lossy())),
                    (
                        "rotated",
                        json!(r
                            .rotated
                            .iter()
                            .map(|f| format!("{}: {}", f.file, f.bytes))
                            .collect::<Vec<_>>()),
                    ),
                ],
            );
        }
        if !r.skipped.is_empty() {
            crate::log::warn(
                "heartbeat: service logs could not be rotated",
                &[
                    ("dir", json!(r.dir.to_string_lossy())),
                    (
                        "skipped",
                        json!(r
                            .skipped
                            .iter()
                            .map(|f| format!("{}: {}", f.file, f.reason))
                            .collect::<Vec<_>>()),
                    ),
                ],
            );
        }
    }

    // 6. Day-rollover trigger — this is what replaced the nightly timer. Read
    //    the PREVIOUS marker before record_heartbeat_fired() overwrites it.
    let mut rollover_line = String::new();
    match &mut seams.trigger_nightly {
        Seam::Skip => {}
        Seam::Custom(f) => f(&persona, NightlyTriggerReason::Rollover),
        Seam::Default => {
            let is_default = persona == config.default_persona;
            let prev = load_persona_heartbeat_last_fired(&persona, is_default, now_ms as f64).iso;
            if day_rolled_over(prev.as_deref(), now_ms as f64) {
                let env = detect_nightly_host_env();
                spawn_nightly_sweep(&persona, NightlyTriggerReason::Rollover, &env);
                rollover_line = ", day rolled over → nightly sweep".to_string();
                crate::log::info(
                    "heartbeat: day rolled over, spawned nightly sweep",
                    &[("persona", json!(persona)), ("previousFire", json!(prev))],
                );
            }
        }
    }

    // 7. Record the fire AFTER the primary work succeeded — doctor uses this
    //    marker's mtime to flag a dead heartbeat timer.
    record_heartbeat_fired(Some(&persona), now_ms as f64);

    // 9. One-line summary (TS: promoted, stale, indexed, embedded, notified,
    //    rollover).
    let _ = writeln!(
        out,
        "heartbeat ok: promoted {}, stale {}, indexed {}{}{}{}",
        r.promoted.len(),
        r.stale_recent.len(),
        r.indexed_files,
        note_embed_line,
        update_line,
        rollover_line
    );
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::memory::store;

    fn test_config(root: &Path) -> Config {
        // A minimal injected Config: only the fields the heartbeat reads.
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
            channels: json!({}),
            telegram_streaming: None,
            prompt_cache: None,
            tick: None,
            chattiness: None,
            update_channel: None,
            vault_agent_env: None,
            embeddings: json!({"provider": "none"}),
            retrieval: None,
            durable_facts: None,
            voice: json!({}),
            jev: None,
            p2p: None,
        }
    }

    fn seeded(root: &Path) -> (Config, PathBuf) {
        let config = test_config(root);
        let dir = config.personas_dir.join("p");
        std::fs::create_dir_all(dir.join("memory")).unwrap();
        std::fs::create_dir_all(dir.join("kb")).unwrap();
        std::fs::write(dir.join("IDENTITY.md"), "# Identity\n").unwrap();
        let index_path = root.join("index.sqlite");
        (config, index_path)
    }

    const NOW_MS: i64 = 1_766_000_000_000;

    #[test]
    fn missing_persona_dir_exits_two() {
        let tmp = tempfile::tempdir().unwrap();
        let config = test_config(tmp.path());
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_heartbeat_cli_with(RunHeartbeatCliInput {
            config: Some(&config),
            persona: Some("nobody"),
            now_ms: NOW_MS,
            index_path: Some(&tmp.path().join("index.sqlite")),
            out: &mut out,
            err: &mut err,
            seams: HeartbeatCliSeams::default(),
        });
        assert_eq!(code, 2);
        assert!(String::from_utf8_lossy(&err).contains("persona 'nobody' not found at"));
        assert!(out.is_empty());
    }

    #[test]
    fn prints_the_summary_line_and_records_the_fire_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let (config, index_path) = seeded(tmp.path());
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_heartbeat_cli_with(RunHeartbeatCliInput {
            config: Some(&config),
            persona: Some("p"),
            now_ms: NOW_MS,
            index_path: Some(&index_path),
            out: &mut out,
            err: &mut err,
            seams: HeartbeatCliSeams {
                update_check: Seam::Skip,
                embed_notes: Seam::Skip,
                heal_systemd: Seam::Skip,
                rotate_logs: Seam::Skip,
                trigger_nightly: Seam::Skip,
            },
        });
        assert_eq!(code, 0, "err: {}", String::from_utf8_lossy(&err));
        let line = String::from_utf8_lossy(&out).into_owned();
        assert!(
            line.starts_with("heartbeat ok: promoted "),
            "summary line: {line}"
        );
        assert!(line.ends_with('\n'));
        assert!(line.contains("indexed "));
        // The heartbeat store was created and the drawers table is there.
        assert!(config.memory_db_path.exists());
        let _ = store::open(&config.memory_db_path).unwrap();
    }

    #[test]
    fn embed_line_appears_only_when_chunks_were_embedded_or_failed() {
        let tmp = tempfile::tempdir().unwrap();
        let (config, index_path) = seeded(tmp.path());
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut embed = |_c: &Config, _d: &Path, _p: &str| {
            Some(EmbedNotesResult {
                embedded_chunks: 4,
                skipped_chunks: 9,
                failed_chunks: 0,
            })
        };
        let code = run_heartbeat_cli_with(RunHeartbeatCliInput {
            config: Some(&config),
            persona: Some("p"),
            now_ms: NOW_MS,
            index_path: Some(&index_path),
            out: &mut out,
            err: &mut err,
            seams: HeartbeatCliSeams {
                update_check: Seam::Skip,
                embed_notes: Seam::Custom(&mut embed),
                heal_systemd: Seam::Skip,
                rotate_logs: Seam::Skip,
                trigger_nightly: Seam::Skip,
            },
        });
        assert_eq!(code, 0);
        let line = String::from_utf8_lossy(&out).into_owned();
        assert!(line.contains(", embedded 4 chunks"), "summary line: {line}");

        // Nothing embedded and nothing failed → no embed clause.
        let mut out2 = Vec::new();
        let mut err2 = Vec::new();
        let mut empty = |_c: &Config, _d: &Path, _p: &str| {
            Some(EmbedNotesResult {
                embedded_chunks: 0,
                skipped_chunks: 3,
                failed_chunks: 0,
            })
        };
        let code = run_heartbeat_cli_with(RunHeartbeatCliInput {
            config: Some(&config),
            persona: Some("p"),
            now_ms: NOW_MS + 1000,
            index_path: Some(&index_path),
            out: &mut out2,
            err: &mut err2,
            seams: HeartbeatCliSeams {
                update_check: Seam::Skip,
                embed_notes: Seam::Custom(&mut empty),
                heal_systemd: Seam::Skip,
                rotate_logs: Seam::Skip,
                trigger_nightly: Seam::Skip,
            },
        });
        assert_eq!(code, 0);
        assert!(!String::from_utf8_lossy(&out2).contains("embedded"));
    }

    #[test]
    fn rollover_seam_fires_only_through_the_injected_hook() {
        let tmp = tempfile::tempdir().unwrap();
        let (config, index_path) = seeded(tmp.path());
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut calls: Vec<(String, &'static str)> = Vec::new();
        let mut nightly = |p: &str, reason: NightlyTriggerReason| {
            calls.push((p.to_string(), reason.as_str()));
        };
        let code = run_heartbeat_cli_with(RunHeartbeatCliInput {
            config: Some(&config),
            persona: Some("p"),
            now_ms: NOW_MS,
            index_path: Some(&index_path),
            out: &mut out,
            err: &mut err,
            seams: HeartbeatCliSeams {
                update_check: Seam::Skip,
                embed_notes: Seam::Skip,
                heal_systemd: Seam::Skip,
                rotate_logs: Seam::Skip,
                trigger_nightly: Seam::Custom(&mut nightly),
            },
        });
        assert_eq!(code, 0);
        assert_eq!(calls, vec![("p".to_string(), "rollover")]);
    }

    #[test]
    fn a_failing_seam_never_changes_the_exit_code() {
        let tmp = tempfile::tempdir().unwrap();
        let (config, index_path) = seeded(tmp.path());
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut rot = || None;
        let code = run_heartbeat_cli_with(RunHeartbeatCliInput {
            config: Some(&config),
            persona: Some("p"),
            now_ms: NOW_MS,
            index_path: Some(&index_path),
            out: &mut out,
            err: &mut err,
            seams: HeartbeatCliSeams {
                update_check: Seam::Skip,
                embed_notes: Seam::Skip,
                heal_systemd: Seam::Skip,
                rotate_logs: Seam::Custom(&mut rot),
                trigger_nightly: Seam::Skip,
            },
        });
        assert_eq!(code, 0);
        assert!(String::from_utf8_lossy(&out).contains("heartbeat ok:"));
    }

    #[test]
    fn the_update_check_shows_in_the_summary_and_never_fails_the_heartbeat() {
        let result = |status, latest: Option<&str>, error: Option<&str>| CheckAndNotifyOnceResult {
            status,
            latest_version: latest.map(str::to_string),
            notified_recipients: Some(1),
            error: error.map(str::to_string),
        };
        for (answer, line) in [
            (
                result(CheckStatus::Notified, Some("1.2.0"), None),
                ", notified update 1.2.0\n",
            ),
            (
                result(CheckStatus::ReleaseCheckFailed, None, Some("HTTP 503")),
                ", update-check failed (HTTP 503)\n",
            ),
            (
                result(CheckStatus::AlreadyNotified, Some("1.2.0"), None),
                "",
            ),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let (config, index_path) = seeded(tmp.path());
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let mut check = |_c: &Config| answer.clone();
            let code = run_heartbeat_cli_with(RunHeartbeatCliInput {
                config: Some(&config),
                persona: Some("p"),
                now_ms: NOW_MS,
                index_path: Some(&index_path),
                out: &mut out,
                err: &mut err,
                seams: HeartbeatCliSeams {
                    update_check: Seam::Custom(&mut check),
                    embed_notes: Seam::Skip,
                    heal_systemd: Seam::Skip,
                    rotate_logs: Seam::Skip,
                    trigger_nightly: Seam::Skip,
                },
            });
            assert_eq!(code, 0);
            let text = String::from_utf8_lossy(&out).into_owned();
            assert!(text.ends_with(line), "{text}");
            assert_eq!(text.contains("update"), !line.is_empty(), "{text}");
        }
    }
}

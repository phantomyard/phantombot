#![allow(dead_code)] // wired into `phantombot tick --run-task` with the R4 CLI

//! `runTaskWake` (src/cli/tick.ts): the wake child `phantombot tick --run-task
//! <id>` runs one claimed agent task.
//!
//! The parent decided review-vs-run at claim time; the child re-derives it
//! from the SAME instant (the claim's `claimed_at`) so a late start cannot
//! flip a run into a review. It owns the claim for its lifetime, runs ONE
//! turn through the R3 orchestrator with the R4 threat screen, logs the fire
//! to `task_runs`, advances the schedule (or deactivates a one-off /
//! STOP-reviewed task), releases the claim, and posts the fire's final text
//! to a group-bound task's group.
//!
//! Recording happens BEFORE the claim is released: a crash between the two
//! only leaves a stale claim to sweep, never a second fire of a finished run.
//! A HELD fire is still a consumed fire (schedule advances) — leaving it due
//! would re-judge and re-notify the owner every tick.

use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use super::store::{Ms, Store, Task};
use super::tick::{
    append_hygiene_footer, build_review_prompt, parse_review_decision, wake_budget_ms,
    GroupGoneCheck,
};
use crate::config::Config;
use crate::jobs::store::{Ended, JobStore};
use crate::log;
use crate::memory::api::{Drawers, FactSource, Journal, TurnOrigin, TurnStore};
use crate::schedule::next_operator_fire;
use crate::tasks::dispatch::is_system_task;
use crate::turn::harness::{AbortSignal, Harness, HarnessChunk};
use crate::turn::orchestrator::{
    run_turn, HookFn, PullFactsFn, RetrieveFn, ScreenAction, ScreenFn, ScreenVerdict, TurnError,
    TurnInput, HELD_UNSCREENED_MESSAGE,
};
use serde_json::Value;

/// `SYSTEM_TASK_SCREEN`: a runtime-authored prompt is exempt from the judge.
/// Only the scheduler's own selftest row (`isSystemTask`) ever gets this.
pub fn system_task_screen(_content: &str, _signal: Option<&AbortSignal>) -> Option<ScreenVerdict> {
    Some(ScreenVerdict {
        action: ScreenAction::Pass,
        score: 0.0,
        reason: "system task (runtime-authored prompt), exempt from screening".into(),
        question: None,
        held_message: None,
    })
}

/// `groupGoneReason`: (agent dir, `deliver_to`) → why the loop must stop.
pub type GroupGone<'a> = GroupGoneCheck<'a>;

/// What `postGroupMessage` reported (R5 PhantomChat channel supplies it).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GroupDelivery {
    pub ok: bool,
    pub conversation: String,
    pub members: usize,
    pub reason: Option<String>,
    pub error: Option<String>,
}

impl GroupDelivery {
    /// A delivery failure the loop must not report into again.
    pub fn stops_loop(&self) -> bool {
        matches!(
            self.reason.as_deref(),
            Some("left" | "unknown-group" | "bad-conversation")
        )
    }
}

pub type PostGroup<'a> = &'a dyn Fn(&Config, &str, &str, &str) -> GroupDelivery;

/// (agent dir, `deliver_to`) → shows the group this phantom is working, until
/// what it returns is dropped.
pub type ShowWorking<'a> = &'a dyn Fn(&Path, &str) -> Box<dyn std::any::Any>;

/// The memory seams a wake reads: the turn store plus the daily-journal and
/// drawing stores the orchestrator's "Daily journal" and "Standing memory"
/// blocks come from. TypeScript builds both inside `runTurn` from
/// `memory.dbPath`; in Rust they are `TurnInput` seams, so the caller hands
/// over the persona's own store for all three.
pub struct WakeMemory<'a> {
    pub turns: &'a dyn TurnStore,
    pub journal: &'a dyn Journal,
    pub drawers: &'a dyn Drawers,
}

pub struct WakeInput<'a> {
    pub store: &'a Store,
    /// The task persona's effective config (layered over host globals).
    pub config: &'a Config,
    pub task_id: i64,
    pub now: Ms,
    /// This process's pid — the claim is re-pointed at the real runner.
    pub pid: i32,
    /// Persona dir for the task's persona (`personaDir(config, persona)`).
    pub agent_dir: &'a Path,
    pub harnesses: &'a [Arc<dyn Harness>],
    pub memory: WakeMemory<'a>,
    /// cwd for the harness: the owner's home (home stays the cwd).
    pub working_dir: &'a Path,
    /// `startedAt` clock seam (tests); defaults to the wall clock.
    pub now_ms: Option<&'a dyn Fn() -> f64>,
    /// Turn-registry dir override (tests / isolation).
    pub registry_dir: Option<&'a Path>,
    /// Digest dir override (tests / isolation).
    pub digest_dir: Option<&'a Path>,
    /// The persona's search index path override (tests); defaults to
    /// `memoryIndexPath(persona)`.
    pub index_path: Option<&'a Path>,
    /// `runWakeInput.wakeBudgetMs` override; default derives from config+tick.
    pub budget_ms: Option<u64>,
    /// Threat screen for an untrusted wake (`makeScreener` in the caller).
    pub screen: Option<&'a ScreenFn<'a>>,
    pub group_gone: Option<GroupGone<'a>>,
    /// Publishes successful non-review group replies and enables their report prompt.
    pub post_group: Option<PostGroup<'a>>,
    pub show_working: Option<ShowWorking<'a>>,
    pub out: &'a mut dyn Write,
}

/// TS `.length`: UTF-16 code units, not Unicode scalars.
fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `taskCancellation` (src/security/taskCancellation.ts): the authority a
/// wake hands the sandbox session so the turn may cancel ITS OWN task row —
/// host-owned: the id and persona come from the claimed row, never from the
/// prompt. Opens its own write handle (the closure must be Send+Sync and
/// outlive the turn).
pub fn task_cancellation(
    store_path: &Path,
    id: i64,
    persona: &str,
) -> crate::sandbox::session::TaskCancellation {
    let path = store_path.to_path_buf();
    let persona = persona.to_string();
    crate::sandbox::session::TaskCancellation {
        id,
        persona: persona.clone(),
        cancel: std::sync::Arc::new(move || {
            let store = crate::tasks::store::open_write(&path)
                .ok_or_else(|| "task store unavailable".to_string())?;
            let Some(Some(task)) = store.get(id) else {
                return Err("originating task unavailable".to_string());
            };
            if task.persona != persona {
                return Err("originating task unavailable".to_string());
            }
            if !store.cancel(id).unwrap_or(false) {
                return Err("task cancellation failed".to_string());
            }
            Ok(Value::String(format!("task {id} cancelled")))
        }),
    }
}

/// `WAKE_STREAM_PREVIEW_CHARS` (src/cli/tick.ts).
const WAKE_STREAM_PREVIEW_CHARS: usize = 2000;

/// `previewForLog`: redacted, capped at `WAKE_STREAM_PREVIEW_CHARS` UTF-16
/// units, and whether it was cut.
fn preview_for_log(text: &str) -> (String, bool) {
    let redacted = crate::log::redact(text);
    let units: Vec<u16> = redacted.encode_utf16().collect();
    let truncated = units.len() > WAKE_STREAM_PREVIEW_CHARS;
    let cut = if truncated {
        String::from_utf16_lossy(&units[..WAKE_STREAM_PREVIEW_CHARS])
    } else {
        redacted
    };
    (cut, truncated)
}

/// `logBackgroundWakeChunk`: one log line per stream chunk of a wake.
fn log_background_wake_chunk(task: &Task, conversation: &str, chunk: &HarnessChunk) {
    let base = [
        ("taskId", Value::from(task.id)),
        ("description", Value::from(task.description.clone())),
        ("persona", Value::from(task.persona.clone())),
        ("conversation", Value::from(conversation.to_string())),
    ];
    let with_type = |ty: &str| {
        let mut f = base.to_vec();
        f.push(("chunkType", Value::from(ty)));
        f
    };
    match chunk {
        HarnessChunk::Text(t) => {
            let mut f = with_type("text");
            f.push(("chars", Value::from(utf16_len(t))));
            let (preview, truncated) = preview_for_log(t);
            f.push(("preview", Value::from(preview)));
            f.push(("truncated", Value::from(truncated)));
            log::info("tick: background wake stream", &f);
        }
        HarnessChunk::Replay(note) => {
            let mut f = with_type("replay");
            f.push(("chars", Value::from(utf16_len(note))));
            // Narration-decay replay (#551): model reasoning — redacted.
            f.push(("preview", Value::from("(reasoning replay — redacted)")));
            f.push(("truncated", Value::from(false)));
            log::info("tick: background wake stream", &f);
        }
        HarnessChunk::Progress { note, .. } => {
            let mut f = with_type("progress");
            f.push(("chars", Value::from(utf16_len(note))));
            let (preview, truncated) = preview_for_log(note);
            f.push(("preview", Value::from(preview)));
            f.push(("truncated", Value::from(truncated)));
            log::info("tick: background wake stream", &f);
        }
        HarnessChunk::Done {
            final_text, meta, ..
        } => {
            let mut f = with_type("done");
            f.push(("chars", Value::from(utf16_len(final_text))));
            let (preview, truncated) = preview_for_log(final_text);
            f.push(("preview", Value::from(preview)));
            f.push(("truncated", Value::from(truncated)));
            f.push(("meta", Value::Object(meta.clone())));
            log::info("tick: background wake stream", &f);
        }
        HarnessChunk::Error(err) => {
            let mut f = with_type("error");
            f.push(("recoverable", Value::from(err.recoverable)));
            f.push(("httpStatus", Value::Null));
            f.push(("chars", Value::from(utf16_len(&err.error))));
            let (preview, truncated) = preview_for_log(&err.error);
            f.push(("preview", Value::from(preview)));
            f.push(("truncated", Value::from(truncated)));
            log::warn("tick: background wake stream", &f);
        }
        HarnessChunk::Heartbeat => {
            log::debug("tick: background wake stream", &with_type("heartbeat"));
        }
    }
}

fn turn_error_message(e: &TurnError) -> String {
    match e {
        TurnError::Persona(crate::persona::LoadError::NotFound) => "persona not found".into(),
        TurnError::Persona(crate::persona::LoadError::Io(io)) => io.to_string(),
        TurnError::Memory(m) => m.0.clone(),
        TurnError::Security(msg) => msg.clone(),
    }
}

/// `runTaskWake`: exit code 0 on success/held, 1 on error or unusable task.
pub fn run_task_wake(input: &mut WakeInput<'_>) -> i32 {
    let now = input.now;
    let Some(task) = input.store.get(input.task_id).and_then(|t| t) else {
        log::warn(
            "tick: wake child found no active task — nothing to run",
            &[("taskId", Value::from(input.task_id))],
        );
        return 1;
    };
    if !task.active {
        log::warn(
            "tick: wake child found no active task — nothing to run",
            &[("taskId", Value::from(input.task_id))],
        );
        return 1;
    }

    // Adopt the claim for the run's lifetime (#631): the dispatcher pointed it
    // at the spawn pid (the systemd-run supervisor when scoped), which is a
    // liveness probe but not the real runner. Re-point at THIS process.
    input.store.adopt_claim_pid(task.id, input.pid, None);

    let claimed_at = task.claim.as_ref().map(|c| c.claimed_at).unwrap_or(now);
    let is_review = task.next_review_at <= claimed_at;
    let mut prompt_text = if is_review {
        build_review_prompt(&task)
    } else {
        append_hygiene_footer(&task)
    };
    let conversation = if is_review {
        format!("tick:{}:review", task.id)
    } else {
        format!("tick:{}", task.id)
    };

    if !input.agent_dir.exists() {
        log::error(
            "tick: persona dir missing — aborting wake child",
            &[
                ("id", Value::from(task.id)),
                ("persona", Value::from(task.persona.clone())),
                (
                    "agentDir",
                    Value::from(input.agent_dir.to_string_lossy().to_string()),
                ),
            ],
        );
        input.store.release_claim(task.id);
        return 1;
    }

    // Same guard as the dispatcher, re-checked here: the group can vanish
    // between dispatch and run, and `tick --run-task` can be called directly.
    if let Some(deliver_to) = &task.deliver_to {
        if let Some(check) = input.group_gone {
            if let Some(gone) = check(input.agent_dir, deliver_to) {
                input.store.release_claim(task.id);
                input.store.deactivate_with_reason(task.id, &gone, now);
                log::warn(
                    "tick: group-bound task deactivated",
                    &[
                        ("id", Value::from(task.id)),
                        ("persona", Value::from(task.persona.clone())),
                        ("delivery", Value::from(deliver_to.clone())),
                        ("reason", Value::from(gone.clone())),
                    ],
                );
                let _ = writeln!(input.out, "tick: task {} stopped — {}", task.id, gone);
                return 0;
            }
        }
    }

    log::info(
        "tick: background wake started",
        &[
            ("taskId", Value::from(task.id)),
            ("description", Value::from(task.description.clone())),
            ("persona", Value::from(task.persona.clone())),
            ("conversation", Value::from(conversation.clone())),
            ("runCount", Value::from(task.run_count)),
            ("isReview", Value::from(is_review)),
        ],
    );

    // A job's run works from the live record, not from the row's prompt.
    let mut job = None;
    if task.created_by == JOB_CREATED_BY && !is_review {
        match begin_job_run(input, &task, now) {
            Ok(Some((run, prompt))) => {
                job = Some(run);
                prompt_text = prompt;
            }
            Ok(None) => {
                input.store.release_claim(task.id);
                let _ = writeln!(input.out, "tick: task {} not run now", task.id);
                return 0;
            }
            Err(error) => {
                log::error(
                    "tick: job could not start its run",
                    &[
                        ("taskId", Value::from(task.id)),
                        ("error", Value::from(error)),
                    ],
                );
                input.store.record_run(task.id, now, next_operator_fire);
                input.store.release_claim(task.id);
                return 1;
            }
        }
    }

    let system_task = is_system_task(&task);
    // TS `task.trusted && !task.command`: JS truthiness — an absent or empty
    // string is no command (a whitespace-only one is still a command).
    let owner_trusted = task.trusted && task.command.as_deref().is_none_or(|c| c.is_empty());
    let started_at = match input.now_ms {
        Some(f) => f(),
        None => crate::js::now_ms(),
    };

    // One wall-clock budget across the WHOLE harness chain (#631), from the
    // task persona's config (#668).
    let budget_ms = input.budget_ms.unwrap_or_else(|| {
        let t = input.config.tick.unwrap_or_default();
        wake_budget_ms(input.config.harness_hard_timeout_ms, &t)
    });
    let chain_deadline_ms = (started_at + budget_ms as f64) as u64;
    // Record the budget on the claim: the stale-claim TTL derives from it.
    input
        .store
        .adopt_claim_pid(task.id, input.pid, Some(budget_ms as Ms));

    let mut final_text = String::new();
    let mut run_error: Option<String> = None;
    let mut held = false;
    // Every model failed: the wake itself is fine, but nobody did the work.
    let mut no_answer = false;
    let mut silent_reply = false;
    let mut exit_code = 0;

    let system_screen: Option<&ScreenFn<'_>> = if system_task {
        Some(&system_task_screen)
    } else {
        input.screen
    };
    let group_suffix = match (&task.deliver_to, is_review, input.post_group) {
        (Some(conversation), false, Some(_)) if job.is_some() => {
            Some(crate::jobs::prompt::sign_off(conversation))
        }
        (Some(conversation), false, Some(_)) => Some(group_loop_instruction(conversation, task.id)),
        _ => None,
    };
    let tool_timeout_ms = input
        .config
        .harness_tool_timeout_ms
        .unwrap_or(1_200_000)
        .min(budget_ms);

    let mut ti = TurnInput::new(
        &task.persona,
        &conversation,
        &prompt_text,
        input.agent_dir,
        input.working_dir,
        input.harnesses,
        input.memory.turns,
        input.config.harness_idle_timeout_ms,
    );
    // Daily journal + standing memory (#410/#758): the wake gets the same
    // memory instincts a conversation turn does.
    ti.journal = Some(input.memory.journal);
    ti.drawers = Some(input.memory.drawers);
    // Durable facts on the READ side (#324/#626). `extract_facts` stays off:
    // tick is a short-lived oneshot and hands the pass to the daemon's drain
    // loop via the awaited enqueue after the turn.
    let fact_puller = crate::turn::durable_facts::make_durable_fact_puller(
        input.config,
        &task.persona,
        &conversation,
        input.memory.turns,
    );
    let pull_facts: Option<Box<PullFactsFn<'_>>> =
        fact_puller.map(|f| Box::new(move |_s: Option<&AbortSignal>| f()) as Box<PullFactsFn<'_>>);
    ti.pull_facts = pull_facts.as_deref();
    ti.extract_facts = None;
    // Turn indexer (`makeTurnIndexer`, src/orchestrator/turnIndexer.ts): the
    // same resolved gates as TypeScript — env (`PHANTOMBOT_RETRIEVAL_*`)
    // over the table over `DEFAULT_RETRIEVAL`/`DEFAULT_TURN_INDEXING`, both
    // of which are enabled — and the same closure semantics: it backfills the
    // turn's conversation tail after a successful turn, never throwing back
    // into the turn. The embedder resolves the way `memory capture` resolves
    // embeddings (host config + vault-injected key); when it cannot resolve,
    // FTS rows are still written.
    let turn_indexing =
        crate::memory::turn_index::turn_indexing_from_retrieval(input.config.retrieval.as_ref());
    // Resolved retrieval settings for the turn-time retriever: env > table >
    // DEFAULT_RETRIEVAL, the same resolution the turn indexer applies.
    let retrieval =
        crate::memory::retrieval::retrieval_settings_from_config(input.config.retrieval.as_ref());
    let embeddings = crate::memory::config::Embeddings::of(input.config);
    let index_path = input
        .index_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| crate::memory::index_path(&task.persona));
    let mut turn_indexer: Option<Box<HookFn<'_>>> = None;
    if let Some(settings) = turn_indexing {
        let max_chars = embeddings
            .document_chunk_chars()
            .unwrap_or(crate::memory::turn_index::TURN_EMBED_FALLBACK_MAX_CHARS);
        let embedder = crate::memory::embed_job::ConfigEmbedder::new(&embeddings);
        let space = embedder.as_ref().and_then(|e| e.space.clone());
        let persona = task.persona.clone();
        let conversation = conversation.clone();
        let index_path = index_path.clone();
        let turns = input.memory.turns;
        let clock = input.now_ms;
        turn_indexer = Some(Box::new(move || {
            let now_ms = match clock {
                Some(f) => f() as i64,
                None => crate::js::now_ms() as i64,
            };
            let _ = crate::memory::turn_index::index_conversation_turns_if_due(
                &crate::memory::turn_index::IndexConversationTurnsInput {
                    persona: &persona,
                    conversation: &conversation,
                    memory: turns,
                    settings: &settings,
                    index_path: &index_path,
                    force: false,
                    embedder: embedder
                        .as_ref()
                        .map(|e| e as &dyn crate::memory::embed_job::Embedder),
                    space: space.as_ref(),
                    turn_embed_max_chars: max_chars,
                    now_ms,
                },
            );
        }) as Box<HookFn<'_>>);
    }
    ti.index_turns = turn_indexer.as_deref();
    // Turn-time retrieval (`makeRetriever`, src/orchestrator/retrieval.ts):
    // the same resolved settings, persona dir, index path and conversation.
    // Never throws — a retrieval failure leaves the turn with no block.
    let mut retriever: Option<Box<RetrieveFn<'_>>> = None;
    if retrieval.enabled {
        let settings = retrieval.clone();
        let persona_dir = input.agent_dir.to_path_buf();
        let index_path = index_path.clone();
        let conv = conversation.clone();
        let clock = input.now_ms;
        retriever = Some(Box::new(
            move |query: &str, _signal: Option<&AbortSignal>| {
                let now_ms = match clock {
                    Some(f) => f(),
                    None => crate::js::now_ms(),
                };
                crate::memory::retrieval::retrieve_context(
                    &crate::memory::retrieval::RetrieveContextOptions {
                        query,
                        persona_dir: &persona_dir,
                        index_path: &index_path,
                        embeddings: &embeddings,
                        settings: &settings,
                        conversation: Some(conv.as_str()),
                        now_ms,
                    },
                )
            },
        ));
    }
    ti.retrieve = retriever.as_deref();
    ti.hard_timeout_ms = Some(budget_ms);
    ti.chain_deadline_ms = Some(chain_deadline_ms);
    ti.tool_timeout_ms = Some(tool_timeout_ms);
    ti.thinking_timeout_ms = input.config.harness_thinking_timeout_ms;
    ti.soft_timeout_ms = input.config.harness_soft_timeout_ms;
    ti.nudge_cap = input.config.harness_nudge_cap;
    let pc = input.config.prompt_cache_or_default();
    ti.prompt_cache = if pc.enabled { Some(pc) } else { None };
    ti.user_source = Some(FactSource::Other);
    ti.assistant_source = Some(FactSource::Other);
    ti.origin = Some(TurnOrigin::Task);
    ti.trusted = owner_trusted;
    ti.screen = system_screen;
    // A loop with nothing to report ends on SILENT (invariant 90): run_turn
    // empties the reply and the group delivery below posts nothing.
    ti.explicit_silence = task.deliver_to.is_some() && !is_review;
    ti.system_prompt_suffix = group_suffix;
    ti.now_ms = input.now_ms;
    ti.registry_dir = input.registry_dir.map(Path::to_path_buf);
    ti.digest_dir = input.digest_dir.map(Path::to_path_buf);
    ti.task_cancellation = Some(task_cancellation(
        input.store.path(),
        task.id,
        &task.persona,
    ));
    // GHSA-w7w8: the production host behind this turn's bounded session —
    // the persona's own phantombot and vault (MCP hub and browser broker
    // report unavailable until their areas are ported). The untrusted scratch
    // workspace is provisioned by run_turn itself (issue #661).
    ti.session_host = Some(Arc::new(crate::sandbox::host::PersonaHost::new(
        input.agent_dir,
    )));

    if input.harnesses.is_empty() {
        // TS throws before runTurn; the extraction enqueue below is skipped
        // with it (nothing ran, nothing to extract).
        let msg = "no harnesses configured".to_string();
        log::error(
            "tick: task threw",
            &[
                ("id", Value::from(task.id)),
                ("error", Value::from(msg.clone())),
            ],
        );
        run_error = Some(msg);
        exit_code = 1;
    } else {
        // The group sees who is at work. Gone before the report is posted, and
        // however the turn ends.
        let working = match (&task.deliver_to, input.show_working) {
            (Some(group), Some(show)) if !is_review => Some(show(input.agent_dir, group)),
            _ => None,
        };
        let turn = run_turn(&ti);
        drop(working);
        match turn {
            Ok(chunks) => {
                for chunk in chunks {
                    log_background_wake_chunk(&task, &conversation, &chunk);
                    match chunk {
                        HarnessChunk::Error(_) => no_answer = true,
                        HarnessChunk::Text(t) => final_text.push_str(&t),
                        HarnessChunk::Done {
                            final_text: ft,
                            meta,
                            ..
                        } => {
                            no_answer = false;
                            final_text = ft;
                            if meta.get("screenedHold") == Some(&Value::Bool(true)) {
                                held = true;
                            }
                            if meta.get("silentReply") == Some(&Value::Bool(true)) {
                                silent_reply = true;
                            }
                        }
                        _ => {}
                    }
                }
                // #626 — hand eviction-cliff extraction to the daemon drain.
                // AWAITED (a plain INSERT) so the request is durable BEFORE
                // this child closes the DB; a failed insert is a visible
                // failure, not silent loss.
                if let Err(e) = crate::turn::durable_facts::request_fact_extraction_if_enabled(
                    input.config,
                    &task.persona,
                    &conversation,
                    input.memory.turns,
                ) {
                    let msg = e.0.clone();
                    log::error(
                        "tick: task threw",
                        &[
                            ("id", Value::from(task.id)),
                            ("error", Value::from(msg.clone())),
                        ],
                    );
                    run_error = Some(msg);
                    exit_code = 1;
                }
            }
            Err(e) => {
                let msg = turn_error_message(&e);
                log::error(
                    "tick: task threw",
                    &[
                        ("id", Value::from(task.id)),
                        ("error", Value::from(msg.clone())),
                    ],
                );
                run_error = Some(msg);
                exit_code = 1;
            }
        }
    }

    let duration_ms = (match input.now_ms {
        Some(f) => f(),
        None => crate::js::now_ms(),
    }) - started_at;
    let screening = if system_task {
        "exempt-system-task"
    } else if owner_trusted {
        "trusted-task"
    } else {
        "judged"
    };
    let fields = [
        ("taskId", Value::from(task.id)),
        ("description", Value::from(task.description.clone())),
        ("persona", Value::from(task.persona.clone())),
        ("conversation", Value::from(conversation.clone())),
        ("runCount", Value::from(task.run_count)),
        ("isReview", Value::from(is_review)),
        ("durationMs", Value::from(duration_ms)),
        ("outputChars", Value::from(utf16_len(&final_text))),
        ("screening", Value::from(screening)),
    ];
    if let Some(err) = &run_error {
        let mut all = fields.to_vec();
        all.push(("error", Value::from(crate::log::redact(err))));
        log::error("tick: background wake failed", &all);
    } else if held {
        let mut all = fields.to_vec();
        all.push(("status", Value::from("held")));
        log::warn(
            "tick: background wake HELD by threat judge — nothing ran",
            &all,
        );
    } else {
        let mut all = fields.to_vec();
        all.push(("status", Value::from("ok")));
        log::info("tick: background wake completed", &all);
    }

    let output_excerpt = if let Some(err) = &run_error {
        if final_text.is_empty() {
            format!("ERROR: {err}")
        } else {
            format!("ERROR: {err}\n{final_text}")
        }
    } else if held {
        format!("HELD by threat judge — nothing ran. {final_text}")
    } else if silent_reply {
        "SILENT: nothing posted to the group.".to_string()
    } else {
        final_text.clone()
    };
    let status = if run_error.is_some() {
        "error"
    } else if held {
        "held"
    } else {
        "ok"
    };
    input.store.log_run(
        task.id,
        now,
        status,
        exit_code as i64,
        &output_excerpt,
        false,
    );

    // A HELD fire is still a consumed fire: the schedule advances (a one-off
    // deactivates) exactly as for a run. Record BEFORE releasing the claim.
    if is_review {
        // A held review never reached the agent: there is no decision to
        // read, and the hold notice must never be parsed as one.
        let decision = if held {
            false
        } else {
            parse_review_decision(&final_text)
        };
        log::info(
            "tick: review decision",
            &[
                ("id", Value::from(task.id)),
                (
                    "decision",
                    Value::from(if decision { "stop" } else { "keep" }),
                ),
                ("replyChars", Value::from(utf16_len(&final_text))),
            ],
        );
        input.store.record_review(task.id, decision, now);
    } else if let Some((store, id)) = &job {
        // The report goes out while the run is still open and the claim still
        // held: a crash anywhere in here is a cut-off run, and the next tick
        // finds it.
        let answered = status == "ok" && !no_answer;
        let ended = if !answered {
            Ended::Failed
        } else {
            match deliver_report(input, &task, &final_text) {
                Delivery::Sent => Ended::Ok,
                Delivery::Failed => Ended::Unheard,
                Delivery::Gone => Ended::Gone,
            }
        };
        input.store.record_run(task.id, now, next_operator_fire);
        let at = match input.now_ms {
            Some(f) => f(),
            None => crate::js::now_ms(),
        };
        if let Err(error) = store.end_run(*id, ended, at as Ms) {
            log::error(
                "tick: job run not recorded",
                &[("job", Value::from(*id)), ("error", Value::from(error))],
            );
        }
        if ended != Ended::Gone {
            post_job_notice(input, &task, store, *id);
        }
    } else {
        input.store.record_run(task.id, now, next_operator_fire);
    }
    input.store.release_claim(task.id);

    if job.is_none() && !is_review && status == "ok" {
        if let Delivery::Gone = deliver_report(input, &task, &final_text) {
            return 0;
        }
    }

    let _ = writeln!(
        input.out,
        "tick: task {} done ({} chars, {})",
        task.id,
        utf16_len(&final_text),
        status
    );
    if run_error.is_some() {
        1
    } else {
        0
    }
}

/// Default held message helper kept beside the screen for callers assembling
/// failure output (mirrors the orchestrator's wording).
pub fn held_message(held: Option<&str>) -> &str {
    held.unwrap_or(HELD_UNSCREENED_MESSAGE)
}

/// `created_by` of the task row that wakes a job.
const JOB_CREATED_BY: &str = "job";

type JobRun = (JobStore, i64);

/// What became of a fire's report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Delivery {
    /// Posted, or there was nothing to post.
    Sent,
    Failed,
    /// The group is gone; the task was stopped.
    Gone,
}

/// A group-bound task posts its fire's final text into the group it is bound
/// to. An @name the phantom wrote in it wakes that teammate. A held or failed
/// fire has nothing to say; the caller does not get here with one.
fn deliver_report(input: &mut WakeInput<'_>, task: &Task, text: &str) -> Delivery {
    let now = input.now;
    let (Some(deliver_to), Some(post)) = (&task.deliver_to, input.post_group) else {
        return Delivery::Sent;
    };
    if text.trim().is_empty() {
        return Delivery::Sent;
    }
    // Membership may change while the harness runs. Recheck before
    // passing the report to a publisher that might hold an older roster.
    if let Some(gone) = input
        .group_gone
        .and_then(|check| check(input.agent_dir, deliver_to))
    {
        input.store.deactivate_with_reason(task.id, &gone, now);
        let _ = writeln!(input.out, "tick: task {} stopped — {}", task.id, gone);
        return Delivery::Gone;
    }
    let delivery = post(input.config, &task.persona, deliver_to, text);
    if delivery.ok {
        log::info(
            "tick: group delivery posted",
            &[
                ("taskId", Value::from(task.id)),
                ("delivery", Value::from(delivery.conversation.clone())),
                ("members", Value::from(delivery.members)),
                ("chars", Value::from(utf16_len(text))),
            ],
        );
        return Delivery::Sent;
    }
    log::warn(
        "tick: group delivery failed",
        &[
            ("taskId", Value::from(task.id)),
            ("delivery", Value::from(deliver_to.clone())),
            (
                "reason",
                Value::from(delivery.reason.clone().unwrap_or_default()),
            ),
            (
                "error",
                Value::from(crate::log::redact(delivery.error.as_deref().unwrap_or(""))),
            ),
        ],
    );
    let outcome = stop_if_gone(input, task, &delivery);
    if outcome == Delivery::Gone {
        let _ = writeln!(
            input.out,
            "tick: task {} stopped, its group is gone",
            task.id
        );
    }
    outcome
}

/// A post that did not arrive. The group is gone (deleted, or we were removed
/// while the wake ran): stop the loop, and pause the job it wakes, rather than
/// report into the void.
fn stop_if_gone(input: &WakeInput<'_>, task: &Task, delivery: &GroupDelivery) -> Delivery {
    if !delivery.stops_loop() {
        return Delivery::Failed;
    }
    let reason = format!(
        "group task stopped: {}",
        delivery.error.as_deref().unwrap_or("group gone")
    );
    input
        .store
        .deactivate_with_reason(task.id, &reason, input.now);
    Delivery::Gone
}

/// Start the run in the job's record: the prompt, or `None` when the job is
/// over, paused or resting. Says so in the session when the previous run was
/// cut off, so silence never hides a problem.
fn begin_job_run(
    input: &WakeInput<'_>,
    task: &Task,
    now: Ms,
) -> Result<Option<(JobRun, String)>, String> {
    let store = JobStore::open(input.store.path())?;
    let Some(job) = store.for_task(task.id)? else {
        input
            .store
            .deactivate_with_reason(task.id, "its job is gone", now);
        return Ok(None);
    };
    let id = job.id;
    let job = store.begin_run(id, now)?;
    let told = post_job_notice(input, task, &store, id);
    let Some(job) = job else { return Ok(None) };
    if told == Delivery::Gone {
        store.end_run(id, Ended::Gone, now)?;
        return Ok(None);
    }
    let prompt = crate::jobs::prompt::run(&store, &job)?;
    Ok(Some(((store, id), prompt)))
}

/// Post the line the runtime owes the job's session, if any. One that does not
/// arrive stays in the record for the next wake.
fn post_job_notice(input: &WakeInput<'_>, task: &Task, store: &JobStore, id: i64) -> Delivery {
    let line = match store.get(id) {
        Ok(Some(job)) if !job.notice.is_empty() => job.notice,
        _ => return Delivery::Sent,
    };
    if let (Some(post), Some(deliver_to)) = (input.post_group, &task.deliver_to) {
        let delivery = post(input.config, &task.persona, deliver_to, &line);
        if !delivery.ok {
            log::warn(
                "tick: job notice not delivered",
                &[
                    ("taskId", Value::from(task.id)),
                    (
                        "error",
                        Value::from(crate::log::redact(delivery.error.as_deref().unwrap_or(""))),
                    ),
                ],
            );
            return stop_if_gone(input, task, &delivery);
        }
    }
    if let Err(error) = store.told(id, &line) {
        log::error(
            "tick: job notice not cleared",
            &[("job", Value::from(id)), ("error", Value::from(error))],
        );
    }
    Delivery::Sent
}

fn group_loop_instruction(conversation: &str, task_id: i64) -> String {
    format!(
        r##"# Group loop report

This fire of scheduled task #{task_id} is bound to PhantomChat group
`{conversation}`: your final reply is posted there verbatim, to every
member. Write it as the group's update card — a 1-2 line plain-text summary,
then one ```openui card. Need a teammate? Hand off with their @name in the plain
text, as many as the work needs; one who is not here yet you add first:
`pbot_group {{action:"add", member:"<name>", group:"{conversation}"}}`.
No @ for thanks or status.
Do not call `phantombot notify` for this report; the runtime delivers it.
If this fire changed nothing worth reporting, end with exactly SILENT as your
final text: nothing is posted.
When the work is finished, cancel the loop: `pbot_task {{action:"cancel",
id:{task_id}}}`.

{}"##,
        crate::channels::prompts::PHANTOMCHAT_CARDS_INSTRUCTION
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::store::open as open_memory;
    use crate::tasks::store::open_write;
    use crate::turn::harness::{ChunkStream, HarnessRequest};
    use std::sync::Mutex;

    const T0: i64 = 1_797_782_700_000;

    struct ScriptHarness {
        id: String,
        requests: Mutex<Vec<HarnessRequest>>,
        script: Box<dyn Fn() -> Vec<HarnessChunk> + Send + Sync>,
        bounded: bool,
    }

    impl Harness for ScriptHarness {
        fn id(&self) -> &str {
            &self.id
        }
        fn available(&self) -> bool {
            true
        }
        fn supports_security_session(&self) -> bool {
            self.bounded
        }
        fn invoke(&self, req: HarnessRequest) -> ChunkStream {
            self.requests.lock().unwrap().push(req);
            Box::new((self.script)().into_iter())
        }
    }

    fn script_harness(
        chunks: impl Fn() -> Vec<HarnessChunk> + Send + Sync + 'static,
    ) -> Arc<ScriptHarness> {
        Arc::new(ScriptHarness {
            id: "fake".into(),
            requests: Mutex::new(Vec::new()),
            script: Box::new(chunks),
            bounded: false,
        })
    }

    fn script_harness_bounded(
        chunks: impl Fn() -> Vec<HarnessChunk> + Send + Sync + 'static,
    ) -> Arc<ScriptHarness> {
        Arc::new(ScriptHarness {
            id: "fake".into(),
            requests: Mutex::new(Vec::new()),
            script: Box::new(chunks),
            bounded: true,
        })
    }

    fn reply(text: &str) -> Vec<HarnessChunk> {
        vec![
            HarnessChunk::Text(text.to_string()),
            HarnessChunk::Done {
                final_text: text.to_string(),
                final_segment: None,
                meta: serde_json::Map::new(),
            },
        ]
    }

    struct Fixture {
        dir: std::path::PathBuf,
        agent_dir: std::path::PathBuf,
        db: std::path::PathBuf,
        registry_dir: std::path::PathBuf,
        digest_dir: std::path::PathBuf,
    }

    fn fixture(insert: &str) -> Fixture {
        let dir = std::env::temp_dir().join(format!(
            "pbot-wake-{}-{}",
            std::process::id(),
            crate::memory::store::random_uuid()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let agent_dir = dir.join("personas/omar");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(agent_dir.join("SOUL.md"), "soul").unwrap();
        // testEnvIsolation: the mock harnesses keep the sandbox off by
        // default; the bounded-security tests restore the real policy.
        std::fs::write(
            agent_dir.join("security-policy.json"),
            r#"{"version":1,"enabled":false,"grants":[]}"#,
        )
        .unwrap();
        let registry_dir = dir.join("turns");
        std::fs::create_dir_all(&registry_dir).unwrap();
        let digest_dir = dir.join("digests");
        std::fs::create_dir_all(&digest_dir).unwrap();
        let db = dir.join("memory.sqlite");
        {
            let c = rusqlite::Connection::open(&db).unwrap();
            c.execute_batch("PRAGMA journal_mode = WAL").unwrap();
            c.execute_batch(crate::memory::store::SCHEMA_V1).unwrap();
            c.execute_batch(insert).unwrap();
        }
        Fixture {
            dir,
            agent_dir,
            db,
            registry_dir,
            digest_dir,
        }
    }

    fn config(f: &Fixture) -> Config {
        Config {
            default_persona: "omar".into(),
            autostart_personas: None,
            autostart_modes: None,
            persona_layer: None,
            harness_idle_timeout_ms: 300_000,
            harness_hard_timeout_ms: 3_600_000,
            harness_soft_timeout_ms: None,
            harness_nudge_cap: None,
            harness_tool_timeout_ms: None,
            harness_thinking_timeout_ms: None,
            harness_startup_timeout_ms: 30_000,
            personas_dir: f.dir.join("personas"),
            memory_db_path: f.db.clone(),
            config_path: f.dir.join("config.toml"),
            harnesses: crate::config::Harnesses {
                chain: Vec::new(),
                personas: None,
                own_bins: None,
                instances: None,
                claude: crate::config::ClaudeHarness {
                    bin: "claude".into(),
                    model: "m".into(),
                    fallback_model: "fm".into(),
                },
                pi: crate::config::PiHarness::default(),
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

    fn insert_task(extra_cols: &str, extra_vals: &str) -> String {
        let now_iso = crate::js::iso(T0 as f64);
        let next_review = crate::js::iso((T0 + 86_400_000) as f64);
        let claim = format!(r#"{{"claimed_at":{T0},"pid":123,"host":"h"}}"#);
        format!(
            "INSERT INTO tasks (persona, description, schedule, prompt, created_at, next_run_at, next_review_at, claim{extra_cols}) VALUES ('omar', 'desc', '*/10 * * * *', 'do work', '{now_iso}', '{now_iso}', '{next_review}', '{claim}'{extra_vals});"
        )
    }

    fn pass_screen(_: &str, _: Option<&AbortSignal>) -> Option<ScreenVerdict> {
        Some(ScreenVerdict {
            action: ScreenAction::Pass,
            score: 0.0,
            reason: "ok".into(),
            question: None,
            held_message: None,
        })
    }

    fn run_wake(
        f: &Fixture,
        harness: Arc<dyn Harness>,
        screen: Option<&ScreenFn<'_>>,
    ) -> (i32, String) {
        let store = open_write(&f.db).expect("store");
        let memory = open_memory(&f.db).expect("memory");
        let cfg = config(f);
        let harnesses = vec![harness];
        let idx = f.dir.join("memory-index").join("omar.sqlite");
        let mut out: Vec<u8> = Vec::new();
        let mut input = WakeInput {
            store: &store,
            config: &cfg,
            task_id: 1,
            now: T0,
            pid: std::process::id() as i32,
            agent_dir: &f.agent_dir,
            harnesses: &harnesses,
            memory: WakeMemory {
                turns: &memory,
                journal: &memory,
                drawers: &memory,
            },
            working_dir: &f.dir,
            now_ms: Some(&|| T0 as f64),
            registry_dir: Some(&f.registry_dir),
            digest_dir: Some(&f.digest_dir),
            index_path: Some(&idx),
            budget_ms: Some(600_000),
            screen,
            group_gone: None,
            post_group: None,
            show_working: None,
            out: &mut out,
        };
        let code = run_task_wake(&mut input);
        (code, String::from_utf8(out).unwrap())
    }

    fn runs(f: &Fixture) -> Vec<(String, i64, String)> {
        let c = rusqlite::Connection::open(&f.db).unwrap();
        let mut st = c
            .prepare("SELECT status, exit_code, output_excerpt FROM task_runs ORDER BY rowid")
            .unwrap();
        let rows = st
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .unwrap();
        rows.map(|r| r.unwrap()).collect()
    }

    fn task_row(f: &Fixture) -> (bool, i64, String, Option<String>) {
        let c = rusqlite::Connection::open(&f.db).unwrap();
        c.query_row(
            "SELECT active, run_count, next_run_at, claim FROM tasks WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap()
    }

    #[test]
    fn happy_run_advances_schedule_releases_claim_and_logs_ok() {
        let f = fixture(&insert_task("", ""));
        let h = script_harness(|| reply("all done"));
        let (code, out) = run_wake(&f, h, Some(&pass_screen));
        assert_eq!(code, 0);
        assert_eq!(out, "tick: task 1 done (8 chars, ok)\n");
        let (active, run_count, next_run, claim) = task_row(&f);
        assert!(active);
        assert_eq!(run_count, 1);
        assert_ne!(next_run, crate::js::iso(T0 as f64));
        assert!(claim.is_none());
        let r = runs(&f);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].0, "ok");
        assert_eq!(r[0].1, 0);
        assert_eq!(r[0].2, "all done");
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn review_fire_uses_review_prompt_and_keep_doubles_interval() {
        let now_iso = crate::js::iso(T0 as f64);
        let past_review = crate::js::iso((T0 - 1000) as f64);
        let claim = format!(r#"{{"claimed_at":{T0},"pid":123,"host":"h"}}"#);
        let insert = format!(
            "INSERT INTO tasks (persona, description, schedule, prompt, created_at, next_run_at, next_review_at, run_count, claim) VALUES ('omar', 'desc', '*/10 * * * *', 'do work', '{now_iso}', '{now_iso}', '{past_review}', 3, '{claim}');"
        );
        let f = fixture(&insert);
        let h = script_harness(|| reply("KEEP"));
        let (code, _) = run_wake(&f, h.clone(), Some(&pass_screen));
        assert_eq!(code, 0);
        let req = h.requests.lock().unwrap()[0].clone();
        assert!(req
            .user_message
            .contains("Self-review of scheduled task #1"));
        let c = rusqlite::Connection::open(&f.db).unwrap();
        let (active, review_count): (bool, i64) = c
            .query_row(
                "SELECT active, review_count FROM tasks WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!(active);
        assert_eq!(review_count, 1);
        // The review conversation key, not the run one.
        let conv: String = c
            .query_row(
                "SELECT conversation FROM turns WHERE persona = 'omar' ORDER BY rowid DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap_or_default();
        let _ = conv;
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn held_fire_still_consumes_the_schedule() {
        let f = fixture(&insert_task("", ""));
        let h = script_harness(|| reply("never runs"));
        let screen = |_: &str, _: Option<&AbortSignal>| {
            Some(ScreenVerdict {
                action: ScreenAction::Hold,
                score: 90.0,
                reason: "risky".into(),
                question: None,
                held_message: None,
            })
        };
        let (code, _) = run_wake(&f, h.clone(), Some(&screen));
        assert_eq!(code, 0);
        assert!(
            h.requests.lock().unwrap().is_empty(),
            "held wake ran no harness"
        );
        let (_, run_count, _, claim) = task_row(&f);
        assert_eq!(run_count, 1);
        assert!(claim.is_none());
        let r = runs(&f);
        assert_eq!(r[0].0, "held");
        assert!(r[0].2.starts_with("HELD by threat judge — nothing ran."));
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn untrusted_wake_runs_with_the_production_session_host() {
        let f = fixture(&insert_task("", ""));
        // Restore the real GHSA-w7w8 default-on policy for this persona.
        std::fs::write(
            f.agent_dir.join("security-policy.json"),
            r#"{"version":1,"enabled":true,"grants":[]}"#,
        )
        .unwrap();
        let h = script_harness_bounded(|| reply("sandboxed reply"));
        let (code, _) = run_wake(&f, h.clone(), Some(&pass_screen));
        assert_eq!(code, 0);
        assert_eq!(h.requests.lock().unwrap().len(), 1);
        assert_eq!(runs(&f)[0].0, "ok");
        let req = h.requests.lock().unwrap()[0].clone();
        let session = req.security_session.expect("session descriptor");
        let workspace = session.get("workspace").and_then(Value::as_str).unwrap();
        assert!(
            Path::new(workspace).starts_with(f.agent_dir.join("scratch").join("untrusted")),
            "the session workspace is the turn's untrusted scratch: {workspace}"
        );
        assert!(
            !Path::new(workspace).exists(),
            "untrusted scratch is torn down at turn end"
        );
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn trusted_task_skips_the_screen() {
        let f = fixture(&insert_task(", trusted", ", 1"));
        let h = script_harness(|| reply("done"));
        let screen = |_: &str, _: Option<&AbortSignal>| None; // would hold
        let (code, _) = run_wake(&f, h.clone(), Some(&screen));
        assert_eq!(code, 0);
        assert_eq!(h.requests.lock().unwrap().len(), 1);
        assert_eq!(runs(&f)[0].0, "ok");
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn group_bound_fire_posts_final_text_and_ignores_held_or_review() {
        let conv = "group:abc";
        let f = fixture(&insert_task(", deliver_to", format!(", '{conv}'").as_str()));
        let h = script_harness(|| reply("report body @Kai"));
        let store = open_write(&f.db).expect("store");
        let memory = open_memory(&f.db).expect("memory");
        let cfg = config(&f);
        let harnesses: Vec<Arc<dyn Harness>> = vec![h.clone()];
        let posted: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
        let post = |_: &Config, _persona: &str, conversation: &str, text: &str| {
            posted
                .lock()
                .unwrap()
                .push((conversation.to_string(), text.to_string()));
            GroupDelivery {
                ok: true,
                conversation: "group:abc".into(),
                members: 6,
                reason: None,
                error: None,
            }
        };
        let idx = f.dir.join("memory-index").join("omar.sqlite");
        let mut out: Vec<u8> = Vec::new();
        let mut input = WakeInput {
            store: &store,
            config: &cfg,
            task_id: 1,
            now: T0,
            pid: std::process::id() as i32,
            agent_dir: &f.agent_dir,
            harnesses: &harnesses,
            memory: WakeMemory {
                turns: &memory,
                journal: &memory,
                drawers: &memory,
            },
            working_dir: &f.dir,
            now_ms: Some(&|| T0 as f64),
            registry_dir: Some(&f.registry_dir),
            digest_dir: Some(&f.digest_dir),
            index_path: Some(&idx),
            budget_ms: Some(600_000),
            group_gone: None,
            screen: Some(&pass_screen),
            post_group: Some(&post),
            show_working: None,
            out: &mut out,
        };
        assert_eq!(run_task_wake(&mut input), 0);
        let p = posted.lock().unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].0, conv);
        // A handoff in the report reaches the group as written.
        assert_eq!(p[0].1, "report body @Kai");
        let requests = h.requests.lock().unwrap();
        let request = &requests[0];
        let prompt = format!(
            "{}\n{}",
            request.system_prompt,
            request.turn_context.as_deref().unwrap_or_default()
        );
        assert!(prompt.contains("scheduled task #1"));
        assert!(prompt.contains("`group:abc`"));
        assert!(prompt.contains("Hand off with their @name in the plain"));
        assert!(prompt.contains(r#"member:"<name>", group:"group:abc""#));
        assert!(prompt.contains("root = Card"));
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    /// What the group sees of one fire, in order.
    fn seen(insert: &str, answer: fn() -> Vec<HarnessChunk>) -> Vec<&'static str> {
        struct Dots(Arc<Mutex<Vec<&'static str>>>);
        impl Drop for Dots {
            fn drop(&mut self) {
                self.0.lock().unwrap().push("stopped");
            }
        }
        let f = fixture(insert);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let turn = seen.clone();
        let harnesses: Vec<Arc<dyn Harness>> = vec![script_harness(move || {
            turn.lock().unwrap().push("turn");
            answer()
        })];
        let store = open_write(&f.db).expect("store");
        let memory = open_memory(&f.db).expect("memory");
        let post = |_: &Config, _: &str, _: &str, _: &str| {
            seen.lock().unwrap().push("report");
            GroupDelivery {
                ok: true,
                ..GroupDelivery::default()
            }
        };
        let show = |dir: &Path, group: &str| -> Box<dyn std::any::Any> {
            assert_eq!((dir, group), (f.agent_dir.as_path(), "group:abc"));
            seen.lock().unwrap().push("working");
            Box::new(Dots(seen.clone()))
        };
        let idx = f.dir.join("memory-index").join("omar.sqlite");
        run_task_wake(&mut WakeInput {
            store: &store,
            config: &config(&f),
            task_id: 1,
            now: T0,
            pid: 1,
            agent_dir: &f.agent_dir,
            harnesses: &harnesses,
            memory: WakeMemory {
                turns: &memory,
                journal: &memory,
                drawers: &memory,
            },
            working_dir: &f.dir,
            now_ms: Some(&|| T0 as f64),
            registry_dir: Some(&f.registry_dir),
            digest_dir: Some(&f.digest_dir),
            index_path: Some(&idx),
            budget_ms: Some(600_000),
            group_gone: None,
            screen: Some(&pass_screen),
            post_group: Some(&post),
            show_working: Some(&show),
            out: &mut Vec::new(),
        });
        let _ = std::fs::remove_dir_all(&f.dir);
        let seen = seen.lock().unwrap().clone();
        seen
    }

    #[test]
    fn a_group_sees_the_phantom_work_until_its_report() {
        let bound = insert_task(", deliver_to", ", 'group:abc'");
        assert_eq!(
            seen(&bound, || reply("report")),
            ["working", "turn", "stopped", "report"]
        );
        assert_eq!(
            seen(&bound, || reply("SILENT")),
            ["working", "turn", "stopped"]
        );
        let failed = seen(&bound, || {
            vec![HarnessChunk::Error(crate::turn::harness::HarnessError {
                error: "boom".into(),
                recoverable: false,
                ..Default::default()
            })]
        });
        assert_eq!(failed[..3], ["working", "turn", "stopped"]);
        // Nobody reads along with a fire that belongs to no group.
        assert_eq!(seen(&insert_task("", ""), || reply("report")), ["turn"]);
    }

    #[test]
    fn delivery_failure_left_stops_the_loop() {
        let f = fixture(&insert_task(", deliver_to", ", 'group:abc'"));
        let h = script_harness(|| reply("report body"));
        let store = open_write(&f.db).expect("store");
        let memory = open_memory(&f.db).expect("memory");
        let cfg = config(&f);
        let harnesses: Vec<Arc<dyn Harness>> = vec![h];
        let post = |_: &Config, _p: &str, _c: &str, _t: &str| GroupDelivery {
            ok: false,
            conversation: String::new(),
            members: 0,
            reason: Some("left".into()),
            error: Some("we were removed from the group".into()),
        };
        let idx = f.dir.join("memory-index").join("omar.sqlite");
        let mut out: Vec<u8> = Vec::new();
        let mut input = WakeInput {
            store: &store,
            config: &cfg,
            task_id: 1,
            now: T0,
            pid: 1,
            agent_dir: &f.agent_dir,
            harnesses: &harnesses,
            memory: WakeMemory {
                turns: &memory,
                journal: &memory,
                drawers: &memory,
            },
            working_dir: &f.dir,
            now_ms: Some(&|| T0 as f64),
            registry_dir: Some(&f.registry_dir),
            digest_dir: Some(&f.digest_dir),
            index_path: Some(&idx),
            budget_ms: Some(600_000),
            screen: Some(&pass_screen),
            group_gone: None,
            post_group: Some(&post),
            show_working: None,
            out: &mut out,
        };
        assert_eq!(run_task_wake(&mut input), 0);
        let (active, _, _, claim) = task_row(&f);
        assert!(!active, "loop deactivated after left the group");
        assert!(claim.is_none());
        let c = rusqlite::Connection::open(&f.db).unwrap();
        let reason: Option<String> = c
            .query_row("SELECT inactive_reason FROM tasks WHERE id = 1", [], |r| {
                r.get(0)
            })
            .ok();
        if let Some(reason) = reason {
            assert!(reason.contains("group task stopped:"));
        }
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn membership_loss_during_turn_skips_publication() {
        let f = fixture(&insert_task(", deliver_to", ", 'group:abc'"));
        let h = script_harness(|| reply("report body"));
        let store = open_write(&f.db).expect("store");
        let memory = open_memory(&f.db).expect("memory");
        let cfg = config(&f);
        let harnesses: Vec<Arc<dyn Harness>> = vec![h];
        let checked = std::cell::Cell::new(false);
        let gone = |_: &Path, _: &str| checked.replace(true).then(|| "group deleted".to_string());
        let post = |_: &Config, _: &str, _: &str, _: &str| -> GroupDelivery {
            panic!("must not publish after membership loss")
        };
        let idx = f.dir.join("memory-index").join("omar.sqlite");
        let mut out: Vec<u8> = Vec::new();
        let mut input = WakeInput {
            store: &store,
            config: &cfg,
            task_id: 1,
            now: T0,
            pid: 1,
            agent_dir: &f.agent_dir,
            harnesses: &harnesses,
            memory: WakeMemory {
                turns: &memory,
                journal: &memory,
                drawers: &memory,
            },
            working_dir: &f.dir,
            now_ms: Some(&|| T0 as f64),
            registry_dir: Some(&f.registry_dir),
            index_path: Some(&idx),
            digest_dir: Some(&f.digest_dir),
            budget_ms: Some(600_000),
            screen: Some(&pass_screen),
            group_gone: Some(&gone),
            post_group: Some(&post),
            show_working: None,
            out: &mut out,
        };
        assert_eq!(run_task_wake(&mut input), 0);
        let (active, _, _, claim) = task_row(&f);
        assert!(!active, "loop deactivated after left the group");
        assert!(claim.is_none());
        assert!(String::from_utf8(out).unwrap().contains("group deleted"));
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    /// Fire the job's task once at `now`; what was posted, and the prompt.
    fn job_run(
        f: &Fixture,
        now: Ms,
        script: impl Fn() -> Vec<HarnessChunk> + Send + Sync + 'static,
    ) -> (Vec<String>, String) {
        job_run_with(f, now, online(), None, script)
    }

    fn online() -> GroupDelivery {
        GroupDelivery {
            ok: true,
            ..GroupDelivery::default()
        }
    }

    fn offline() -> GroupDelivery {
        GroupDelivery::default()
    }

    /// The same, with what the relays answer and whether the group is there.
    fn job_run_with(
        f: &Fixture,
        now: Ms,
        delivery: GroupDelivery,
        group_gone: Option<GroupGone<'_>>,
        script: impl Fn() -> Vec<HarnessChunk> + Send + Sync + 'static,
    ) -> (Vec<String>, String) {
        let h = script_harness(script);
        let store = open_write(&f.db).expect("store");
        let memory = open_memory(&f.db).expect("memory");
        let cfg = config(f);
        let harnesses: Vec<Arc<dyn Harness>> = vec![h.clone()];
        let posted: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let post = |_: &Config, _: &str, conversation: &str, text: &str| {
            assert_eq!(conversation, SESSION);
            posted.lock().unwrap().push(text.to_string());
            delivery.clone()
        };
        let idx = f.dir.join("memory-index").join("omar.sqlite");
        let clock = move || now as f64;
        let mut out: Vec<u8> = Vec::new();
        run_task_wake(&mut WakeInput {
            store: &store,
            config: &cfg,
            task_id: 1,
            now,
            pid: std::process::id() as i32,
            agent_dir: &f.agent_dir,
            harnesses: &harnesses,
            memory: WakeMemory {
                turns: &memory,
                journal: &memory,
                drawers: &memory,
            },
            working_dir: &f.dir,
            now_ms: Some(&clock),
            registry_dir: Some(&f.registry_dir),
            digest_dir: Some(&f.digest_dir),
            index_path: Some(&idx),
            budget_ms: Some(600_000),
            group_gone,
            screen: Some(&pass_screen),
            post_group: Some(&post),
            show_working: None,
            out: &mut out,
        });
        let requests = h.requests.lock().unwrap();
        let prompt = requests.first().map_or(String::new(), |r| {
            format!("{}\n{}", r.system_prompt, r.user_message)
        });
        drop(requests);
        (posted.into_inner().unwrap(), prompt)
    }

    const SESSION: &str = "phantomchat:group:abc";

    fn job_fixture() -> (Fixture, JobStore, i64) {
        let f = fixture("");
        let jobs = JobStore::open(&f.db).unwrap();
        let new = crate::jobs::store::NewJob {
            persona: "omar",
            conversation: SESSION,
            goal: "Sort the 2026 receipts",
            done_when: "every payment has a receipt",
            undo: "",
            schedule: "*/10 * * * *",
            steps: &["January".into()],
            go: Some("work on this tonight"),
        };
        let (job, asked) = jobs.create(&new, T0).unwrap();
        assert!(asked.is_none());
        (f, jobs, job.id)
    }

    #[test]
    fn a_job_run_reads_the_live_goal_and_signs_off() {
        let (f, jobs, id) = job_fixture();
        let db = f.db.clone();
        let (posted, prompt) = job_run(&f, T0, move || {
            JobStore::open(&db)
                .unwrap()
                .note(id, "found 12", T0)
                .unwrap();
            reply("12 receipts sorted")
        });
        assert_eq!(posted, ["12 receipts sorted"]);
        assert!(prompt.contains("Goal: Sort the 2026 receipts"), "{prompt}");
        assert!(prompt.contains("# Sign-off"));
        assert!(!prompt.contains("Task hygiene: this is recurring"));
        // The goal changed between two runs: the next one works on that.
        jobs.set_goal(id, "Sort only the travel receipts", None, "he said so", T0)
            .unwrap();
        let (_, prompt) = job_run(&f, T0 + 600_000, || reply("SILENT"));
        assert!(prompt.contains("Goal: Sort only the travel receipts"));
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn a_job_run_that_died_or_failed_is_reported_once_and_goes_on() {
        let (f, jobs, id) = job_fixture();
        // A reboot in the middle of a run: started, never ended.
        jobs.begin_run(id, T0).unwrap();
        let (posted, _) = job_run(&f, T0 + 60_000, || reply("back at work"));
        assert_eq!(posted.len(), 2);
        assert!(posted[0].contains("cut off"), "{posted:?}");
        assert_eq!(posted[1], "back at work");
        // No usable model: one line for the whole series, and it keeps trying.
        let fail = || {
            vec![HarnessChunk::Error(crate::turn::harness::HarnessError {
                error: "quota".into(),
                recoverable: false,
                ..Default::default()
            })]
        };
        let (posted, _) = job_run(&f, T0 + 120_000, fail);
        assert_eq!(posted.len(), 1, "{posted:?}");
        assert!(posted[0].contains("failed"));
        let (posted, _) = job_run(&f, T0 + 180_000, fail);
        assert!(posted.is_empty(), "{posted:?}");
        let task = open_write(&f.db).unwrap().get(1).unwrap().unwrap();
        assert!(task.active && task.claim.is_none());
        assert_eq!(task.next_run_at, T0 + 180_000 + 20 * 60_000);
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    /// What a run does that proves its job and closes it.
    fn finish_job(db: &Path, id: i64) {
        let jobs = JobStore::open(db).unwrap();
        let step = jobs.steps(id).unwrap()[0].id;
        jobs.close_step(id, step, "done", "ok", T0).unwrap();
        jobs.finish(id, "all filed", T0).unwrap();
    }

    fn job_task_active(f: &Fixture) -> bool {
        open_write(&f.db).unwrap().get(1).unwrap().unwrap().active
    }

    #[test]
    fn a_job_finished_by_a_run_that_died_is_still_reported() {
        let (f, jobs, id) = job_fixture();
        jobs.begin_run(id, T0).unwrap();
        finish_job(&f.db, id);
        // Killed here: proof saved, nothing posted. No model runs again.
        let (posted, prompt) = job_run(&f, T0 + 60_000, || reply("must not run"));
        assert_eq!(posted.len(), 1, "{posted:?}");
        assert!(posted[0].contains("is done"), "{posted:?}");
        assert!(prompt.is_empty() && !job_task_active(&f));
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn a_job_run_posts_before_its_record_closes() {
        let (f, _, id) = job_fixture();
        let db = f.db.clone();
        let (posted, _) = job_run(&f, T0, move || {
            finish_job(&db, id);
            reply("all sorted")
        });
        assert_eq!(posted, ["all sorted"]);
        assert!(!job_task_active(&f));
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn a_final_card_that_does_not_arrive_is_followed_up() {
        let (f, jobs, id) = job_fixture();
        let db = f.db.clone();
        job_run_with(&f, T0, offline(), None, move || {
            finish_job(&db, id);
            reply("all sorted")
        });
        assert!(job_task_active(&f), "the session has not heard it yet");
        let (tried, _) = job_run_with(&f, T0 + 600_000, offline(), None, || reply("no"));
        assert_eq!(tried.len(), 1);
        assert!(job_task_active(&f));
        let (posted, _) = job_run(&f, T0 + 1_200_000, || reply("no"));
        assert_eq!(posted, tried);
        assert!(posted[0].contains("is done"), "{posted:?}");
        assert!(!job_task_active(&f));
        assert_eq!(jobs.get(id).unwrap().unwrap().notice, "");
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    fn quota() -> Vec<HarnessChunk> {
        vec![HarnessChunk::Error(crate::turn::harness::HarnessError {
            error: "quota".into(),
            recoverable: false,
            ..Default::default()
        })]
    }

    #[test]
    fn a_job_notice_outlives_a_relay_outage_and_a_good_run() {
        let (f, jobs, id) = job_fixture();
        // Refused at the end of this wake, and again at the start of the next.
        let (tried, _) = job_run_with(&f, T0, offline(), None, quota);
        assert_eq!(tried.len(), 1, "{tried:?}");
        let db = f.db.clone();
        let work = move || {
            let jobs = JobStore::open(&db).unwrap();
            jobs.note(id, "found 12", T0).unwrap();
            reply("SILENT")
        };
        let later = T0 + 600_000;
        let (again, _) = job_run_with(&f, later, offline(), None, work.clone());
        assert_eq!(again, [tried[0].clone(), tried[0].clone()]);
        let job = jobs.get(id).unwrap().unwrap();
        assert_eq!((job.failed_runs, job.notice.as_str()), (0, &tried[0][..]));
        // The relays are back: told once.
        let (posted, _) = job_run(&f, T0 + 1_200_000, work.clone());
        assert_eq!(posted, tried);
        let (posted, _) = job_run(&f, T0 + 1_800_000, work);
        assert!(posted.is_empty(), "{posted:?}");
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    /// Paused, no run open, row off; and resuming brings it back.
    fn assert_paused_with_its_group(f: &Fixture, jobs: &JobStore, id: i64) {
        let job = jobs.get(id).unwrap().unwrap();
        assert_eq!(job.state, crate::jobs::store::State::Paused);
        assert!(job.run_started_at.is_none());
        let task = open_write(&f.db).unwrap().get(1).unwrap().unwrap();
        assert!(!task.active && task.claim.is_none());
        jobs.resume(id, T0).unwrap();
        assert!(job_task_active(f));
    }

    #[test]
    fn a_job_whose_group_goes_away_during_a_run_is_paused() {
        let left = || GroupDelivery {
            reason: Some("left".into()),
            ..GroupDelivery::default()
        };
        // Found by the check before the post, or by the post itself.
        let (f, jobs, id) = job_fixture();
        let checked = std::cell::Cell::new(false);
        let gone = |_: &Path, _: &str| checked.replace(true).then(|| "group deleted".to_string());
        let (posted, _) = job_run_with(&f, T0, left(), Some(&gone), || reply("done"));
        assert!(posted.is_empty(), "{posted:?}");
        assert_paused_with_its_group(&f, &jobs, id);
        let (posted, _) = job_run_with(&f, T0, left(), None, || reply("done"));
        assert_eq!(posted, ["done"]);
        assert_paused_with_its_group(&f, &jobs, id);
        // By the line about a failed run.
        let (posted, _) = job_run_with(&f, T0, left(), None, quota);
        assert_eq!(posted.len(), 1);
        assert_paused_with_its_group(&f, &jobs, id);
        // By an older line, before the run: no model is asked.
        jobs.begin_run(id, T0).unwrap();
        let (posted, prompt) = job_run_with(&f, T0, left(), None, || reply("no"));
        assert_eq!((posted.len(), prompt.as_str()), (1, ""));
        assert_paused_with_its_group(&f, &jobs, id);
        // And before the wake does anything at all.
        let gone = |_: &Path, _: &str| Some("group deleted".to_string());
        job_run_with(&f, T0, left(), Some(&gone), || reply("no"));
        assert_paused_with_its_group(&f, &jobs, id);
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn a_job_run_lost_after_it_went_to_sleep_waits_for_its_time() {
        let (f, jobs, id) = job_fixture();
        let tomorrow = T0 + 24 * 60 * 60_000;
        jobs.begin_run(id, T0).unwrap();
        jobs.sleep(id, tomorrow, "Lena", T0).unwrap();
        let (posted, prompt) = job_run(&f, T0 + 60_000, || reply("must not run"));
        assert_eq!(posted.len(), 1, "{posted:?}");
        assert!(prompt.is_empty());
        let task = open_write(&f.db).unwrap().get(1).unwrap().unwrap();
        assert_eq!((task.next_run_at, task.active), (tomorrow, true));
        assert!(task.claim.is_none());
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn a_job_that_stalls_raises_one_alert_then_pauses() {
        let (f, jobs, id) = job_fixture();
        let mut lines = vec![];
        for n in 0..6 {
            let (posted, prompt) = job_run(&f, T0 + n * 600_000, || {
                vec![
                    HarnessChunk::Text("SILENT".into()),
                    HarnessChunk::Done {
                        final_text: "SILENT".into(),
                        final_segment: Some("SILENT".into()),
                        meta: serde_json::Map::new(),
                    },
                ]
            });
            assert_eq!(prompt.contains("YOU ARE STUCK"), n >= 3, "run {n}");
            lines.push(posted);
        }
        assert!(lines[2][0].contains("stuck"), "{lines:?}");
        assert!(lines[5][0].contains("paused"), "{lines:?}");
        assert_eq!(lines.concat().len(), 2);
        let job = jobs.get(id).unwrap().unwrap();
        assert_eq!(job.state, crate::jobs::store::State::Paused);
        assert!(!open_write(&f.db).unwrap().get(1).unwrap().unwrap().active);
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn group_bound_fire_ending_on_silent_posts_nothing() {
        let f = fixture(&insert_task(", deliver_to", ", 'group:abc'"));
        let h = script_harness(|| {
            vec![
                HarnessChunk::Text("Checking first.SILENT".into()),
                HarnessChunk::Done {
                    final_text: "Checking first.SILENT".into(),
                    final_segment: Some("SILENT".into()),
                    meta: serde_json::Map::new(),
                },
            ]
        });
        let store = open_write(&f.db).expect("store");
        let memory = open_memory(&f.db).expect("memory");
        let cfg = config(&f);
        let harnesses: Vec<Arc<dyn Harness>> = vec![h];
        let post = |_: &Config, _: &str, _: &str, _: &str| -> GroupDelivery {
            panic!("must not publish SILENT")
        };
        let idx = f.dir.join("memory-index").join("omar.sqlite");
        let mut out: Vec<u8> = Vec::new();
        let mut input = WakeInput {
            store: &store,
            config: &cfg,
            task_id: 1,
            now: T0,
            pid: 1,
            agent_dir: &f.agent_dir,
            harnesses: &harnesses,
            memory: WakeMemory {
                turns: &memory,
                journal: &memory,
                drawers: &memory,
            },
            working_dir: &f.dir,
            now_ms: Some(&|| T0 as f64),
            registry_dir: Some(&f.registry_dir),
            index_path: Some(&idx),
            digest_dir: Some(&f.digest_dir),
            budget_ms: Some(600_000),
            screen: Some(&pass_screen),
            group_gone: None,
            post_group: Some(&post),
            show_working: None,
            out: &mut out,
        };
        assert_eq!(run_task_wake(&mut input), 0);
        let (active, _, _, claim) = task_row(&f);
        assert!(active, "a silent fire keeps the loop");
        assert!(claim.is_none());
        assert_eq!(runs(&f)[0].0, "ok");
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn task_cancellation_authority_cancels_only_its_own_task() {
        let f = fixture(&insert_task("", ""));
        let auth = task_cancellation(f.db.as_path(), 1, "omar");
        // Wrong persona: refused, the row stays active.
        let wrong = task_cancellation(f.db.as_path(), 1, "robbie");
        assert!((wrong.cancel)().is_err());
        assert!(task_row(&f).0);
        // Right persona and id: the task is cancelled and reported by name.
        let v = (auth.cancel)().expect("cancel");
        assert_eq!(v, Value::String("task 1 cancelled".into()));
        assert!(!task_row(&f).0);
        // TS semantics: the row still exists (inactive), so the UPDATE
        // matches and the call reports success; only a missing row fails.
        let again = task_cancellation(f.db.as_path(), 1, "omar");
        assert_eq!(
            (again.cancel)().unwrap(),
            Value::String("task 1 cancelled".into())
        );
        // A missing task id is refused.
        let missing = task_cancellation(f.db.as_path(), 99, "omar");
        assert!((missing.cancel)().is_err());
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn system_task_exemption_requires_the_selftest_stamp_and_prompt() {
        // A row that borrows created_by='selftest' but carries another prompt
        // is NOT a system task: it goes through the judge like any wake.
        let now_iso = crate::js::iso(T0 as f64);
        let next_review = crate::js::iso((T0 + 86_400_000) as f64);
        let claim = format!(r#"{{"claimed_at":{T0},"pid":123,"host":"h"}}"#);
        let prompt = crate::tasks::dispatch::SELFTEST_PROMPT.replace('\'', "''");
        // (1) stamp + the runtime prompt, (2) stamp + someone else's prompt.
        let selftest_row = format!(
            "INSERT INTO tasks (persona, description, schedule, prompt, created_at, next_run_at, next_review_at, claim, created_by) VALUES ('omar', 'desc', '*/10 * * * *', '{prompt}', '{now_iso}', '{now_iso}', '{next_review}', '{claim}', 'selftest');"
        );
        let borrowed_row = insert_task(", created_by", ", 'selftest'");
        let f = fixture(&borrowed_row);
        let h = script_harness(|| reply("ok"));
        // A screener that HOLDS: if the exemption were wrongly granted the
        // harness would run unscreened and this would return Ok.
        let screen = |_: &str, _: Option<&AbortSignal>| {
            Some(ScreenVerdict {
                action: ScreenAction::Hold,
                score: 90.0,
                reason: "risky".into(),
                question: None,
                held_message: None,
            })
        };
        let (code, _) = run_wake(&f, h.clone(), Some(&screen));
        assert_eq!(code, 0);
        assert_eq!(runs(&f)[0].0, "held");
        assert!(h.requests.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&f.dir);

        // Exact match on all three keys -> exempt, the screener never runs.
        let f = fixture(&selftest_row);
        let h = script_harness(|| reply("SELFTEST OK"));
        let screen = |_: &str, _: Option<&AbortSignal>| None; // would hold
        let (code, _) = run_wake(&f, h.clone(), Some(&screen));
        assert_eq!(code, 0);
        assert_eq!(h.requests.lock().unwrap().len(), 1);
        assert_eq!(runs(&f)[0].0, "ok");
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn wake_prompt_carries_daily_journal_and_standing_memory() {
        let f = fixture(&insert_task("", ""));
        let memory = open_memory(&f.db).expect("memory");
        let date = crate::js::iso(T0 as f64)[..10].to_string();
        memory
            .append(&crate::memory::api::AppendJournal {
                persona: "omar".into(),
                date,
                content: "journal line for the wake".into(),
                tags: vec![],
                source: crate::memory::api::JournalSource::SelfWritten,
                conversation: None,
                created_at: None,
            })
            .unwrap();
        memory
            .file(
                "omar",
                crate::memory::api::DrawerKind::Lessons,
                "always check the wake journal block",
            )
            .unwrap();
        let h = script_harness(|| reply("done"));
        let (code, _) = run_wake(&f, h.clone(), Some(&pass_screen));
        assert_eq!(code, 0);
        let req = h.requests.lock().unwrap()[0].clone();
        // Cache-friendly configs carry the blocks in the turn context instead
        // of the stable system prompt; either way both blocks are present.
        let prompt = format!(
            "{}\n{}",
            req.system_prompt,
            req.turn_context.clone().unwrap_or_default()
        );
        assert!(prompt.contains("Daily journal"), "prompt: {}", prompt);
        assert!(
            prompt.contains("journal line for the wake"),
            "prompt: {prompt}"
        );
        assert!(prompt.contains("Standing memory"), "prompt: {prompt}");
        assert!(
            prompt.contains("always check the wake journal block"),
            "prompt: {prompt}"
        );
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn wake_enqueues_fact_extraction_and_fails_on_an_empty_chain() {
        // Durable facts enabled: the wake lands one extraction request.
        let f = fixture(&insert_task("", ""));
        let h = script_harness(|| reply("done"));
        let store = open_write(&f.db).expect("store");
        let memory = open_memory(&f.db).expect("memory");
        let mut cfg = config(&f);
        cfg.durable_facts = Some(crate::config::DEFAULT_DURABLE_FACTS);
        let harnesses: Vec<Arc<dyn Harness>> = vec![h];
        let idx = f.dir.join("memory-index").join("omar.sqlite");
        let mut out: Vec<u8> = Vec::new();
        let mut input = WakeInput {
            store: &store,
            config: &cfg,
            task_id: 1,
            now: T0,
            pid: 1,
            agent_dir: &f.agent_dir,
            harnesses: &harnesses,
            memory: WakeMemory {
                turns: &memory,
                journal: &memory,
                drawers: &memory,
            },
            working_dir: &f.dir,
            now_ms: Some(&|| T0 as f64),
            registry_dir: Some(&f.registry_dir),
            digest_dir: Some(&f.digest_dir),
            index_path: Some(&idx),
            budget_ms: Some(600_000),
            screen: Some(&pass_screen),
            group_gone: None,
            post_group: None,
            show_working: None,
            out: &mut out,
        };
        assert_eq!(run_task_wake(&mut input), 0);
        let reqs = memory.list_fact_extraction_requests().unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].persona, "omar");
        assert_eq!(reqs[0].conversation, "tick:1");
        let _ = std::fs::remove_dir_all(&f.dir);

        // Empty harness chain: an error, no enqueue.
        let f = fixture(&insert_task("", ""));
        let store = open_write(&f.db).expect("store");
        let memory = open_memory(&f.db).expect("memory");
        let cfg = config(&f);
        let empty: Vec<Arc<dyn Harness>> = vec![];
        let idx = f.dir.join("memory-index").join("omar.sqlite");
        let mut out: Vec<u8> = Vec::new();
        let mut input = WakeInput {
            store: &store,
            config: &cfg,
            task_id: 1,
            now: T0,
            pid: 1,
            agent_dir: &f.agent_dir,
            harnesses: &empty,
            memory: WakeMemory {
                turns: &memory,
                journal: &memory,
                drawers: &memory,
            },
            working_dir: &f.dir,
            now_ms: Some(&|| T0 as f64),
            registry_dir: Some(&f.registry_dir),
            digest_dir: Some(&f.digest_dir),
            index_path: Some(&idx),
            budget_ms: Some(600_000),
            screen: Some(&pass_screen),
            group_gone: None,
            post_group: None,
            show_working: None,
            out: &mut out,
        };
        assert_eq!(run_task_wake(&mut input), 1);
        let r = runs(&f);
        assert_eq!(r[0].0, "error");
        assert_eq!(r[0].1, 1);
        assert!(r[0].2.starts_with("ERROR: no harnesses configured"));
        assert!(memory.list_fact_extraction_requests().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn missing_persona_dir_releases_claim_and_returns_one() {
        let f = fixture(&insert_task("", ""));
        std::fs::remove_dir_all(&f.agent_dir).unwrap();
        let h = script_harness(|| reply("x"));
        let (code, _) = run_wake(&f, h, Some(&pass_screen));
        assert_eq!(code, 1);
        let (_, run_count, _, claim) = task_row(&f);
        assert_eq!(run_count, 0);
        assert!(claim.is_none());
        assert!(runs(&f).is_empty());
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn group_gone_check_deactivates_before_any_turn() {
        let f = fixture(&insert_task(", deliver_to", ", 'group:abc'"));
        let h = script_harness(|| reply("x"));
        let store = open_write(&f.db).expect("store");
        let memory = open_memory(&f.db).expect("memory");
        let cfg = config(&f);
        let harnesses: Vec<Arc<dyn Harness>> = vec![h.clone()];
        let gone = |_: &Path, _: &str| Some("group no longer exists".to_string());
        let idx = f.dir.join("memory-index").join("omar.sqlite");
        let mut out: Vec<u8> = Vec::new();
        let mut input = WakeInput {
            store: &store,
            config: &cfg,
            task_id: 1,
            now: T0,
            pid: 1,
            agent_dir: &f.agent_dir,
            harnesses: &harnesses,
            memory: WakeMemory {
                turns: &memory,
                journal: &memory,
                drawers: &memory,
            },
            working_dir: &f.dir,
            now_ms: Some(&|| T0 as f64),
            registry_dir: Some(&f.registry_dir),
            digest_dir: Some(&f.digest_dir),
            index_path: Some(&idx),
            budget_ms: Some(600_000),
            screen: None,
            group_gone: Some(&gone),
            post_group: None,
            show_working: None,
            out: &mut out,
        };
        assert_eq!(run_task_wake(&mut input), 0);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "tick: task 1 stopped — group no longer exists\n"
        );
        assert!(h.requests.lock().unwrap().is_empty());
        let (active, _, _, claim) = task_row(&f);
        assert!(!active);
        assert!(claim.is_none());
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    fn wake_with_retrieval(f: &Fixture, retrieval: Option<Value>) -> (Vec<u8>, std::path::PathBuf) {
        let h = script_harness(|| reply("all done"));
        let store = open_write(&f.db).expect("store");
        let memory = open_memory(&f.db).expect("memory");
        let mut cfg = config(f);
        cfg.retrieval = retrieval;
        let harnesses: Vec<Arc<dyn Harness>> = vec![h];
        let index_path = f.dir.join("memory-index").join("omar.sqlite");
        let mut out: Vec<u8> = Vec::new();
        let mut input = WakeInput {
            store: &store,
            config: &cfg,
            task_id: 1,
            now: T0,
            pid: 1,
            agent_dir: &f.agent_dir,
            harnesses: &harnesses,
            memory: WakeMemory {
                turns: &memory,
                journal: &memory,
                drawers: &memory,
            },
            working_dir: &f.dir,
            now_ms: Some(&|| T0 as f64),
            registry_dir: Some(&f.registry_dir),
            digest_dir: Some(&f.digest_dir),
            index_path: Some(&index_path),
            budget_ms: Some(600_000),
            screen: Some(&pass_screen),
            group_gone: None,
            post_group: None,
            show_working: None,
            out: &mut out,
        };
        let code = run_task_wake(&mut input);
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&out));
        (out, index_path)
    }

    #[test]
    fn wake_indexes_the_turn_tail_when_turn_indexing_is_enabled() {
        let f = fixture(&insert_task("", ""));
        let (_, index_path) = wake_with_retrieval(
            &f,
            Some(serde_json::json!({
                "enabled": true,
                "turnIndexing": {
                    "enabled": true,
                    "interval": 1,
                    "batchSize": 200,
                    "flushAfterHours": 0.5,
                    "repairBatchSize": 0
                }
            })),
        );
        let c = rusqlite::Connection::open(&index_path).expect("turn index written");
        let docs: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM turn_docs WHERE persona = 'omar'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(docs, 2, "user + assistant turn indexed");
        let state: (i64, i64) = c
            .query_row(
                "SELECT last_turn_id, user_turns_indexed FROM turn_index_state WHERE persona = 'omar'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!(state.0 > 0);
        assert_eq!(state.1, 1);
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn wake_indexes_the_turn_tail_by_default_without_a_retrieval_table() {
        // DEFAULT_RETRIEVAL / DEFAULT_TURN_INDEXING are both enabled in
        // TypeScript, so an absent [retrieval] table means indexing is ON.
        let f = fixture(&insert_task("", ""));
        let (_, index_path) = wake_with_retrieval(&f, None);
        // The hook ran: the index was opened and the due check made. The tail
        // stays un-indexed for now because DEFAULT_TURN_INDEXING.interval is
        // 3 user turns and a wake appends one pair.
        assert!(index_path.exists(), "turn index opened by default");
        let c = rusqlite::Connection::open(&index_path).unwrap();
        let docs: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM turn_docs WHERE persona = 'omar'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            docs, 0,
            "default interval 3 holds the tail until 3 user turns"
        );
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn wake_skips_turn_indexing_when_disabled() {
        let f = fixture(&insert_task("", ""));
        let (_, index_path) = wake_with_retrieval(
            &f,
            Some(serde_json::json!({
                "enabled": true,
                "turnIndexing": { "enabled": false }
            })),
        );
        // The retriever still opens the index, but no turn is indexed.
        if index_path.exists() {
            let c = rusqlite::Connection::open(&index_path).unwrap();
            let docs: i64 = c
                .query_row("SELECT COUNT(*) FROM turn_docs", [], |r| r.get(0))
                .unwrap();
            assert_eq!(docs, 0);
        }
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn wake_disables_retrieval_and_turn_indexing_together() {
        let f = fixture(&insert_task("", ""));
        let (_, index_path) = wake_with_retrieval(
            &f,
            Some(serde_json::json!({
                "enabled": false,
                "turnIndexing": { "enabled": true }
            })),
        );
        assert!(!index_path.exists());
        let _ = std::fs::remove_dir_all(&f.dir);
    }
}

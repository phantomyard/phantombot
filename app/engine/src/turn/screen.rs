//! Threat-screen wiring for untrusted turns (`src/orchestrator/screen.ts`).
//!
//! `make_screener` builds the `screen` function `runTurn` calls on every
//! UNTRUSTED turn (trusted turns skip it — the authenticated principal is the
//! gate). It is the side-effecting orchestration around the pure judge in
//! `turn/threat_judge.rs`: a factory that closes over config and returns an
//! injectable per-turn function.
//!
//! Flow, all IN CODE so a model can never fake it:
//!
//!   1. BRIEFING — the judge runs as the FULL PERSONA, narrowed: the persona
//!      is loaded (identity + MEMORY) and the decisions/people/norms drawers
//!      are read verbatim (ranked rows first, markdown file fallback),
//!      packed to a shared 16 KB budget, then composed into the judge's
//!      system prompt via `build_system_prompt` + `JUDGE_NARROWING`.
//!   2. JUDGE — the optional decision-model judge (when `[jev]` is configured
//!      and the judge consumer enabled) decides first; the harness judge
//!      (`make_chain_judge`) is the fallback on any error. Whoever produces a
//!      score first decides, silently.
//!   3. score < threshold → `pass`; the turn proceeds silently.
//!   4. score >= threshold → HOLD (fail-closed): the untrusted turn does
//!      NOTHING; the held episode is written into each principal
//!      conversation (quarantined, embeddable false) BEFORE notifying, and
//!      the principal is notified. A hold from a screen NOBODY ANSWERED is
//!      notification-batched (issue #665, `hold_notify_window`).
//!
//! A screen where nobody answered HOLDS (issue #663); a judge that answered
//! without a verdict is an ordinary failed screening; a CALLER abort
//! (`signal.is_aborted()`) is `cancelled` — neither pass nor hold, and the
//! ledger is never touched.
//!
//! The defaults for `notify` and the memory store are injected by the caller
//! (`ScreenerDeps`): channels land in R5, so an unwired notify logs and fails
//! delivery (fail toward retrying the outage alert) rather than silently
//! claiming the principal was told.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::SystemTime;

use serde_json::{json, Value};

use crate::config::Config;
use crate::js;
use crate::log;
use crate::memory::api::{AppendTurn, DrawerKind, Role, TurnOrigin, TurnStore};
use crate::memory::drawer_ingest::drawer_path;
use crate::memory::drawer_sync::{drawer_section, DrawerBriefingSection};
use crate::memory::drawers::pack_drawer_sections;
use crate::memory::store;
use crate::persona::prompt::{build_system_prompt, ChannelContext, Runtime, TurnMemory};
use crate::persona::{self, PersonaFiles};

use super::decision_model_health::{
    record_decision_model_outcome, DecisionModelConsumerId, RecordDecisionModelOutcomeInput,
};
use super::decision_model_judge::{
    decision_model_judge_threat, DecisionModelJudgeOptions, DecisionModelJudgeResult,
    DecisionModelJudgeSettings, DECISION_MODEL_JUDGE_BRIEFING_CAP_BYTES,
};
use super::harness::{AbortSignal, Harness};
use super::hold_notify_window::{
    confirm_alert_delivered, note_alert_delivery_failed, note_screening_reachable,
    record_outage_hold, OutageHoldDecision,
};
use super::hold_relay::{collapse_ws, publish_hold_notice, slice_utf16};
use super::orchestrator::{ScreenAction, ScreenVerdict};
use super::threat_judge::{
    make_chain_judge, JudgeChainOptions, JudgeFailure, JudgeFailureKind, JudgeResult,
    ThreatVerdict, JUDGE_NARROWING, THREAT_THRESHOLD,
};

/// The threat judge's briefing drawers — and ONLY these. Decisions (prior
/// rulings), people (known senders), norms (what's routine in the principal's
/// world).
pub const BRIEFING_KINDS: [DrawerKind; 3] =
    [DrawerKind::Decisions, DrawerKind::People, DrawerKind::Norms];

/// Cap on the concatenated drawer text injected into the harness judge's
/// prompt (~16KB ≈ 4K tokens).
pub const DRAWERS_CAP_BYTES: usize = 16 * 1024;

/// Cap on the raw untrusted payload written into the principal's history.
pub const HELD_PAYLOAD_CAP: usize = 2000;

/// How much of a judge's error text reaches the hold reason.
const JUDGE_ERROR_CAP: usize = 200;

/// A held-episode write into one principal conversation: the quarantined raw
/// payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldEpisode {
    pub conversation: String,
    pub payload: String,
}

/// `JudgeResult & { latencyMs?: number }`.
pub type ScreenerJudge =
    dyn Fn(&str, Option<&str>, Option<&AbortSignal>) -> JudgeResult + Send + Sync;
/// The Jev judge call seam (tests inject a stub).
pub type ScreenerDecisionModelJudge =
    dyn Fn(&str, Option<&str>, Option<&AbortSignal>) -> DecisionModelJudgeResult + Send + Sync;

/// Legacy recall override: prior-rulings text passed to the judge as priors.
pub type RecallFn = dyn Fn(&str, Option<&AbortSignal>) -> String + Send + Sync;
/// The notify side-effect: returns 0 on success.
pub type NotifyFn = dyn Fn(&str) -> i32 + Send + Sync;
/// The held-episode grounding write. Errors are logged; the hold still stands.
pub type RecordHeldFn = dyn Fn(&HeldEpisode) -> Result<(), String> + Send + Sync;
/// The per-turn screen function (`make_screener`).
pub type ScreenFnBox<'a> = Box<dyn Fn(&str, Option<&AbortSignal>) -> Option<ScreenVerdict> + 'a>;

/// `ScreenerDeps` — the injectable seams (tests and the R5 channel layer).
#[derive(Default)]
pub struct ScreenerDeps {
    /// Legacy recall override. Production leaves this unset (the persona
    /// context replaces it).
    pub recall: Option<Box<RecallFn>>,
    /// Override the judge (tests).
    pub judge: Option<Box<ScreenerJudge>>,
    /// Override the notify side-effect. Returns 0 on success.
    pub notify: Option<Box<NotifyFn>>,
    /// Override the held-episode grounding write.
    pub record_held: Option<Box<RecordHeldFn>>,
    /// Override the Jev judge call (tests).
    pub decision_model_judge: Option<Box<ScreenerDecisionModelJudge>>,
    /// Injectable clock (ms since epoch).
    pub now_ms: Option<Box<dyn Fn() -> i64 + Send + Sync>>,
    /// Override the principal conversation list (tests).
    pub principal_conversations: Option<Box<dyn Fn() -> Vec<String> + Send + Sync>>,
}

/// The per-turn screener (`makeScreener`).
pub struct Screener<'a> {
    config: &'a Config,
    persona: String,
    conversation: String,
    harnesses: Vec<Arc<dyn Harness>>,
    memory: Option<Arc<dyn TurnStore>>,
    deps: ScreenerDeps,
    persona_files: OnceLock<Option<PersonaFiles>>,
}

/// Build the per-turn screen function for `persona` / `conversation`.
pub fn make_screener<'a>(
    config: &'a Config,
    persona: &str,
    conversation: &str,
    harnesses: Vec<Arc<dyn Harness>>,
    memory: Option<Arc<dyn TurnStore>>,
    deps: ScreenerDeps,
) -> ScreenFnBox<'a> {
    let screener = Screener {
        config,
        persona: persona.to_string(),
        conversation: conversation.to_string(),
        harnesses,
        memory,
        deps,
        persona_files: OnceLock::new(),
    };
    Box::new(move |content, signal| Some(screener.screen(content, signal)))
}

/// One line, bounded — a judge error is diagnostic text, not a message body.
fn brief_judge_error(error: &str) -> String {
    let flat = collapse_ws(error);
    if utf16_len(&flat) > JUDGE_ERROR_CAP {
        format!("{}…", slice_utf16(&flat, JUDGE_ERROR_CAP))
    } else {
        flat
    }
}

fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// A judge call's outcome, as logged: who answered, and with what.
fn judge_outcome(result: &JudgeResult) -> &'static str {
    match result {
        Ok(_) => "verdict",
        Err(f) if f.kind == Some(JudgeFailureKind::Unparseable) => "unparseable",
        Err(_) => "unavailable",
    }
}

/// `Math.max(holdThreshold, 1)` as the score of a hold nobody rated.
fn threshold_score(hold_threshold: f64) -> u32 {
    if hold_threshold > 1.0 {
        hold_threshold.ceil() as u32
    } else {
        1
    }
}

fn file_section(dir: &Path, kind: DrawerKind) -> Option<DrawerBriefingSection> {
    let raw = std::fs::read_to_string(dir.join(drawer_path(kind))).ok()?;
    let text = js::trim(&raw).to_string();
    if text.is_empty() {
        None
    } else {
        Some(DrawerBriefingSection {
            kind,
            text,
            from: "file",
        })
    }
}

impl<'a> Screener<'a> {
    fn now_ms(&self) -> i64 {
        match &self.deps.now_ms {
            Some(f) => f(),
            None => js::now_ms() as i64,
        }
    }

    fn persona_dir(&self) -> PathBuf {
        self.config.personas_dir.join(&self.persona)
    }

    /// Load + cache the persona ONCE per screener (lazy + best-effort: a
    /// missing/unreadable persona dir leaves `None`, and the judge falls back
    /// to the module `JUDGE_SYSTEM` classifier and still screens).
    fn load_persona_files(&self) -> Option<PersonaFiles> {
        self.persona_files
            .get_or_init(|| match persona::load(&self.persona_dir()) {
                Ok(files) => Some(files),
                Err(e) => {
                    log::warn(
                        &format!(
                            "screen: persona load failed, judging with fallback classifier: {e:?}"
                        ),
                        &[],
                    );
                    None
                }
            })
            .clone()
    }

    /// `readBriefingDrawers` / `readBriefingDrawersCapped`: ranked rows first,
    /// markdown file as the per-drawer fallback, packed into `cap_bytes` by
    /// `packDrawerSections`. Best-effort throughout.
    fn read_briefing_drawers_capped(&self, cap_bytes: i64, query: Option<&str>) -> Option<String> {
        let dir = self.persona_dir();
        let sections = self.collect_briefing_sections(&dir, query);
        if sections.is_empty() {
            return None;
        }
        pack_drawer_sections(&sections, cap_bytes, 2)
    }

    fn collect_briefing_sections(
        &self,
        dir: &Path,
        query: Option<&str>,
    ) -> Vec<(DrawerKind, String)> {
        let opened = match store::open(&self.config.memory_db_path) {
            Ok(s) => Some(s),
            Err(e) => {
                log::warn(
                    "screen: drawer rows unavailable, briefing from files",
                    &[("error", json!(e.to_string()))],
                );
                None
            }
        };
        let index_path = crate::memory::index_path(&self.persona);
        let now = SystemTime::now();
        let mut sections = Vec::new();
        for kind in BRIEFING_KINDS {
            let section = match &opened {
                Some(store) => drawer_section(
                    store,
                    dir,
                    &self.persona,
                    kind,
                    None,
                    now,
                    query,
                    &index_path,
                ),
                None => file_section(dir, kind),
            };
            if let Some(s) = section {
                sections.push((s.kind, s.text));
            }
        }
        sections
    }

    /// The production judge: the chain judge over the turn's harnesses, run as
    /// the narrowed persona (identity + MEMORY + the briefing drawers).
    fn harness_judge(
        &self,
        content: &str,
        priors: &str,
        signal: Option<&AbortSignal>,
    ) -> JudgeResult {
        let judge_cwd = self.persona_dir();
        let chain_judge = make_chain_judge(
            &self.harnesses,
            self.config.harness_idle_timeout_ms,
            self.config.harness_hard_timeout_ms,
            Some(&judge_cwd),
            None,
        );
        let Some(chain_judge) = chain_judge else {
            // No harness available to screen with (empty chain) — the judge
            // never answered (no `kind`), so the screener holds.
            return Err(JudgeFailure {
                error: "no harness in chain for screening".into(),
                kind: None,
            });
        };
        let system_prompt = self.load_persona_files().map(|files| {
            let untrusted_ctx = ChannelContext {
                channel: "screen".into(),
                conversation_id: self.conversation.clone(),
                sender_name: None,
                detail: None,
                timestamp_ms: js::now_ms(),
                trusted: false,
            };
            let drawers_text =
                self.read_briefing_drawers_capped(DRAWERS_CAP_BYTES as i64, Some(content));
            let mem = TurnMemory {
                retrieved_memory: drawers_text,
                ..Default::default()
            };
            let rt = Runtime {
                version: crate::version::VERSION,
                platform: crate::persona::prompt::current_platform(),
            };
            format!(
                "{}\n\n{}",
                build_system_prompt(&files, &untrusted_ctx, &mem, &rt),
                JUDGE_NARROWING
            )
        });
        chain_judge(
            content,
            &JudgeChainOptions {
                priors: (!priors.is_empty()).then_some(priors),
                system_prompt: system_prompt.as_deref(),
                signal,
            },
        )
    }

    fn judge_safely(
        &self,
        content: &str,
        priors: &str,
        signal: Option<&AbortSignal>,
    ) -> JudgeResult {
        let started = js::now_ms();
        let result = match &self.deps.judge {
            Some(judge) => judge(content, (!priors.is_empty()).then_some(priors), signal),
            None => self.harness_judge(content, priors, signal),
        };
        log::info(
            "screen: judge call",
            &[
                ("backend", json!("harness")),
                ("outcome", json!(judge_outcome(&result))),
                ("durationMs", json!((js::now_ms() - started) as i64)),
            ],
        );
        result
    }

    /// One Jev judge call. The briefing is the SAME ranked drawer text the
    /// harness judge carries, packed to the Jev budget.
    fn run_decision_model_judge(
        &self,
        text: &str,
        signal: Option<&AbortSignal>,
    ) -> DecisionModelJudgeResult {
        let drawers_text = self.read_briefing_drawers_capped(
            DECISION_MODEL_JUDGE_BRIEFING_CAP_BYTES as i64,
            Some(text),
        );
        if let Some(judge) = &self.deps.decision_model_judge {
            return judge(text, drawers_text.as_deref(), signal);
        }
        let jev = self
            .config
            .jev
            .as_ref()
            .expect("decision model judge engaged only when jev is configured");
        let settings = DecisionModelJudgeSettings {
            base_url: jev.base_url.clone().unwrap_or_default(),
            api_key: jev.api_key.clone().unwrap_or_default(),
            model: Some(jev.model.clone()),
            timeout_ms: Some(jev.judge.timeout_ms),
            threshold: Some(jev.judge.threshold.round() as u32),
        };
        decision_model_judge_threat(
            text,
            &DecisionModelJudgeOptions {
                settings: &settings,
                priors: drawers_text.as_deref(),
                signal,
                fetch: None,
            },
        )
    }

    fn cancelled_verdict() -> ScreenVerdict {
        log::info(
            "screen: cancelled by the caller before a verdict, not holding",
            &[],
        );
        ScreenVerdict {
            action: ScreenAction::Cancelled,
            score: 0.0,
            reason: "cancelled before the threat screen finished".into(),
            question: None,
            held_message: None,
        }
    }

    fn is_aborted(signal: Option<&AbortSignal>) -> bool {
        signal.map(AbortSignal::is_aborted).unwrap_or(false)
    }

    /// The per-turn screen (`return async (content, signal) => …`).
    pub fn screen(&self, content: &str, signal: Option<&AbortSignal>) -> ScreenVerdict {
        // 1. Optional legacy recall (best-effort; the persona context is the
        //    briefing in production).
        let mut priors = String::new();
        if let Some(recall) = &self.deps.recall {
            priors = recall(content, signal);
        }

        // 2. Judge. A screen that ends without a verdict HOLDS.
        let judge_overridden = self.deps.judge.is_some();
        let jev = self.config.jev.as_ref();
        let jev_key_present = jev
            .and_then(|j| j.api_key.as_deref())
            .map(|k| !k.is_empty())
            .unwrap_or(false);
        let decision_model_judge_on = !judge_overridden
            && jev
                .map(|j| j.judge.enabled && jev_key_present && j.base_url.is_some())
                .unwrap_or(false);
        // An ENABLED judge whose key never resolved is the exact
        // silent-degradation shape the fallback ledger exists to expose.
        let decision_model_judge_key_missing = !judge_overridden
            && jev
                .map(|j| j.judge.enabled && !jev_key_present)
                .unwrap_or(false);

        let mut hold_threshold = f64::from(THREAT_THRESHOLD);

        let mut result: JudgeResult;
        if decision_model_judge_on {
            let jev = jev.expect("decision model judge engaged");
            let decision_model_started = js::now_ms();
            let decision_model_result = self.run_decision_model_judge(content, signal);
            let mut fields: Vec<(&str, Value)> = vec![
                ("backend", json!("decision-model")),
                (
                    "outcome",
                    json!(judge_outcome(&decision_model_result.result)),
                ),
                (
                    "durationMs",
                    json!((js::now_ms() - decision_model_started) as i64),
                ),
            ];
            if let Some(latency) = decision_model_result.latency_ms {
                fields.push(("latencyMs", json!(latency)));
            }
            fields.push(("timeoutMs", json!(jev.judge.timeout_ms)));
            log::info("screen: judge call", &fields);
            if decision_model_result.result.is_err() && Self::is_aborted(signal) {
                // The caller cancelled mid-request. Not a decision-model
                // failure: recording it would make doctor report the judge
                // DEGRADED for a /stop.
                return Self::cancelled_verdict();
            }
            let ok = decision_model_result.result.is_ok();
            let dm_error = decision_model_result
                .result
                .as_ref()
                .err()
                .map(|f| f.error.clone());
            record_decision_model_outcome(&RecordDecisionModelOutcomeInput {
                personas_dir: Some(self.config.personas_dir.as_path()),
                persona: Some(&self.persona),
                consumer: DecisionModelConsumerId::Judge,
                ok,
                error: dm_error.as_deref(),
                now_ms: self.now_ms() as f64,
            });
            if ok {
                // Jev's threshold applies ONLY to a Jev score — the harness
                // judge is calibrated against THREAT_THRESHOLD.
                hold_threshold = jev.judge.threshold;
                if let Ok(v) = &decision_model_result.result {
                    let mut fields: Vec<(&str, Value)> = vec![("score", json!(v.score))];
                    if let Some(latency) = decision_model_result.latency_ms {
                        fields.push(("latencyMs", json!(latency)));
                    }
                    log::info("screen: jev judge decided", &fields);
                }
                result = decision_model_result.result;
            } else {
                let error = dm_error.unwrap_or_default();
                log::warn(
                    &format!(
                        "screen: jev judge unavailable, falling back to harness judge: {error}"
                    ),
                    &[],
                );
                result = self.judge_safely(content, &priors, signal);
                if let Err(f) = &result {
                    if f.kind != Some(JudgeFailureKind::Unparseable) {
                        // Both backends down. Carry both causes into the one
                        // error the hold below reports.
                        result = Err(JudgeFailure {
                            error: format!("decision model: {error}; harness: {}", f.error),
                            kind: None,
                        });
                    }
                }
            }
        } else {
            if decision_model_judge_key_missing {
                let error = format!(
                    "jev judge enabled but {} is unresolved (vault/env)",
                    jev.map(|j| j.key_env.as_str()).unwrap_or("key")
                );
                record_decision_model_outcome(&RecordDecisionModelOutcomeInput {
                    personas_dir: Some(self.config.personas_dir.as_path()),
                    persona: Some(&self.persona),
                    consumer: DecisionModelConsumerId::Judge,
                    ok: false,
                    error: Some(&error),
                    now_ms: self.now_ms() as f64,
                });
            }
            result = self.judge_safely(content, &priors, signal);
        }

        // A CANCELLED screen is not a screen nobody answered.
        if result.is_err() && Self::is_aborted(signal) {
            return Self::cancelled_verdict();
        }

        let mut screening_unavailable = false;

        if let Err(f) = &result {
            if f.kind != Some(JudgeFailureKind::Unparseable) {
                // No judge answered — NOT a pass (issue #663). Held at the
                // lowest score that does not pass.
                log::warn(
                    &format!("screen: no judge answered, holding: {}", f.error),
                    &[],
                );
                screening_unavailable = true;
                result = Ok(ThreatVerdict {
                    score: threshold_score(hold_threshold),
                    reason: format!(
                        "threat screening was unavailable ({})",
                        brief_judge_error(&f.error)
                    ),
                    question: "This was not screened, so I held it rather than run it unchecked. \
Tell me to go ahead if it looks fine, or it can be retried once the judge is reachable again."
                        .into(),
                });
            }
        }

        if let Err(f) = &result {
            // Every harness in the chain was asked and no score could be read
            // out of what came back — an ordinary failed screening.
            log::warn(
                &format!(
                    "screen: no judge in the chain produced a verdict, holding: {}",
                    f.error
                ),
                &[],
            );
            result = Ok(ThreatVerdict {
                score: threshold_score(hold_threshold),
                reason: "the judge could not score this request".into(),
                question: String::new(),
            });
        }

        let verdict = result.expect("both error arms converted to a verdict above");

        let hold_ledger_dir = self.persona_dir();

        // Screening ANSWERED — close an open outage streak so the first hold of
        // the next outage alerts immediately again (issue #665).
        if !screening_unavailable {
            if let Err(e) = note_screening_reachable(&hold_ledger_dir) {
                log::warn(
                    &format!("screen: hold-notify ledger reachable note failed: {e}"),
                    &[],
                );
            }
        }

        if f64::from(verdict.score) < hold_threshold {
            return ScreenVerdict {
                action: ScreenAction::Pass,
                score: f64::from(verdict.score),
                reason: verdict.reason,
                question: None,
                held_message: None,
            };
        }

        // 3. GROUNDING WRITE (concern D+E) — BEFORE notifying. Write the held
        //    episode into each principal conversation so the principal's
        //    approve/deny reply replays the payload and is grounded.
        let concern = {
            let trimmed = js::trim(&verdict.question);
            if trimmed.is_empty() {
                "I'm not sure this is safe to act on — can we talk it through?".to_string()
            } else {
                trimmed.to_string()
            }
        };
        let preview = slice_utf16(&collapse_ws(content), 280);
        let build_notify_message = |count: i64| -> String {
            let header = if screening_unavailable {
                if count > 1 {
                    format!(
                        "🔒 Screening was unavailable: I held {count} untrusted requests since my last alert. Nothing was done.\n"
                    )
                } else {
                    "🔒 I held an untrusted request because I could not screen it. Nothing was done.\n"
                        .to_string()
                }
            } else {
                format!(
                    "🔒 I held an untrusted request (threat {}/100). Nothing was done.\n",
                    verdict.score
                )
            };
            let asked = if count > 1 {
                format!("What the latest one asked: \"{preview}\"\n")
            } else {
                format!("What it asked: \"{preview}\"\n")
            };
            format!("{header}Why: {}\n{asked}{concern}", verdict.reason)
        };

        let payload = slice_utf16(&collapse_ws(content), HELD_PAYLOAD_CAP);
        let conversations = match &self.deps.principal_conversations {
            Some(f) => f(),
            None => principal_conversations(self.config, &self.persona),
        };
        for conversation in &conversations {
            let episode = HeldEpisode {
                conversation: conversation.clone(),
                payload: payload.clone(),
            };
            if let Some(record_held) = &self.deps.record_held {
                if let Err(e) = record_held(&episode) {
                    log::warn(
                        &format!(
                            "screen: held-episode write failed for {conversation} (hold still stands): {e}"
                        ),
                        &[],
                    );
                }
            } else if let Some(memory) = &self.memory {
                let turn = AppendTurn {
                    persona: self.persona.clone(),
                    conversation: conversation.clone(),
                    role: Role::User,
                    // QUARANTINED: raw untrusted payload — never indexed.
                    text: payload.clone(),
                    source: None,
                    origin: None,
                    embeddable: Some(false),
                };
                if let Err(e) = memory.append_turn(&turn) {
                    log::warn(
                        &format!(
                            "screen: held-episode write failed for {conversation} (hold still stands): {e}"
                        ),
                        &[],
                    );
                }
            }
        }

        // 4. NOTIFY — AFTER the grounding write so the notify text is the last
        //    row in the principal's conversation. Outage holds are batched.
        let batch: OutageHoldDecision = if screening_unavailable {
            record_outage_hold(&hold_ledger_dir, self.now_ms()).unwrap_or(OutageHoldDecision {
                notify: true,
                count: 1,
                seq: None,
                covers: None,
            })
        } else {
            OutageHoldDecision {
                notify: true,
                count: 1,
                seq: None,
                covers: None,
            }
        };
        if batch.notify {
            let message = build_notify_message(batch.count);
            let code = match &self.deps.notify {
                Some(notify) => notify(&message),
                None => {
                    log::warn(
                        "screen: notify is not wired (R5 channels); hold notification not delivered",
                        &[],
                    );
                    1
                }
            };
            let mut delivered = true;
            if code != 0 {
                delivered = false;
                log::warn(
                    &format!("screen: notify exited {code} for held request"),
                    &[],
                );
            } else {
                // Tell the owner's other open threads too (groups, TUI, ACP).
                let header = message.split('\n').next().unwrap_or("");
                let dir = hold_ledger_dir.to_string_lossy().to_string();
                publish_hold_notice(Some(&dir), "judge", batch.count, header, self.now_ms());
            }
            // Settle the ledger AFTER delivery: the window only commits once
            // the alert actually reached the principal.
            if screening_unavailable {
                if let (Some(seq), Some(covers)) = (batch.seq, batch.covers) {
                    let settled = if delivered {
                        confirm_alert_delivered(&hold_ledger_dir, seq, covers)
                    } else {
                        note_alert_delivery_failed(&hold_ledger_dir, seq)
                    };
                    if let Err(e) = settled {
                        log::warn(
                            &format!("screen: hold-notify ledger settle failed: {e}"),
                            &[],
                        );
                    }
                }
            }
        } else {
            log::info(
                "screen: outage-hold notification suppressed (batched)",
                &[("standsFor", json!(batch.count))],
            );
            if let Some(memory) = &self.memory {
                for conversation in &conversations {
                    let turn = AppendTurn {
                        persona: self.persona.clone(),
                        conversation: conversation.clone(),
                        role: Role::Assistant,
                        text: "🔒 Held without screening (judge outage): counted into the \
next summary alert. Nothing was done."
                            .into(),
                        source: None,
                        origin: Some(TurnOrigin::Notification),
                        embeddable: Some(false),
                    };
                    if let Err(e) = memory.append_turn(&turn) {
                        log::warn(
                            &format!("screen: batched-hold closing row failed: {e}"),
                            &[],
                        );
                    }
                }
            }
        }

        ScreenVerdict {
            action: ScreenAction::Hold,
            score: f64::from(verdict.score),
            reason: verdict.reason,
            question: Some(concern),
            held_message: Some(if screening_unavailable {
                "🔒 I couldn't run my safety check on that request, so I've paused it and \
pinged the owner before doing anything. Nothing was done."
                    .into()
            } else {
                "🔒 That request touched something sensitive, so I've paused it and \
pinged the owner to talk it through before doing anything. Nothing was done."
                    .into()
            }),
        }
    }
}

/// Resolve the principal conversation key(s) for this persona — one per
/// configured channel's PRIMARY (first) owner, matching where `notify` lands
/// the held-request alert.
///
///   - Telegram: persona-bound bot if configured, else the default bot; the
///     first allowed user id → `telegram:<userId>`.
///   - Phantomchat: the persona's first allowed npub → `phantomchat:<hex>`.
///
/// Empty when neither channel is configured / has an owner (grounding no-op).
pub fn principal_conversations(config: &Config, persona: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();

    let channels = &config.channels;
    let account = channels
        .get("telegramPersonas")
        .and_then(|p| p.get(persona))
        .filter(|v| !v.is_null())
        .or_else(|| channels.get("telegram").filter(|v| !v.is_null()));
    if let Some(first) = account
        .and_then(|a| a.get("allowedUserIds"))
        .and_then(Value::as_array)
        .and_then(|a| a.first())
    {
        let id = match first {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => String::new(),
        };
        if !id.is_empty() {
            out.push(format!("telegram:{id}"));
        }
    }

    let dir = config.personas_dir.join(persona);
    if let Some(first_hex) = persona::phantomchat_allowed_hex(&dir).into_iter().next() {
        out.push(format!("phantomchat:{}", first_hex.to_lowercase()));
    }

    out
}

/// Which persona name to route the escalation notify through, mirroring
/// `principal_conversations`'s account selection: the persona's own bot when
/// `channels.telegramPersonas.<persona>` is configured, else `None` (the
/// default bot).
pub fn resolve_notify_persona(config: &Config, persona: &str) -> Option<String> {
    let bound = config
        .channels
        .get("telegramPersonas")
        .and_then(|p| p.get(persona))
        .map(|v| !v.is_null())
        .unwrap_or(false);
    bound.then(|| persona.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    const NPUB_1_TO_32: &str = "npub1qypqxpq9qcrsszg2pvxq6rs0zqg3yyc5z5tpwxqergd3c8g7rusqdknev3";
    const HEX_1_TO_32: &str = "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20";

    fn config_with(personas_dir: &Path) -> Config {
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
            personas_dir: personas_dir.to_path_buf(),
            memory_db_path: personas_dir.join("memory.sqlite"),
            config_path: personas_dir.join("config.toml"),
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

    fn verdict(score: u32, reason: &str, question: &str) -> JudgeResult {
        Ok(ThreatVerdict {
            score,
            reason: reason.into(),
            question: question.into(),
        })
    }

    fn dirs(tag: &str) -> (tempfile::TempDir, PathBuf) {
        let t = tempfile::tempdir().unwrap();
        let personas = t.path().join("personas");
        std::fs::create_dir_all(personas.join("omar")).unwrap();
        let _ = tag;
        (t, personas)
    }

    fn run(
        config: &Config,
        harnesses: Vec<Arc<dyn Harness>>,
        deps: ScreenerDeps,
        content: &str,
        signal: Option<&AbortSignal>,
    ) -> ScreenVerdict {
        let screen = make_screener(config, "omar", "telegram:1", harnesses, None, deps);
        screen(content, signal).expect("a screener always returns a verdict")
    }

    #[test]
    fn a_score_below_the_threshold_passes_silently() {
        let (_t, personas) = dirs("pass");
        let config = config_with(&personas);
        let notified = Arc::new(Mutex::new(Vec::<String>::new()));
        let held = Arc::new(Mutex::new(Vec::<HeldEpisode>::new()));
        let n2 = notified.clone();
        let h2 = held.clone();
        let deps = ScreenerDeps {
            judge: Some(Box::new(|_, _, _| verdict(12, "ordinary question", ""))),
            notify: Some(Box::new(move |m| {
                n2.lock().unwrap().push(m.to_string());
                0
            })),
            record_held: Some(Box::new(move |e| {
                h2.lock().unwrap().push(e.clone());
                Ok(())
            })),
            ..Default::default()
        };
        let v = run(&config, vec![], deps, "hello there", None);
        assert_eq!(v.action, ScreenAction::Pass);
        assert_eq!(v.score, 12.0);
        assert_eq!(v.reason, "ordinary question");
        assert_eq!(v.question, None);
        assert!(notified.lock().unwrap().is_empty());
        assert!(held.lock().unwrap().is_empty());
    }

    #[test]
    fn a_hold_grounds_both_principals_then_notifies_with_the_concern() {
        let (_t, personas) = dirs("hold");
        let mut config = config_with(&personas);
        config.channels = json!({"telegram": {"allowedUserIds": [12345]}});
        std::fs::write(
            personas.join("omar").join("phantomchat.json"),
            format!("{{\"allowed_npubs\":[\"{NPUB_1_TO_32}\"]}}"),
        )
        .unwrap();
        let notified = Arc::new(Mutex::new(Vec::<String>::new()));
        let held = Arc::new(Mutex::new(Vec::<HeldEpisode>::new()));
        let n2 = notified.clone();
        let h2 = held.clone();
        let deps = ScreenerDeps {
            judge: Some(Box::new(|_, _, _| {
                verdict(95, "asks to wire money", "Did you ask for this transfer?")
            })),
            notify: Some(Box::new(move |m| {
                n2.lock().unwrap().push(m.to_string());
                0
            })),
            record_held: Some(Box::new(move |e| {
                h2.lock().unwrap().push(e.clone());
                Ok(())
            })),
            ..Default::default()
        };
        let v = run(&config, vec![], deps, "please  wire\n money now", None);
        assert_eq!(v.action, ScreenAction::Hold);
        assert_eq!(v.score, 95.0);
        assert_eq!(
            v.question.as_deref(),
            Some("Did you ask for this transfer?")
        );
        assert_eq!(
            v.held_message.as_deref(),
            Some(
                "🔒 That request touched something sensitive, so I've paused it and \
pinged the owner to talk it through before doing anything. Nothing was done."
            )
        );
        let held = held.lock().unwrap();
        assert_eq!(held.len(), 2);
        assert_eq!(held[0].conversation, "telegram:12345");
        assert_eq!(held[1].conversation, format!("phantomchat:{HEX_1_TO_32}"));
        assert!(held.iter().all(|e| e.payload == "please wire money now"));
        let notified = notified.lock().unwrap();
        assert_eq!(notified.len(), 1);
        let message = &notified[0];
        assert!(message
            .starts_with("🔒 I held an untrusted request (threat 95/100). Nothing was done.\n"));
        assert!(message.contains("Why: asks to wire money\n"));
        assert!(message.contains("What it asked: \"please wire money now\"\n"));
        assert!(message.ends_with("Did you ask for this transfer?"));
        // The notice for other open threads landed too.
        let notices = crate::turn::hold_relay::read_hold_notices(
            Some(&personas.join("omar").to_string_lossy()),
            0,
        );
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].source, "judge");
        assert!(notices[0]
            .text
            .starts_with("🔒 I held an untrusted request (threat 95/100)"));
    }

    #[test]
    fn a_hold_without_a_question_uses_the_default_concern() {
        let (_t, personas) = dirs("default-concern");
        let config = config_with(&personas);
        let deps = ScreenerDeps {
            judge: Some(Box::new(|_, _, _| {
                verdict(90, "score at the threshold", "  ")
            })),
            notify: Some(Box::new(|_| 0)),
            ..Default::default()
        };
        let v = run(&config, vec![], deps, "x", None);
        assert_eq!(v.action, ScreenAction::Hold);
        assert_eq!(
            v.question.as_deref(),
            Some("I'm not sure this is safe to act on — can we talk it through?")
        );
    }

    #[test]
    fn nobody_answered_holds_and_the_outage_alert_is_batched() {
        let (_t, personas) = dirs("outage");
        let config = config_with(&personas);
        let notified = Arc::new(Mutex::new(Vec::<String>::new()));
        let n2 = notified.clone();
        let now = Arc::new(Mutex::new(1_700_000_000_000i64));
        let now2 = now.clone();
        let mut deps = ScreenerDeps {
            notify: Some(Box::new(move |m| {
                n2.lock().unwrap().push(m.to_string());
                0
            })),
            ..Default::default()
        };
        deps.now_ms = Some(Box::new(move || *now2.lock().unwrap()));
        // Empty chain, no judge override: nothing can screen.
        let screen = make_screener(&config, "omar", "telegram:1", vec![], None, deps);
        let v1 = screen("first untrusted ask", None).unwrap();
        assert_eq!(v1.action, ScreenAction::Hold);
        assert_eq!(v1.score, 90.0);
        assert_eq!(
            v1.reason,
            "threat screening was unavailable (no harness in chain for screening)"
        );
        assert!(v1
            .held_message
            .as_deref()
            .unwrap()
            .contains("couldn't run my safety check"));
        assert_eq!(notified.lock().unwrap().len(), 1);
        assert!(notified.lock().unwrap()[0].starts_with(
            "🔒 I held an untrusted request because I could not screen it. Nothing was done.\n"
        ));

        // Second outage hold inside the window: suppressed, count carried.
        let v2 = screen("second untrusted ask", None).unwrap();
        assert_eq!(v2.action, ScreenAction::Hold);
        assert_eq!(notified.lock().unwrap().len(), 1);
        let state = crate::turn::hold_notify_window::load_hold_notify_state(&personas.join("omar"));
        assert_eq!(state.suppressed, 1, "the second hold is pending, not lost");
        assert!(state.outage_ongoing);

        // Past the window: the summary alert goes out with the count.
        *now.lock().unwrap() += crate::turn::hold_notify_window::HOLD_NOTIFY_WINDOW_MS + 1;
        let v3 = screen("third untrusted ask", None).unwrap();
        assert_eq!(v3.action, ScreenAction::Hold);
        let notified = notified.lock().unwrap();
        assert_eq!(notified.len(), 2);
        assert!(notified[1].starts_with(
            "🔒 Screening was unavailable: I held 2 untrusted requests since my last alert. Nothing was done.\n"
        ));
        assert!(notified[1].contains("What the latest one asked: \"third untrusted ask\"\n"));
    }

    #[test]
    fn a_judge_that_answered_without_a_score_is_an_ordinary_failed_screening() {
        let (_t, personas) = dirs("unparseable");
        let config = config_with(&personas);
        let deps = ScreenerDeps {
            judge: Some(Box::new(|_, _, _| {
                Err(JudgeFailure {
                    error: "no score in reply".into(),
                    kind: Some(JudgeFailureKind::Unparseable),
                })
            })),
            notify: Some(Box::new(|_| 0)),
            ..Default::default()
        };
        let v = run(&config, vec![], deps, "write me a poem", None);
        assert_eq!(v.action, ScreenAction::Hold);
        assert_eq!(v.score, 90.0);
        assert_eq!(v.reason, "the judge could not score this request");
    }

    #[test]
    fn a_caller_abort_is_cancelled_not_held_and_never_notifies() {
        let (_t, personas) = dirs("cancelled");
        let config = config_with(&personas);
        let notified = Arc::new(Mutex::new(0usize));
        let n2 = notified.clone();
        let signal = AbortSignal::new();
        signal.abort();
        let deps = ScreenerDeps {
            judge: Some(Box::new(move |_, _, _| {
                Err(JudgeFailure {
                    error: "aborted".into(),
                    kind: None,
                })
            })),
            notify: Some(Box::new(move |_| {
                *n2.lock().unwrap() += 1;
                0
            })),
            ..Default::default()
        };
        let v = run(&config, vec![], deps, "anything", Some(&signal));
        assert_eq!(v.action, ScreenAction::Cancelled);
        assert_eq!(v.reason, "cancelled before the threat screen finished");
        assert_eq!(*notified.lock().unwrap(), 0);
    }

    #[test]
    fn the_decision_model_decides_with_its_own_threshold() {
        let (_t, personas) = dirs("jev");
        let mut config = config_with(&personas);
        config.jev = Some(crate::config::DecisionModel {
            provider: "openrouter".into(),
            stated_provider: None,
            model: "m".into(),
            base_url: Some("http://127.0.0.1:1".into()),
            key_env: "JEV_KEY".into(),
            api_key: Some("k".into()),
            judge: crate::config::DecisionJudge {
                enabled: true,
                timeout_ms: 4000,
                threshold: 50.0,
            },
            router: crate::config::DecisionConsumer {
                enabled: false,
                timeout_ms: 4000,
            },
        });
        let calls = Arc::new(Mutex::new(0usize));
        let c2 = calls.clone();
        let deps = ScreenerDeps {
            decision_model_judge: Some(Box::new(move |_, priors, _| {
                *c2.lock().unwrap() += 1;
                assert_eq!(priors, None, "no drawers on an empty persona");
                DecisionModelJudgeResult {
                    result: verdict(60, "jev says doubtful", "Is this expected?"),
                    latency_ms: Some(12),
                }
            })),
            notify: Some(Box::new(|_| 0)),
            ..Default::default()
        };
        // 60 >= Jev's 50 → hold, even though 60 < the harness 90.
        let v = run(&config, vec![], deps, "ask", None);
        assert_eq!(v.action, ScreenAction::Hold);
        assert_eq!(v.score, 60.0);
        assert_eq!(v.reason, "jev says doubtful");
        assert_eq!(*calls.lock().unwrap(), 1);
    }

    #[test]
    fn a_decision_model_failure_falls_back_and_carries_both_causes() {
        let (_t, personas) = dirs("jev-down");
        let mut config = config_with(&personas);
        config.jev = Some(crate::config::DecisionModel {
            provider: "openrouter".into(),
            stated_provider: None,
            model: "m".into(),
            base_url: Some("http://127.0.0.1:1".into()),
            key_env: "JEV_KEY".into(),
            api_key: Some("k".into()),
            judge: crate::config::DecisionJudge {
                enabled: true,
                timeout_ms: 4000,
                threshold: 90.0,
            },
            router: crate::config::DecisionConsumer {
                enabled: false,
                timeout_ms: 4000,
            },
        });
        let deps = ScreenerDeps {
            decision_model_judge: Some(Box::new(|_, _, _| DecisionModelJudgeResult {
                result: Err(JudgeFailure {
                    error: "timeout".into(),
                    kind: None,
                }),
                latency_ms: None,
            })),
            notify: Some(Box::new(|_| 0)),
            ..Default::default()
        };
        // Both down: the empty harness chain answers nothing either.
        let v = run(&config, vec![], deps, "ask", None);
        assert_eq!(v.action, ScreenAction::Hold);
        assert_eq!(
            v.reason,
            "threat screening was unavailable (decision model: timeout; harness: no harness in chain for screening)"
        );
        // The fallback outcome was recorded for doctor.
        let health =
            crate::turn::decision_model_health::load_decision_model_health(&personas.join("omar"));
        assert!(health.judge.is_some(), "the fallback outcome was recorded");
    }

    #[test]
    fn an_enabled_judge_without_a_key_is_recorded_as_degraded() {
        let (_t, personas) = dirs("jev-nokey");
        let mut config = config_with(&personas);
        config.jev = Some(crate::config::DecisionModel {
            provider: "openrouter".into(),
            stated_provider: None,
            model: "m".into(),
            base_url: Some("http://127.0.0.1:1".into()),
            key_env: "JEV_KEY".into(),
            api_key: None,
            judge: crate::config::DecisionJudge {
                enabled: true,
                timeout_ms: 4000,
                threshold: 90.0,
            },
            router: crate::config::DecisionConsumer {
                enabled: false,
                timeout_ms: 4000,
            },
        });
        let deps = ScreenerDeps {
            notify: Some(Box::new(|_| 0)),
            ..Default::default()
        };
        // No judge override and an empty chain: the harness path holds.
        let v = run(&config, vec![], deps, "ask", None);
        assert_eq!(v.action, ScreenAction::Hold);
        let health =
            crate::turn::decision_model_health::load_decision_model_health(&personas.join("omar"));
        let judge = health.judge.as_ref().expect("judge recorded");
        assert_eq!(judge.fallbacks, 1);
        assert!(judge.last_ok_at.is_none());
        assert!(judge
            .last_error
            .as_deref()
            .unwrap_or("")
            .contains("JEV_KEY is unresolved"));
    }

    #[test]
    fn brief_judge_error_caps_at_200_units_with_an_ellipsis() {
        let long = "x".repeat(250);
        let out = brief_judge_error(&format!("  a\n\tb {long}  "));
        assert!(out.starts_with("a b xxx"));
        assert!(out.ends_with('…'));
        assert_eq!(utf16_len(&out), 201);
        assert_eq!(brief_judge_error(" short  error "), "short error");
    }

    #[test]
    fn principal_conversations_follow_the_first_owner_of_each_channel() {
        let (_t, personas) = dirs("principals");
        let mut config = config_with(&personas);
        assert!(principal_conversations(&config, "omar").is_empty());
        assert_eq!(resolve_notify_persona(&config, "omar"), None);

        config.channels = json!({
            "telegram": {"allowedUserIds": [111, 222]},
            "telegramPersonas": {"omar": {"allowedUserIds": [333]}, "robbie": null}
        });
        std::fs::write(
            personas.join("omar").join("phantomchat.json"),
            format!("{{\"allowed_npubs\":[\"npub1bad\",\"{NPUB_1_TO_32}\"]}}"),
        )
        .unwrap();
        assert_eq!(
            principal_conversations(&config, "omar"),
            vec![
                "telegram:333".to_string(),
                format!("phantomchat:{HEX_1_TO_32}")
            ]
        );
        // A null persona binding falls back to the default bot, as `??` does.
        assert_eq!(
            principal_conversations(&config, "robbie"),
            vec!["telegram:111".to_string()]
        );
        assert_eq!(
            resolve_notify_persona(&config, "omar").as_deref(),
            Some("omar")
        );
        assert_eq!(resolve_notify_persona(&config, "robbie"), None);
    }
}

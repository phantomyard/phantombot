//! Who actually RUNS the app's background effects (`src/tui/App.tsx`, R8b).
//!
//! [`super::app_effects`] decides WHICH job to start; [`super::app_shell`]
//! drains those jobs from `AppEffects::sync`. This module is both ends of the
//! hand-off, and it never blocks:
//!
//! - [`start_jobs`] turns the [`Job`]s the shell drained into START calls on
//!   an [`EffectsHost`]. Every host call except `open_session` returns at once
//!   and runs its work OFF the event loop — the `/status` probes reach the
//!   network (5 s deadline), a doctor run takes seconds — so the settings
//!   screen paints `…`, the doctor screen paints `running checks...` and the
//!   app stays `^q` quittable. `open_session` is the documented exception: it
//!   runs on the calling thread and the FRAME IS FROZEN while it runs (chat
//!   paints `opening <persona>…` before the call, `App.tsx`'s async open has
//!   no thread-free equivalent — see [`super::engine_host`]).
//! - [`apply_answer`] takes what came back as a [`HostAnswer`] — carrying the
//!   token of the request that started it — applies it to [`AppEffects`], and
//!   returns the notices the app must show. One function, so the state can
//!   never land in two places. An answer whose token is stale (a cancelled
//!   gather, a superseded doctor run, a cancelled session open that must be
//!   closed) is recognised here, never guessed from a persona name.
//!
//! [`run_the_doctor`] is the one effect a KEY starts rather than a dependency:
//! the Dashboard's `d` row and the Doctor screen's rerun. It starts the checks
//! read-only; the report and the live `/status` probes arrive as separate
//! answers, so a frame can paint after each — the report was ready before the
//! probes, and a slow or failing probe never costs it. The probes are started
//! only when the report succeeds, and `running` (the TS `finally`) clears when
//! the probes' answer lands.

use super::app_effects::{AppEffects, DoctorRun, Job, Opened};
use super::doctor::DoctorReport;
use super::status::StatusRows;

/// The host side of the effects hand-off: START the work, answer LATER.
///
/// Every method returns at once, with ONE exception: `open_session` may block
/// the calling thread for the whole open (config load, sqlite seed, harness
/// resolution) — its answer is queued before it returns and the frame does
/// not paint meanwhile. The chat session is single-threaded by design, so the
/// open cannot run on a worker; see [`super::engine_host`]. The other starts
/// return at once: how the work runs off the loop (a thread, a worker, a
/// polled subprocess) is the host's business, and the answer comes back
/// through [`apply_answer`] as a [`HostAnswer`] carrying the request's token.
///
/// `&mut self` because the host owns the sessions it opens: `open_session`
/// takes a session under its token — the id of the open, not the persona, so
/// the same persona can have two opens in flight and each answer closes its
/// own (`alice → bob → alice`). A host that holds nothing for `token` treats
/// `close_session` as a no-op — the TS cleanup `opened?.close()` does exactly
/// the same.
pub trait EffectsHost {
    /// `openChat({config, persona, workingDir, stderr})`: START opening the
    /// chat session for `persona` and hold it under `token`. Answer later
    /// with [`HostAnswer::SessionOpened`] — `Err` is the message the notice
    /// carries (`could not open <persona>: <message>`). A host may do the
    /// open on the calling thread (the frame is frozen until it returns).
    fn open_session(&mut self, token: u64, persona: &str);

    /// `chat.close()`: close the session open `token` produced — that exact
    /// session object, never "whatever is open for this persona".
    fn close_session(&mut self, token: u64);

    /// `gatherStatus({persona, chain})`: START the live `/status` reading and
    /// answer with [`HostAnswer::StatusRows`] carrying `token`. `chain` is
    /// the host snapshot's chain hint — passed by the doctor run, `None` from
    /// the settings screen, exactly as the TS passes it.
    fn gather_status(&mut self, token: u64, persona: &str, chain: Option<&[String]>);

    /// `probeServiceActive()`: START the service probe; answer with
    /// [`HostAnswer::ServiceProbed`] (`None` when the probe cannot say).
    fn probe_service(&mut self);

    /// `runDoctor({persona, json: true, repair: false})`: START the checks,
    /// read-only — opening a health screen must not repair anything behind
    /// the user's back. Answer with [`HostAnswer::DoctorReport`]; `Err` is the
    /// failure message (`doctor failed: <message>`).
    fn run_doctor(&mut self, token: u64, persona: &str);
}

/// What came back from the host. Carries the token of the request that
/// started it.
#[derive(Debug, Clone)]
pub enum HostAnswer {
    /// The answer of [`EffectsHost::open_session`]: `Ok(())` = the session is
    /// open and held under `token`; `Err(message)` = it could not open.
    SessionOpened {
        token: u64,
        persona: String,
        result: Result<(), String>,
    },
    /// The answer of [`EffectsHost::gather_status`]: the settings screen's
    /// reading, or — when the token is the doctor run's — its `/status` rows.
    StatusRows {
        token: u64,
        result: Result<StatusRows, String>,
    },
    /// The answer of [`EffectsHost::probe_service`].
    ServiceProbed(Option<bool>),
    /// The answer of [`EffectsHost::run_doctor`] (boxed: the report is far
    /// larger than the other answers).
    DoctorReport {
        token: u64,
        result: Result<Box<DoctorReport>, String>,
    },
}

/// Start every job the shell's `sync_effects` drained. `AppEffects::sync` is
/// called exactly once — in [`super::app_shell::Shell::sync_effects`] — and
/// these are the jobs it returned; this never re-syncs.
pub fn start_jobs(jobs: &[Job], host: &mut dyn EffectsHost) {
    for job in jobs {
        match job {
            Job::CloseSession { token, .. } => host.close_session(*token),
            Job::OpenSession { token, persona } => host.open_session(*token, persona),
            Job::GatherDetail { token, persona } => host.gather_status(*token, persona, None),
            Job::ProbeService => host.probe_service(),
        }
    }
}

/// Apply one [`HostAnswer`] to `effects`. Returns the notices the app must
/// show, in order (a session that could not open, a failed doctor run).
///
/// The doctor's live probes are STARTED here when the report lands (in their
/// own request, so the report can paint first), and `doctor_done` lands when
/// their answer comes back — the TS `try`/`catch`/`finally` in three answers.
pub fn apply_answer(
    effects: &mut AppEffects,
    host: &mut dyn EffectsHost,
    answer: HostAnswer,
) -> Vec<String> {
    let mut notices: Vec<String> = Vec::new();

    match answer {
        HostAnswer::SessionOpened {
            token,
            persona,
            result,
        } => match result {
            Ok(()) => {
                // `if (cancelled) await chat.close()`: the stale open closes
                // ITS session by token, never the one a newer open kept.
                if effects.session_opened(token, &persona) == Opened::Close {
                    host.close_session(token);
                }
            }
            Err(message) => {
                // A session that cannot open must SAY so and stay quittable —
                // never sitting on "opening …" forever.
                if let Some(notice) = effects.session_failed(token, &persona, &message) {
                    notices.push(notice);
                }
            }
        },
        HostAnswer::StatusRows { token, result } => {
            if effects.doctor_token() == Some(token) {
                // The doctor run's probes: guarded separately, and this
                // answer is the TS `finally` — the screen stops reading as
                // running only once they are in.
                match result {
                    Ok(rows) => effects.set_doctor_status(token, Some(rows)),
                    // Leave the rows cleared: a failed probe must not lie.
                    Err(_) => effects.set_doctor_status(token, None),
                }
                effects.doctor_done(token);
            } else {
                // The settings screen's reading.
                match result {
                    Ok(rows) => effects.detail_result(token, rows),
                    // Leave the cells at `…`: a failed probe must not blank
                    // the screen.
                    Err(_) => effects.detail_failed(token),
                }
            }
        }
        HostAnswer::ServiceProbed(active) => effects.service_probed(active),
        HostAnswer::DoctorReport { token, result } => {
            if effects.doctor_token() != Some(token) {
                // A superseded run's report: ignored.
                return notices;
            }
            match result {
                Ok(report) => {
                    let _ = effects.set_doctor_report(token, Ok(*report));
                    // The live probes start SECOND, in their own request: the
                    // report is paint-ready before the network is touched.
                    if let Some((persona, chain)) = effects.doctor_probe_input(token) {
                        host.gather_status(token, &persona, chain.as_deref());
                    }
                }
                Err(message) => {
                    if let Some(notice) = effects.set_doctor_report(token, Err(message)) {
                        notices.push(notice);
                    }
                    // The `finally`: a run that FAILED never reaches the
                    // probes at all, and the screen stops reading as running.
                    effects.doctor_done(token);
                }
            }
        }
    }

    notices
}

/// `runTheDoctor(who)`: START the checks for `who ?? personaName`, with the
/// snapshot's `chain` hint for the probes that follow. Returns the run's token
/// — the answers to it carry it in [`HostAnswer::DoctorReport`] and
/// [`HostAnswer::StatusRows`].
///
/// The screen reads `running` from here until the probes' answer lands; the
/// report and the probes arrive as two separate answers, so a frame can paint
/// after each.
pub fn run_the_doctor(
    effects: &mut AppEffects,
    who: Option<&str>,
    persona_name: &str,
    chain: Option<&[String]>,
    host: &mut dyn EffectsHost,
) -> u64 {
    let DoctorRun { persona, token } = effects.start_doctor(who, persona_name, chain);
    host.run_doctor(token, &persona);
    token
}

#[cfg(test)]
mod tests {
    use super::super::app::Screen;
    use super::*;
    use crate::version::VERSION;

    fn rows(label: &str) -> StatusRows {
        vec![(label.to_string(), "ok".to_string())]
    }

    fn report(persona: &str) -> DoctorReport {
        use super::super::doctor::*;
        DoctorReport {
            persona: persona.to_string(),
            telegram: TelegramReport {
                healthy: true,
                listeners: 0,
                personas: Vec::new(),
            },
            phantomchat: PhantomchatReport {
                healthy: true,
                listeners: 0,
                personas: Vec::new(),
            },
            vault: VaultReport {
                healthy: true,
                personas: Vec::new(),
            },
            nightly: NightlyReport {
                last_run: None,
                last_status: None,
                errors: None,
                age_hours: None,
                health: NightlyHealth::Ok,
                detail: "nothing pending".to_string(),
                backlog: 0,
                oldest_pending: None,
            },
            memory_db: MemoryDbReport {
                path: "/tmp/pb-app-host/memory.sqlite".to_string(),
                healthy: true,
                detail: "ok".to_string(),
                bytes: 0,
                restore_points: 0,
                newest_good: None,
                unretired_drawers: Vec::new(),
            },
            service_logs: None,
            capture: CaptureReport {
                window_hours: 24,
                user_turns: 0,
                captures: 0,
                dry_day: false,
            },
            embeddings: EmbeddingsReport {
                provider: "none".to_string(),
                semantic_search: false,
            },
            update: UpdateReport {
                channel: "stable".to_string(),
                version: VERSION.to_string(),
            },
            systemd: None,
            timers: None,
            maintenance: None,
            default_persona: DefaultPersonaReport {
                resolved: persona.to_string(),
                provenance: "config".to_string(),
                exists: true,
                served: true,
                defect: None,
                mcp_servers: 0,
                mcp_error: None,
                mcp_elsewhere: Vec::new(),
                healthy: true,
                detail: "ok".to_string(),
            },
            harnesses: None,
            pi_extension: None,
            editor_connectors: None,
        }
    }

    /// A host that records every START call and holds sessions by token. It
    /// never answers on its own: the test delivers the [`HostAnswer`].
    #[derive(Default)]
    struct FakeHost {
        calls: Vec<String>,
        /// Held sessions: the open's token and the persona it belongs to.
        held: Vec<(u64, String)>,
        /// The chain hint each `gather_status` was called with.
        chains: Vec<Option<Vec<String>>>,
    }

    impl FakeHost {
        fn open_token(&self, persona: &str) -> u64 {
            let found: Vec<u64> = self
                .held
                .iter()
                .filter(|(_, p)| p == persona)
                .map(|(t, _)| *t)
                .collect();
            assert_eq!(found.len(), 1, "expected one open for {persona}: {found:?}");
            found[0]
        }
    }

    impl EffectsHost for FakeHost {
        fn open_session(&mut self, token: u64, persona: &str) {
            self.calls.push(format!("open:{token}:{persona}"));
            self.held.push((token, persona.to_string()));
        }

        fn close_session(&mut self, token: u64) {
            self.calls.push(format!("close:{token}"));
            self.held.retain(|(t, _)| *t != token);
        }

        fn gather_status(&mut self, token: u64, persona: &str, chain: Option<&[String]>) {
            self.calls.push(format!("status:{token}:{persona}"));
            self.chains.push(chain.map(|c| c.to_vec()));
        }

        fn probe_service(&mut self) {
            self.calls.push("probe".to_string());
        }

        fn run_doctor(&mut self, token: u64, persona: &str) {
            self.calls.push(format!("doctor:{token}:{persona}"));
        }
    }

    /// Sync and return the token of the single session open in the jobs.
    fn open_token(jobs: &[Job]) -> u64 {
        let opens: Vec<u64> = jobs
            .iter()
            .filter_map(|j| match j {
                Job::OpenSession { token, .. } => Some(*token),
                _ => None,
            })
            .collect();
        assert_eq!(opens.len(), 1, "expected one OpenSession: {jobs:?}");
        opens[0]
    }

    #[test]
    fn an_armed_chat_sync_starts_the_session_open_and_returns_at_once() {
        let mut e = AppEffects::new();
        let mut host = FakeHost::default();

        let jobs = e.sync(Screen::Chat, "alice", true);
        start_jobs(&jobs, &mut host);

        // Started, not awaited: nothing has landed in effects yet.
        assert_eq!(host.calls, vec!["open:1:alice"]);
        assert!(e.session_persona().is_none());

        let notices = apply_answer(
            &mut e,
            &mut host,
            HostAnswer::SessionOpened {
                token: 1,
                persona: "alice".to_string(),
                result: Ok(()),
            },
        );
        assert!(notices.is_empty());
        assert_eq!(e.session_persona(), Some("alice"));
        assert_eq!(host.open_token("alice"), 1);
    }

    #[test]
    fn an_unchanged_sync_starts_nothing() {
        let mut e = AppEffects::new();
        let mut host = FakeHost::default();
        let jobs = e.sync(Screen::Chat, "alice", true);
        start_jobs(&jobs, &mut host);
        host.calls.clear();

        assert!(e.sync(Screen::Chat, "alice", true).is_empty());
        assert!(host.calls.is_empty(), "got {:?}", host.calls);
    }

    #[test]
    fn switching_persona_closes_the_kept_session_by_token_and_opens_the_new_one() {
        let mut e = AppEffects::new();
        let mut host = FakeHost::default();
        let jobs = e.sync(Screen::Chat, "alice", true);
        start_jobs(&jobs, &mut host);
        let _ = apply_answer(
            &mut e,
            &mut host,
            HostAnswer::SessionOpened {
                token: 1,
                persona: "alice".to_string(),
                result: Ok(()),
            },
        );
        host.calls.clear();

        let jobs = e.sync(Screen::Chat, "bob", true);
        start_jobs(&jobs, &mut host);

        assert_eq!(host.calls, vec!["close:1", "open:2:bob"]);
        assert_eq!(host.held, vec![(2, "bob".to_string())]);
        assert!(e.session_persona().is_none());
    }

    #[test]
    fn a_late_cancelled_open_closes_only_its_own_session_not_the_kept_one() {
        // alice → bob → alice while the first open is still in flight: if the
        // THIRD open answers first and is kept, the first's late answer must
        // close its own session by token, not the kept alice session.
        let mut e = AppEffects::new();
        let mut host = FakeHost::default();
        let jobs = e.sync(Screen::Chat, "alice", true);
        let first = open_token(&jobs);
        start_jobs(&jobs, &mut host);
        // The persona moves bob → alice while the first open is in flight.
        let _ = e.sync(Screen::Chat, "bob", true);
        let jobs = e.sync(Screen::Chat, "alice", true);
        let third = open_token(&jobs);
        start_jobs(&jobs, &mut host);

        let notices = apply_answer(
            &mut e,
            &mut host,
            HostAnswer::SessionOpened {
                token: third,
                persona: "alice".to_string(),
                result: Ok(()),
            },
        );
        assert!(notices.is_empty());
        assert_eq!(e.session_persona(), Some("alice"));

        let notices = apply_answer(
            &mut e,
            &mut host,
            HostAnswer::SessionOpened {
                token: first,
                persona: "alice".to_string(),
                result: Ok(()),
            },
        );
        assert!(notices.is_empty());
        // Only the first open's session was closed; the kept one survives.
        assert_eq!(host.held, vec![(third, "alice".to_string())]);
        assert_eq!(e.session_persona(), Some("alice"));
    }

    #[test]
    fn a_failed_open_lands_the_notice_and_holds_no_session() {
        let mut e = AppEffects::new();
        let mut host = FakeHost::default();

        let jobs = e.sync(Screen::Chat, "alice", true);
        start_jobs(&jobs, &mut host);
        let notices = apply_answer(
            &mut e,
            &mut host,
            HostAnswer::SessionOpened {
                token: 1,
                persona: "alice".to_string(),
                result: Err("no harness".to_string()),
            },
        );

        assert_eq!(notices, vec!["could not open alice: no harness"]);
        assert!(e.session_persona().is_none());
        // Nothing was opened: no session to keep, and no close is asked for.
        assert_eq!(host.calls, vec!["open:1:alice"], "nothing to close");
    }

    #[test]
    fn an_open_cancelled_before_its_answer_arrives_is_closed_by_token() {
        let mut e = AppEffects::new();
        let mut host = FakeHost::default();
        let jobs = e.sync(Screen::Chat, "alice", true);
        let token = open_token(&jobs);
        start_jobs(&jobs, &mut host);
        // The persona moved on before the answer landed.
        let _ = e.sync(Screen::Chat, "bob", true);

        apply_answer(
            &mut e,
            &mut host,
            HostAnswer::SessionOpened {
                token,
                persona: "alice".to_string(),
                result: Ok(()),
            },
        );
        assert_eq!(host.calls, vec!["open:1:alice", "close:1"]);
        assert!(host.held.is_empty());
        assert!(e.session_persona().is_none());
    }

    #[test]
    fn a_current_open_is_kept_and_never_closed() {
        let mut e = AppEffects::new();
        let mut host = FakeHost::default();
        let jobs = e.sync(Screen::Chat, "alice", true);
        let token = open_token(&jobs);
        start_jobs(&jobs, &mut host);

        apply_answer(
            &mut e,
            &mut host,
            HostAnswer::SessionOpened {
                token,
                persona: "alice".to_string(),
                result: Ok(()),
            },
        );
        assert_eq!(host.calls, vec!["open:1:alice"]);
        assert_eq!(host.held, vec![(1, "alice".to_string())]);
        assert_eq!(e.session_persona(), Some("alice"));
    }

    #[test]
    fn the_settings_screen_starts_its_gather_and_lands_the_rows_on_the_answer() {
        let mut e = AppEffects::new();
        let mut host = FakeHost::default();

        let jobs = e.sync(Screen::Persona, "alice", false);
        start_jobs(&jobs, &mut host);
        assert_eq!(host.calls, vec!["status:1:alice"]);
        // The settings gather passes no chain hint — only the doctor run does.
        assert_eq!(host.chains, vec![None]);
        // Nothing landed while the probe is still out.
        assert!(e.detail_status().is_none());

        let notices = apply_answer(
            &mut e,
            &mut host,
            HostAnswer::StatusRows {
                token: 1,
                result: Ok(rows("phantom")),
            },
        );
        assert!(notices.is_empty());
        assert_eq!(e.detail_status(), Some(&rows("phantom")));
    }

    #[test]
    fn a_failed_settings_gather_leaves_the_cells_empty() {
        let mut e = AppEffects::new();
        let mut host = FakeHost::default();
        let jobs = e.sync(Screen::Persona, "alice", false);
        start_jobs(&jobs, &mut host);

        let notices = apply_answer(
            &mut e,
            &mut host,
            HostAnswer::StatusRows {
                token: 1,
                result: Err("probe timed out".to_string()),
            },
        );
        assert!(notices.is_empty());
        assert!(e.detail_status().is_none());
    }

    #[test]
    fn a_cancelled_settings_gather_ignores_its_late_answer() {
        let mut e = AppEffects::new();
        let mut host = FakeHost::default();
        let jobs = e.sync(Screen::Persona, "alice", false);
        let token = match &jobs[0] {
            Job::GatherDetail { token, .. } => *token,
            other => panic!("expected GatherDetail, got {other:?}"),
        };
        start_jobs(&jobs, &mut host);
        // Left the settings screen before the probe answered.
        let _ = e.sync(Screen::Dashboard, "alice", false);

        apply_answer(
            &mut e,
            &mut host,
            HostAnswer::StatusRows {
                token,
                result: Ok(rows("phantom")),
            },
        );
        assert!(e.detail_status().is_none());
    }

    #[test]
    fn the_service_probe_starts_once_on_a_screen_that_shows_it() {
        let mut e = AppEffects::new();
        let mut host = FakeHost::default();

        let jobs = e.sync(Screen::Dashboard, "alice", false);
        start_jobs(&jobs, &mut host);
        assert!(e.sync(Screen::Dashboard, "alice", false).is_empty());

        assert_eq!(host.calls, vec!["probe"]);
        apply_answer(&mut e, &mut host, HostAnswer::ServiceProbed(Some(true)));
        assert_eq!(e.service_active(), Some(true));
    }

    #[test]
    fn a_service_probe_that_cannot_say_leaves_the_badge_unset_and_does_not_repeat() {
        let mut e = AppEffects::new();
        let mut host = FakeHost::default();

        let jobs = e.sync(Screen::System, "alice", false);
        start_jobs(&jobs, &mut host);
        apply_answer(&mut e, &mut host, HostAnswer::ServiceProbed(None));
        assert!(e.sync(Screen::System, "alice", false).is_empty());

        assert_eq!(host.calls, vec!["probe"]);
        assert_eq!(e.service_active(), None);
    }

    #[test]
    fn a_chat_screen_never_probes_the_service() {
        let mut e = AppEffects::new();
        let mut host = FakeHost::default();

        let jobs = e.sync(Screen::Chat, "alice", false);
        start_jobs(&jobs, &mut host);

        assert!(!host.calls.iter().any(|c| c == "probe"), "{:?}", host.calls);
    }

    #[test]
    fn the_doctor_run_is_running_before_its_report_and_lands_report_then_probes() {
        let mut e = AppEffects::new();
        let mut host = FakeHost::default();

        let token = run_the_doctor(&mut e, None, "alice", None, &mut host);

        // The checks are started and nothing blocks: the screen can paint
        // `running checks...` before the report exists.
        assert_eq!(host.calls, vec!["doctor:1:alice"]);
        assert!(e.doctor_running());
        assert!(e.doctor_report().is_none());

        // The report lands on its own answer; the probes are STARTED after it,
        // in a separate request, and the screen is still running until they answer.
        let notices = apply_answer(
            &mut e,
            &mut host,
            HostAnswer::DoctorReport {
                token,
                result: Ok(Box::new(report("alice"))),
            },
        );
        assert!(notices.is_empty());
        assert_eq!(e.doctor_report().map(|r| r.persona.as_str()), Some("alice"));
        assert_eq!(host.calls, vec!["doctor:1:alice", "status:1:alice"]);
        assert!(e.doctor_running());
        assert!(e.doctor_status().is_none());

        // The probes' answer lands the rows and clears running (the finally).
        let notices = apply_answer(
            &mut e,
            &mut host,
            HostAnswer::StatusRows {
                token,
                result: Ok(rows("chain")),
            },
        );
        assert!(notices.is_empty());
        assert_eq!(e.doctor_status(), Some(&rows("chain")));
        assert!(!e.doctor_running());
    }

    #[test]
    fn a_failed_doctor_run_lands_the_notice_and_skips_the_probes() {
        let mut e = AppEffects::new();
        let mut host = FakeHost::default();

        let token = run_the_doctor(&mut e, None, "alice", None, &mut host);
        let notices = apply_answer(
            &mut e,
            &mut host,
            HostAnswer::DoctorReport {
                token,
                result: Err("boom".to_string()),
            },
        );

        assert_eq!(notices, vec!["doctor failed: boom"]);
        // The probes reach the network; a failed run never starts them.
        assert_eq!(host.calls, vec!["doctor:1:alice"]);
        assert!(e.doctor_report().is_none());
        assert!(e.doctor_status().is_none());
        assert!(!e.doctor_running());
    }

    #[test]
    fn a_failing_status_probe_never_costs_the_report() {
        let mut e = AppEffects::new();
        let mut host = FakeHost::default();

        let token = run_the_doctor(&mut e, None, "alice", None, &mut host);
        apply_answer(
            &mut e,
            &mut host,
            HostAnswer::DoctorReport {
                token,
                result: Ok(Box::new(report("alice"))),
            },
        );
        let notices = apply_answer(
            &mut e,
            &mut host,
            HostAnswer::StatusRows {
                token,
                result: Err("deadline".to_string()),
            },
        );

        assert!(notices.is_empty());
        assert_eq!(e.doctor_report().map(|r| r.persona.as_str()), Some("alice"));
        assert!(e.doctor_status().is_none());
        assert!(!e.doctor_running());
    }

    #[test]
    fn the_doctor_run_targets_the_persona_it_was_given() {
        let mut e = AppEffects::new();
        let mut host = FakeHost::default();

        let token = run_the_doctor(&mut e, Some("bob"), "alice", None, &mut host);
        apply_answer(
            &mut e,
            &mut host,
            HostAnswer::DoctorReport {
                token,
                result: Ok(Box::new(report("bob"))),
            },
        );

        assert_eq!(host.calls, vec!["doctor:1:bob", "status:1:bob"]);
        assert_eq!(e.doctor_report().map(|r| r.persona.as_str()), Some("bob"));
    }

    #[test]
    fn the_doctor_run_passes_the_snapshot_chain_hint_to_the_status_gather() {
        let mut e = AppEffects::new();
        let mut host = FakeHost::default();
        let chain = vec!["rig".to_string(), "claude".to_string()];

        let token = run_the_doctor(&mut e, None, "alice", Some(&chain), &mut host);
        apply_answer(
            &mut e,
            &mut host,
            HostAnswer::DoctorReport {
                token,
                result: Ok(Box::new(report("alice"))),
            },
        );

        assert_eq!(host.chains, vec![Some(chain)]);
    }

    #[test]
    fn a_superseded_doctor_run_ignores_its_late_answers() {
        let mut e = AppEffects::new();
        let mut host = FakeHost::default();
        let first = run_the_doctor(&mut e, None, "alice", None, &mut host);
        let second = run_the_doctor(&mut e, None, "alice", None, &mut host);

        // The first run's report lands after the second started: ignored,
        // and it never starts its probes.
        let notices = apply_answer(
            &mut e,
            &mut host,
            HostAnswer::DoctorReport {
                token: first,
                result: Ok(Box::new(report("alice"))),
            },
        );
        assert!(notices.is_empty());
        assert!(e.doctor_report().is_none());
        assert_eq!(
            host.calls,
            vec!["doctor:1:alice", "doctor:2:alice"],
            "no probes for the superseded run"
        );
        assert!(e.doctor_running());

        // The second run's answers land normally.
        apply_answer(
            &mut e,
            &mut host,
            HostAnswer::DoctorReport {
                token: second,
                result: Ok(Box::new(report("bob"))),
            },
        );
        apply_answer(
            &mut e,
            &mut host,
            HostAnswer::StatusRows {
                token: second,
                result: Ok(rows("chain")),
            },
        );
        assert_eq!(e.doctor_report().map(|r| r.persona.as_str()), Some("bob"));
        assert_eq!(e.doctor_status(), Some(&rows("chain")));
        assert!(!e.doctor_running());
    }
}

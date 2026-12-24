//! Who actually RUNS the app's background effects (`src/tui/App.tsx`, R8b).
//!
//! [`super::app_effects`] decides WHICH job to start and what an answer means;
//! [`super::app_shell`] calls `sync_effects` and hands the [`Job`]s out. This
//! module is the other end of that hand-off: the host operations the jobs
//! name — open / close the chat session, gather the settings reading, probe
//! the service, run the doctor — behind one trait, so the executor is
//! testable without a real session, network probe or filesystem.
//!
//! Like the effects module, nothing here owns a terminal or a thread. The
//! caller runs [`pump`] whenever the shell's inputs may have moved (and after
//! any screen change), applies each [`Job`] to its host, and every answer is
//! fed back through the [`AppEffects`] callbacks that own the state.
//!
//! The doctor run is the one effect a KEY starts rather than a dependency: the
//! Dashboard's `d` row and the Doctor screen's rerun both call
//! [`run_the_doctor`], which runs the checks read-only and then the live
//! `/status` probes alongside them — the same order and guards as
//! `runTheDoctor` in the TS.

use super::app::Screen;
use super::app_effects::{AppEffects, DoctorRun, Job, Opened};
use super::doctor::DoctorReport;
use super::status::StatusRows;

/// The host operations the app's effects ask for — the `props.openSession`,
/// `gatherStatus`, `probeServiceActive` and `runDoctor` seams of `App.tsx`.
///
/// `&mut self` because the host owns the session it opens: `open_session`
/// takes it and `close_session` gives it back. A host that holds no session
/// for `persona` (already closed, or a cancelled open that never reached it)
/// treats `close_session` as a no-op — the TS cleanup `opened?.close()` does
/// exactly the same.
pub trait EffectsHost {
    /// `openChat({config, persona, workingDir, stderr})`: open and hold the
    /// chat session for `persona`. `Err` is the message the notice carries
    /// (`could not open <persona>: <message>`).
    fn open_session(&mut self, persona: &str) -> Result<(), String>;

    /// `chat.close()`: drop the session held for `persona`.
    fn close_session(&mut self, persona: &str);

    /// `gatherStatus({persona, chain})`: the live `/status` rows. `chain` is
    /// the host snapshot's chain hint — passed by the doctor run, `None` from
    /// the settings screen, exactly as the TS passes it.
    fn gather_status(
        &mut self,
        persona: &str,
        chain: Option<&[String]>,
    ) -> Result<StatusRows, String>;

    /// `probeServiceActive()`: `None` when the probe cannot say.
    fn probe_service(&mut self) -> Option<bool>;

    /// `runDoctor({persona, json: true, repair: false})`: the checks, read-only
    /// — opening a health screen must not repair anything behind the user's
    /// back. `Err` is the failure message (`doctor failed: <message>`).
    fn run_doctor(&mut self, persona: &str) -> Result<DoctorReport, String>;
}

/// Apply the answer of a session that just finished opening: keep it, or
/// close it when the effect that asked for it was cancelled while it opened
/// (`if (cancelled) await chat.close()`).
///
/// [`pump`] answers its own opens synchronously, so the cancelled case only
/// arrives from a driver that runs the open off the loop — it calls this when
/// the answer lands, with the token the [`Job::OpenSession`] carried.
pub fn session_opened(
    effects: &mut AppEffects,
    host: &mut dyn EffectsHost,
    token: u64,
    persona: &str,
) -> Opened {
    let opened = effects.session_opened(token, persona);
    if opened == Opened::Close {
        host.close_session(persona);
    }
    opened
}

/// One sync: run every effect whose dependencies moved against `host`, and
/// return the notices the app must show (a session that could not open, in
/// the order the jobs ran). Unchanged inputs start nothing and return none.
///
/// The answers are applied here, so the caller only has to re-render: the
/// session persona, the settings rows, the service badge all land in
/// `effects` before this returns.
pub fn pump(
    effects: &mut AppEffects,
    screen: Screen,
    persona: &str,
    chat_armed: bool,
    host: &mut dyn EffectsHost,
) -> Vec<String> {
    let jobs = effects.sync(screen, persona, chat_armed);
    let mut notices: Vec<String> = Vec::new();

    for job in jobs {
        match job {
            Job::CloseSession { persona } => host.close_session(&persona),
            Job::OpenSession { token, persona } => match host.open_session(&persona) {
                Ok(()) => {
                    session_opened(effects, host, token, &persona);
                }
                Err(message) => {
                    // A session that cannot open must SAY so and stay
                    // quittable — never sitting on "opening …" forever.
                    if let Some(notice) = effects.session_failed(token, &persona, &message) {
                        notices.push(notice);
                    }
                }
            },
            Job::GatherDetail { token, persona } => {
                match host.gather_status(&persona, None) {
                    Ok(rows) => effects.detail_result(token, rows),
                    // Leave the cells at `…`: a failed probe must not blank the
                    // screen.
                    Err(_) => effects.detail_failed(token),
                }
            }
            Job::ProbeService => {
                let active = host.probe_service();
                effects.service_probed(active);
            }
        }
    }

    notices
}

/// `runTheDoctor(who)`: the checks first, then the live `/status` probes
/// alongside them. Returns the `doctor failed: …` notice when the run failed;
/// the report, the rows and the running flag land in `effects`.
///
/// The probes are gathered SECOND and guarded separately: they reach the
/// network, so a slow or failing probe must never cost the user the report
/// that already succeeded. A run that FAILED never reaches them at all — the
/// previous rows stay as they were, as the TS `try`/`catch` leaves them.
pub fn run_the_doctor(
    effects: &mut AppEffects,
    who: Option<&str>,
    persona_name: &str,
    chain: Option<&[String]>,
    host: &mut dyn EffectsHost,
) -> Option<String> {
    let DoctorRun { persona } = effects.start_doctor(who, persona_name);
    let notice = match host.run_doctor(&persona) {
        Ok(report) => {
            let _ = effects.set_doctor_report(Ok(report));
            match host.gather_status(&persona, chain) {
                Ok(rows) => effects.set_doctor_status(Some(rows)),
                Err(_) => effects.set_doctor_status(None),
            }
            None
        }
        Err(message) => effects.set_doctor_report(Err(message)),
    };
    // The `finally`: whatever happened, the screen stops reading as running.
    effects.doctor_done();
    notice
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::version::VERSION;
    use std::collections::VecDeque;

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

    /// A host that records every call and answers from its queues.
    #[derive(Default)]
    struct FakeHost {
        calls: Vec<String>,
        /// Answers for successive `open_session` calls; empty means success.
        open_results: VecDeque<Result<(), String>>,
        status_results: VecDeque<Result<StatusRows, String>>,
        status_chains: Vec<Option<Vec<String>>>,
        service: Option<bool>,
        doctor: Option<Result<DoctorReport, String>>,
        /// Whether `open_session` is currently holding a session.
        held: Option<String>,
    }

    impl FakeHost {
        fn status(mut self, result: Result<StatusRows, String>) -> Self {
            self.status_results.push_back(result);
            self
        }

        fn open(mut self, result: Result<(), String>) -> Self {
            self.open_results.push_back(result);
            self
        }

        fn service(mut self, active: Option<bool>) -> Self {
            self.service = active;
            self
        }

        fn doctor(mut self, result: Result<DoctorReport, String>) -> Self {
            self.doctor = Some(result);
            self
        }
    }

    impl EffectsHost for FakeHost {
        fn open_session(&mut self, persona: &str) -> Result<(), String> {
            self.calls.push(format!("open:{persona}"));
            match self.open_results.pop_front().unwrap_or(Ok(())) {
                Ok(()) => {
                    self.held = Some(persona.to_string());
                    Ok(())
                }
                Err(message) => Err(message),
            }
        }

        fn close_session(&mut self, persona: &str) {
            self.calls.push(format!("close:{persona}"));
            if self.held.as_deref() == Some(persona) {
                self.held = None;
            }
        }

        fn gather_status(
            &mut self,
            persona: &str,
            chain: Option<&[String]>,
        ) -> Result<StatusRows, String> {
            self.calls.push(format!("status:{persona}"));
            self.status_chains.push(chain.map(|c| c.to_vec()));
            self.status_results
                .pop_front()
                .unwrap_or_else(|| Ok(rows("phantom")))
        }

        fn probe_service(&mut self) -> Option<bool> {
            self.calls.push("probe".to_string());
            self.service
        }

        fn run_doctor(&mut self, persona: &str) -> Result<DoctorReport, String> {
            self.calls.push(format!("doctor:{persona}"));
            self.doctor.clone().unwrap_or_else(|| Ok(report(persona)))
        }
    }

    #[test]
    fn an_armed_chat_sync_opens_the_session_on_the_host() {
        let mut e = AppEffects::new();
        let mut host = FakeHost::default();

        let notices = pump(&mut e, Screen::Chat, "alice", true, &mut host);

        assert!(notices.is_empty());
        assert_eq!(host.calls, vec!["open:alice"]);
        assert_eq!(host.held.as_deref(), Some("alice"));
        assert_eq!(e.session_persona(), Some("alice"));
    }

    #[test]
    fn an_unchanged_pump_starts_nothing() {
        let mut e = AppEffects::new();
        let mut host = FakeHost::default();
        pump(&mut e, Screen::Chat, "alice", true, &mut host);
        host.calls.clear();

        assert!(pump(&mut e, Screen::Chat, "alice", true, &mut host).is_empty());
        assert!(host.calls.is_empty(), "got {:?}", host.calls);
    }

    #[test]
    fn switching_persona_closes_the_previous_session_and_opens_the_new_one() {
        let mut e = AppEffects::new();
        let mut host = FakeHost::default();
        pump(&mut e, Screen::Chat, "alice", true, &mut host);
        host.calls.clear();

        pump(&mut e, Screen::Chat, "bob", true, &mut host);

        assert_eq!(host.calls, vec!["close:alice", "open:bob"]);
        assert_eq!(host.held.as_deref(), Some("bob"));
        assert_eq!(e.session_persona(), Some("bob"));
    }

    #[test]
    fn a_failed_open_lands_the_notice_and_holds_no_session() {
        let mut e = AppEffects::new();
        let mut host = FakeHost::default().open(Err("no harness".to_string()));

        let notices = pump(&mut e, Screen::Chat, "alice", true, &mut host);

        assert_eq!(notices, vec!["could not open alice: no harness"]);
        assert!(e.session_persona().is_none());
        assert!(host.held.is_none());
    }

    #[test]
    fn an_open_cancelled_before_its_answer_arrives_is_closed_again() {
        // The driver ran the open off the loop: a persona change cancelled the
        // effect while it was still in flight, so the answer arrives stale.
        let mut e = AppEffects::new();
        let mut host = FakeHost::default();
        let jobs = e.sync(Screen::Chat, "alice", true);
        let token = match &jobs[0] {
            Job::OpenSession { token, .. } => *token,
            other => panic!("expected OpenSession, got {other:?}"),
        };
        // The persona moved on before the answer landed.
        let _ = e.sync(Screen::Chat, "bob", true);

        assert_eq!(
            session_opened(&mut e, &mut host, token, "alice"),
            Opened::Close
        );
        assert_eq!(host.calls, vec!["close:alice"]);
        assert!(host.held.is_none());
        assert!(e.session_persona().is_none());
    }

    #[test]
    fn a_current_open_is_kept_and_never_closed() {
        let mut e = AppEffects::new();
        let mut host = FakeHost::default();
        let jobs = e.sync(Screen::Chat, "alice", true);
        let token = match &jobs[0] {
            Job::OpenSession { token, .. } => *token,
            other => panic!("expected OpenSession, got {other:?}"),
        };

        assert_eq!(
            session_opened(&mut e, &mut host, token, "alice"),
            Opened::Keep
        );
        assert!(host.calls.is_empty());
        assert_eq!(e.session_persona(), Some("alice"));
    }

    #[test]
    fn the_settings_screen_gathers_its_rows_and_lands_them() {
        let mut e = AppEffects::new();
        let mut host = FakeHost::default().status(Ok(rows("phantom")));

        let notices = pump(&mut e, Screen::Persona, "alice", false, &mut host);

        assert!(notices.is_empty());
        assert_eq!(host.calls, vec!["status:alice"]);
        // The settings gather passes no chain hint — only the doctor run does.
        assert_eq!(host.status_chains, vec![None]);
        assert_eq!(e.detail_status(), Some(&rows("phantom")));
    }

    #[test]
    fn a_failed_settings_gather_leaves_the_cells_empty() {
        let mut e = AppEffects::new();
        let mut host = FakeHost::default().status(Err("probe timed out".to_string()));

        assert!(pump(&mut e, Screen::Persona, "alice", false, &mut host).is_empty());
        assert!(e.detail_status().is_none());
    }

    #[test]
    fn the_service_probe_runs_once_on_a_screen_that_shows_it() {
        let mut e = AppEffects::new();
        let mut host = FakeHost::default().service(Some(true));

        pump(&mut e, Screen::Dashboard, "alice", false, &mut host);
        pump(&mut e, Screen::Dashboard, "alice", false, &mut host);

        assert_eq!(host.calls, vec!["probe"]);
        assert_eq!(e.service_active(), Some(true));
    }

    #[test]
    fn a_service_probe_that_cannot_say_leaves_the_badge_unset_and_does_not_repeat() {
        let mut e = AppEffects::new();
        let mut host = FakeHost::default().service(None);

        pump(&mut e, Screen::System, "alice", false, &mut host);
        pump(&mut e, Screen::System, "alice", false, &mut host);

        assert_eq!(host.calls, vec!["probe"]);
        assert_eq!(e.service_active(), None);
    }

    #[test]
    fn a_chat_screen_never_probes_the_service() {
        let mut e = AppEffects::new();
        let mut host = FakeHost::default().service(Some(true));

        pump(&mut e, Screen::Chat, "alice", false, &mut host);

        assert!(!host.calls.iter().any(|c| c == "probe"), "{:?}", host.calls);
    }

    #[test]
    fn the_doctor_run_lands_the_report_and_the_status_rows() {
        let mut e = AppEffects::new();
        let mut host = FakeHost::default().status(Ok(rows("chain")));

        let notice = run_the_doctor(&mut e, None, "alice", None, &mut host);

        assert!(notice.is_none());
        assert_eq!(host.calls, vec!["doctor:alice", "status:alice"]);
        assert_eq!(e.doctor_report().map(|r| r.persona.as_str()), Some("alice"));
        assert_eq!(e.doctor_status(), Some(&rows("chain")));
        assert!(!e.doctor_running());
    }

    #[test]
    fn a_failed_doctor_run_lands_the_notice_and_skips_the_probes() {
        let mut e = AppEffects::new();
        let mut host = FakeHost::default().doctor(Err("boom".to_string()));

        let notice = run_the_doctor(&mut e, None, "alice", None, &mut host);

        assert_eq!(notice.as_deref(), Some("doctor failed: boom"));
        // The probes reach the network; a failed run never starts them.
        assert_eq!(host.calls, vec!["doctor:alice"]);
        assert!(e.doctor_report().is_none());
        assert!(e.doctor_status().is_none());
        assert!(!e.doctor_running());
    }

    #[test]
    fn a_failing_status_probe_never_costs_the_report() {
        let mut e = AppEffects::new();
        let mut host = FakeHost::default().status(Err("deadline".to_string()));

        let notice = run_the_doctor(&mut e, None, "alice", None, &mut host);

        assert!(notice.is_none());
        assert_eq!(e.doctor_report().map(|r| r.persona.as_str()), Some("alice"));
        assert!(e.doctor_status().is_none());
        assert!(!e.doctor_running());
    }

    #[test]
    fn the_doctor_run_targets_the_persona_it_was_given() {
        let mut e = AppEffects::new();
        let mut host = FakeHost::default();

        run_the_doctor(&mut e, Some("bob"), "alice", None, &mut host);

        assert_eq!(host.calls, vec!["doctor:bob", "status:bob"]);
        assert_eq!(e.doctor_report().map(|r| r.persona.as_str()), Some("bob"));
    }

    #[test]
    fn the_doctor_run_passes_the_snapshot_chain_hint_to_the_status_gather() {
        let mut e = AppEffects::new();
        let mut host = FakeHost::default();
        let chain = vec!["rig".to_string(), "claude".to_string()];

        run_the_doctor(&mut e, None, "alice", Some(&chain), &mut host);

        assert_eq!(host.status_chains, vec![Some(chain)]);
    }
}

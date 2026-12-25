//! The app's background effects (`src/tui/App.tsx`), R8b.
//!
//! The router ([`super::app::Router`]) owns what the app SHOWS. This module
//! owns what the app STARTS, STOPS and KEEPS in the background while it is
//! shown: the three `useEffect`s in `App.tsx` plus the refresh / doctor
//! callbacks that feed them.
//!
//! Like React, an effect runs when its dependencies CHANGE, and its cleanup
//! runs first when they change again. The dep tuples are kept here so the host
//! only has to call [`AppEffects::sync`] whenever any input moved — a call
//! with unchanged inputs is a no-op, never a duplicate job.
//!
//! The jobs themselves (opening a session, the `/status` probes, the service
//! probe) are the host's: this module decides WHICH one to start and WHAT to
//! do with what comes back. A job that was cancelled by a later dependency
//! change is recognised by its token: its answer is ignored — except for a
//! session, which must be closed because nothing else holds it.
//!
//! Deliberately pure: no terminal, no fs, no threads.

use super::app::Screen;
use super::doctor::DoctorReport;
use super::status::StatusRows;

/// A background job the host is asked to start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Job {
    /// The cleanup of a previous session effect: the session that open `token`
    /// produced is closed (`opened?.close()`), because the persona or the
    /// latch moved on. Identified by the open's token, never by persona name:
    /// a late cancelled open must close ITS session, not the one a newer
    /// open for the same persona kept (alice -> bob -> alice).
    CloseSession { token: u64, persona: String },
    /// `openChat` for the armed persona. Answer with
    /// [`AppEffects::session_opened`] or [`AppEffects::session_failed`].
    OpenSession { token: u64, persona: String },
    /// `gatherStatus` for the settings screen's live reading. Answer with
    /// [`AppEffects::detail_result`] or [`AppEffects::detail_failed`].
    GatherDetail { token: u64, persona: String },
    /// `probeServiceActive` — the dashboard / system badge. Answer with
    /// [`AppEffects::service_probed`].
    ProbeService,
}

/// What the host does with a session that just finished opening: keep it, or
/// close it because the effect that asked for it was cancelled while it
/// opened (`if (cancelled) await chat.close()`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Opened {
    Keep,
    Close,
}

/// The doctor run a call to [`AppEffects::start_doctor`] started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorRun {
    /// The persona the checks run for (`who ?? personaName`).
    pub persona: String,
    /// The run's token: every answer to it carries it, so a superseded run's
    /// answer is recognised and ignored.
    pub token: u64,
}

/// The three effects and the state they land in.
#[derive(Debug, Clone, Default)]
pub struct AppEffects {
    // --- the chat-session effect: deps [personaName, chatArmed] ------------
    session_deps: Option<(String, bool)>,
    /// The session the app holds, once one opened and was kept: the open's
    /// token and the persona it belongs to.
    session: Option<(u64, String)>,
    /// The token of the open still in flight; None when none is current.
    open_pending: Option<u64>,

    // --- the settings-reading effect: deps [screen, personaName, nonce] ----
    detail_deps: Option<(Screen, String, u64)>,
    detail_nonce: u64,
    detail_pending: Option<u64>,
    detail_status: Option<StatusRows>,

    // --- the service probe: deps [screen, serviceActive] -------------------
    service_deps: Option<(Screen, Option<bool>)>,
    service_active: Option<bool>,

    // --- the doctor screen -------------------------------------------------
    doctor_running: bool,
    /// The token of the run in flight; answers carrying another token belong
    /// to a superseded run and are ignored.
    doctor_token: Option<u64>,
    /// What the run's live probes gather for (`gatherStatus({persona, chain})`).
    doctor_persona: Option<String>,
    doctor_chain: Option<Vec<String>>,
    doctor_report: Option<DoctorReport>,
    doctor_status: Option<StatusRows>,

    next_token: u64,
}

impl AppEffects {
    pub fn new() -> Self {
        Self::default()
    }

    fn take_token(&mut self) -> u64 {
        self.next_token += 1;
        self.next_token
    }

    /// Run every effect whose dependencies moved, and return the jobs the
    /// host must start. Call it with the current app state whenever a render
    /// would happen; unchanged inputs return no jobs.
    pub fn sync(&mut self, screen: Screen, persona: &str, chat_armed: bool) -> Vec<Job> {
        let mut jobs: Vec<Job> = Vec::new();

        // The chat-session effect: one session per persona, opened once when
        // chat is first armed and reopened only when the persona changes.
        if self.session_deps.as_ref() != Some(&(persona.to_string(), chat_armed)) {
            // Cleanup: a session the previous run opened is closed.
            if let Some((token, held)) = self.session.take() {
                jobs.push(Job::CloseSession {
                    token,
                    persona: held,
                });
            }
            // An open still in flight stops being current: its answer will
            // come back to a stale token and be closed by [`Opened::Close`].
            self.open_pending = None;
            self.session_deps = Some((persona.to_string(), chat_armed));
            if chat_armed && !persona.is_empty() {
                let token = self.take_token();
                self.open_pending = Some(token);
                jobs.push(Job::OpenSession {
                    token,
                    persona: persona.to_string(),
                });
            }
        }

        // The settings screen's live reading: gathered when the screen opens
        // on a persona (or after a refresh), re-gathered on every change of
        // persona or nonce, and cancelled by any dep change.
        if self.detail_deps.as_ref() != Some(&(screen, persona.to_string(), self.detail_nonce)) {
            self.detail_pending = None;
            self.detail_deps = Some((screen, persona.to_string(), self.detail_nonce));
            if screen == Screen::Persona {
                // The cells read `…` until the reading lands.
                self.detail_status = None;
                let token = self.take_token();
                self.detail_pending = Some(token);
                jobs.push(Job::GatherDetail {
                    token,
                    persona: persona.to_string(),
                });
            }
        }

        // The service state: probed once, and only once the screen that
        // SHOWS it is open — at mount it cost a subprocess nobody was
        // looking at.
        let service_deps = (screen, self.service_active);
        if self.service_deps != Some(service_deps) {
            self.service_deps = Some(service_deps);
            if matches!(screen, Screen::Dashboard | Screen::System) && self.service_active.is_none()
            {
                jobs.push(Job::ProbeService);
            }
        }

        jobs
    }

    /// A session finished opening for `token`. Keep it, or close it when the
    /// effect that asked for it has since been cancelled.
    pub fn session_opened(&mut self, token: u64, persona: &str) -> Opened {
        if self.open_pending == Some(token) {
            self.open_pending = None;
            self.session = Some((token, persona.to_string()));
            Opened::Keep
        } else {
            Opened::Close
        }
    }

    /// A session that could not open: the notice the app shows
    /// (`could not open <persona>: <message>`), or None when the effect that
    /// asked for it was already cancelled.
    pub fn session_failed(&mut self, token: u64, persona: &str, message: &str) -> Option<String> {
        if self.open_pending == Some(token) {
            self.open_pending = None;
            Some(format!("could not open {persona}: {message}"))
        } else {
            None
        }
    }

    /// The settings screen's reading landed. Ignored when a later dependency
    /// change cancelled the gather.
    pub fn detail_result(&mut self, token: u64, rows: StatusRows) {
        if self.detail_pending == Some(token) {
            self.detail_pending = None;
            self.detail_status = Some(rows);
        }
    }

    /// The reading failed: the cells stay at `…`; a failed probe must not
    /// blank the screen.
    pub fn detail_failed(&mut self, token: u64) {
        if self.detail_pending == Some(token) {
            self.detail_pending = None;
        }
    }

    /// The service probe answered. `None` is a probe that could not say,
    /// which leaves the badge unset rather than lying about it.
    pub fn service_probed(&mut self, active: Option<bool>) {
        if active.is_some() {
            self.service_active = active;
        }
    }

    /// `refresh()`: the caller reloads the host snapshot, and the bump here
    /// re-gathers the settings reading on the next [`sync`](Self::sync) — a
    /// free no-op when the settings screen is not open.
    pub fn refresh(&mut self) -> u64 {
        self.detail_nonce += 1;
        self.detail_nonce
    }

    /// `runTheDoctor(who)`: start the checks for `who`, defaulting to the
    /// open persona, with the snapshot's `chain` hint for the live probes that
    /// follow. The screen reads `running` while they run.
    pub fn start_doctor(
        &mut self,
        who: Option<&str>,
        persona_name: &str,
        chain: Option<&[String]>,
    ) -> DoctorRun {
        let persona = who.unwrap_or(persona_name).to_string();
        let token = self.take_token();
        self.doctor_token = Some(token);
        self.doctor_persona = Some(persona.clone());
        self.doctor_chain = chain.map(|c| c.to_vec());
        self.doctor_running = true;
        DoctorRun { persona, token }
    }

    /// The dashboard's `onDoctor`: a stale report from a previous run must
    /// not flash as THIS persona's, so both the report and the rows are
    /// cleared before the run starts. The doctor screen's own rerun does NOT
    /// clear — it keeps the old report while the checks run.
    pub fn clear_doctor(&mut self) {
        self.doctor_report = None;
        self.doctor_status = None;
    }

    /// The report `runDoctor` produced for `token`: `Ok` lands as the screen's
    /// report, `Err` is the notice (`doctor failed: <message>`) and leaves the
    /// previous report alone. An answer carrying a superseded run's token is
    /// ignored.
    pub fn set_doctor_report(
        &mut self,
        token: u64,
        report: Result<DoctorReport, String>,
    ) -> Option<String> {
        if self.doctor_token != Some(token) {
            return None;
        }
        match report {
            Ok(report) => {
                self.doctor_report = Some(report);
                None
            }
            Err(message) => Some(format!("doctor failed: {message}")),
        }
    }

    /// The live `/status` probes, gathered SECOND and guarded separately: a
    /// slow or failing probe clears the rows and never costs the report that
    /// already succeeded. Only the live run's token lands.
    pub fn set_doctor_status(&mut self, token: u64, rows: Option<StatusRows>) {
        if self.doctor_token == Some(token) {
            self.doctor_status = rows;
        }
    }

    /// The `finally`: the screen is no longer running the checks. Only the
    /// live run's token clears the flag.
    pub fn doctor_done(&mut self, token: u64) {
        if self.doctor_token == Some(token) {
            self.doctor_token = None;
            self.doctor_running = false;
        }
    }

    pub fn session_persona(&self) -> Option<&str> {
        self.session.as_ref().map(|(_, p)| p.as_str())
    }

    /// The session the app holds: the token of the open that made it and the
    /// persona it belongs to (`session` in `App.tsx`, kept as the pair so a
    /// host can find the exact object it opened).
    pub fn session(&self) -> Option<(u64, &str)> {
        self.session.as_ref().map(|(token, p)| (*token, p.as_str()))
    }

    pub fn detail_status(&self) -> Option<&StatusRows> {
        self.detail_status.as_ref()
    }

    pub fn detail_nonce(&self) -> u64 {
        self.detail_nonce
    }

    pub fn service_active(&self) -> Option<bool> {
        self.service_active
    }

    pub fn doctor_running(&self) -> bool {
        self.doctor_running
    }

    pub fn doctor_report(&self) -> Option<&DoctorReport> {
        self.doctor_report.as_ref()
    }

    pub fn doctor_status(&self) -> Option<&StatusRows> {
        self.doctor_status.as_ref()
    }

    /// The token of the doctor run in flight, when one is.
    pub fn doctor_token(&self) -> Option<u64> {
        self.doctor_token
    }

    /// What the run's live probes gather for — the target persona and the
    /// snapshot's chain hint — while `token` is the live run.
    pub fn doctor_probe_input(&self, token: u64) -> Option<(String, Option<Vec<String>>)> {
        if self.doctor_token == Some(token) {
            Some((
                self.doctor_persona.clone().unwrap_or_default(),
                self.doctor_chain.clone(),
            ))
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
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
                path: "/tmp/pb-app-effects/memory.sqlite".to_string(),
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

    // -----------------------------------------------------------------------
    // The chat-session effect
    // -----------------------------------------------------------------------

    #[test]
    fn an_armed_start_opens_the_launch_personas_session() {
        let mut e = AppEffects::new();
        let jobs = e.sync(Screen::Chat, "alice", true);
        assert_eq!(jobs.len(), 1);
        match &jobs[0] {
            Job::OpenSession { persona, .. } => assert_eq!(persona, "alice"),
            other => panic!("expected OpenSession, got {other:?}"),
        }
    }

    #[test]
    fn an_unarmed_start_opens_nothing() {
        let mut e = AppEffects::new();
        assert!(e.sync(Screen::Wizard, "alice", false).is_empty());
        assert!(e.session_persona().is_none());
    }

    #[test]
    fn no_persona_name_opens_nothing() {
        let mut e = AppEffects::new();
        assert!(e.sync(Screen::Chat, "", true).is_empty());
    }

    #[test]
    fn an_unchanged_sync_does_not_reopen_the_session() {
        let mut e = AppEffects::new();
        let first = e.sync(Screen::Chat, "alice", true);
        let token = match &first[0] {
            Job::OpenSession { token, .. } => *token,
            other => panic!("expected OpenSession, got {other:?}"),
        };
        assert_eq!(e.session_opened(token, "alice"), Opened::Keep);
        // Any number of renders with the same inputs start nothing.
        assert!(e.sync(Screen::Chat, "alice", true).is_empty());
        assert!(e.sync(Screen::Chat, "alice", true).is_empty());
        assert_eq!(e.session_persona(), Some("alice"));
    }

    #[test]
    fn switching_persona_closes_the_previous_session_and_opens_the_new_one() {
        let mut e = AppEffects::new();
        let token = first_open(&mut e, "alice");
        e.session_opened(token, "alice");
        let jobs = e.sync(Screen::Chat, "bob", true);
        assert_eq!(
            jobs,
            vec![
                Job::CloseSession {
                    token: 1,
                    persona: "alice".to_string()
                },
                Job::OpenSession {
                    token: 2,
                    persona: "bob".to_string()
                },
            ]
        );
        assert!(e.session_persona().is_none());
        assert_eq!(e.session_opened(2, "bob"), Opened::Keep);
        assert_eq!(e.session_persona(), Some("bob"));
    }

    #[test]
    fn a_session_that_opened_after_a_switch_is_told_to_close() {
        let mut e = AppEffects::new();
        let stale = first_open(&mut e, "alice");
        // The persona moves before alice's session finishes opening.
        let _ = e.sync(Screen::Chat, "bob", true);
        match e.session_opened(stale, "alice") {
            Opened::Close => {}
            Opened::Keep => panic!("a cancelled open must be closed, not kept"),
        }
        assert!(e.session_persona().is_none());
    }

    #[test]
    fn a_failure_names_the_persona_and_only_lands_while_current() {
        let mut e = AppEffects::new();
        let stale = open_token(&e.sync(Screen::Chat, "alice", true));
        // The persona moves while alice is still opening.
        let fresh = open_token(&e.sync(Screen::Chat, "bob", true));
        assert_eq!(e.session_failed(stale, "alice", "no harness"), None);
        assert_eq!(
            e.session_failed(fresh, "bob", "no harness").as_deref(),
            Some("could not open bob: no harness")
        );
        // The failed open is no longer pending: another answer is ignored.
        assert_eq!(e.session_opened(fresh, "bob"), Opened::Close);
        assert!(e.session_persona().is_none());
    }

    fn first_open(e: &mut AppEffects, persona: &str) -> u64 {
        open_token(&e.sync(Screen::Chat, persona, true))
    }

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

    // -----------------------------------------------------------------------
    // The settings-reading effect
    // -----------------------------------------------------------------------

    #[test]
    fn the_settings_screen_gathers_its_reading_once() {
        let mut e = AppEffects::new();
        let jobs = e.sync(Screen::Persona, "alice", false);
        assert_eq!(jobs.len(), 1);
        let token = match &jobs[0] {
            Job::GatherDetail { token, persona } => {
                assert_eq!(persona, "alice");
                *token
            }
            other => panic!("expected GatherDetail, got {other:?}"),
        };
        // Unchanged inputs gather nothing more.
        assert!(e.sync(Screen::Persona, "alice", false).is_empty());
        e.detail_result(token, rows("phantom"));
        assert_eq!(e.detail_status(), Some(&rows("phantom")));
        assert!(e.sync(Screen::Persona, "alice", false).is_empty());
    }

    #[test]
    fn only_the_settings_screen_gathers_a_reading() {
        let mut e = AppEffects::new();
        assert_eq!(e.sync(Screen::Chat, "alice", true).len(), 1); // session only
        assert!(e.detail_status().is_none());
        let jobs = e.sync(Screen::Doctor, "alice", true);
        assert!(
            jobs.iter().all(|j| !matches!(j, Job::GatherDetail { .. })),
            "no reading off the settings screen: {jobs:?}"
        );
    }

    #[test]
    fn leaving_the_settings_screen_ignores_the_reading_that_lands() {
        let mut e = AppEffects::new();
        let token = detail_token(&e.sync(Screen::Persona, "alice", false));
        // Left before the reading came back.
        let _ = e.sync(Screen::Dashboard, "alice", false);
        e.detail_result(token, rows("phantom"));
        assert!(e.detail_status().is_none());
    }

    #[test]
    fn re_entering_the_settings_screen_gathers_again() {
        let mut e = AppEffects::new();
        let first = detail_token(&e.sync(Screen::Persona, "alice", false));
        e.detail_result(first, rows("phantom"));
        let _ = e.sync(Screen::Dashboard, "alice", false);
        // Back to the settings screen: a fresh reading, cells cleared first.
        let jobs = e.sync(Screen::Persona, "alice", false);
        let second = detail_token(&jobs);
        assert_ne!(second, first);
        assert!(e.detail_status().is_none());
        e.detail_result(second, rows("phantom"));
        assert_eq!(e.detail_status(), Some(&rows("phantom")));
    }

    #[test]
    fn a_failed_reading_leaves_the_status_empty() {
        let mut e = AppEffects::new();
        let token = detail_token(&e.sync(Screen::Persona, "alice", false));
        e.detail_failed(token);
        assert!(e.detail_status().is_none());
        // A failure cancels the gather: a later answer is stale.
        e.detail_result(token, rows("phantom"));
        assert!(e.detail_status().is_none());
    }

    #[test]
    fn a_refresh_gathers_again_only_on_the_settings_screen() {
        let mut e = AppEffects::new();
        let first = detail_token(&e.sync(Screen::Persona, "alice", false));
        e.detail_result(first, rows("phantom"));
        e.refresh();
        let jobs = e.sync(Screen::Persona, "alice", false);
        let second = detail_token(&jobs);
        assert_ne!(second, first);
        assert!(e.detail_status().is_none());

        // On any other screen the nonce bump costs nothing.
        let _ = e.sync(Screen::Chat, "alice", true);
        e.refresh();
        let jobs = e.sync(Screen::Chat, "alice", true);
        assert!(
            jobs.is_empty(),
            "a refresh off-settings starts nothing: {jobs:?}"
        );
    }

    fn detail_token(jobs: &[Job]) -> u64 {
        let gathers: Vec<u64> = jobs
            .iter()
            .filter_map(|j| match j {
                Job::GatherDetail { token, .. } => Some(*token),
                _ => None,
            })
            .collect();
        assert_eq!(gathers.len(), 1, "expected one GatherDetail: {jobs:?}");
        gathers[0]
    }

    // -----------------------------------------------------------------------
    // The service probe
    // -----------------------------------------------------------------------

    #[test]
    fn the_service_probe_runs_on_the_dashboard_and_system_screens_only() {
        let mut e = AppEffects::new();
        assert!(!e
            .sync(Screen::Chat, "alice", true)
            .contains(&Job::ProbeService));
        assert!(!e
            .sync(Screen::Persona, "alice", true)
            .contains(&Job::ProbeService));

        let jobs = e.sync(Screen::Dashboard, "alice", true);
        assert!(jobs.contains(&Job::ProbeService));
    }

    #[test]
    fn the_service_probe_runs_once_and_never_again() {
        let mut e = AppEffects::new();
        let jobs = e.sync(Screen::System, "alice", false);
        assert!(jobs.contains(&Job::ProbeService));
        // Still pending: renders start nothing more.
        assert!(e.sync(Screen::System, "alice", false).is_empty());
        e.service_probed(Some(true));
        assert_eq!(e.service_active(), Some(true));
        // Settled: neither screen probes again.
        assert!(e.sync(Screen::Dashboard, "alice", false).is_empty());
        assert!(e.sync(Screen::System, "alice", false).is_empty());
    }

    #[test]
    fn a_probe_that_cannot_say_leaves_the_badge_unset() {
        let mut e = AppEffects::new();
        let _ = e.sync(Screen::Dashboard, "alice", false);
        e.service_probed(None);
        assert_eq!(e.service_active(), None);
    }

    #[test]
    fn the_service_result_lands_after_leaving_the_screen() {
        let mut e = AppEffects::new();
        let _ = e.sync(Screen::Dashboard, "alice", false);
        let _ = e.sync(Screen::Chat, "alice", false);
        // The probe is not cancelled: the badge was what showed it.
        e.service_probed(Some(false));
        assert_eq!(e.service_active(), Some(false));
    }

    // -----------------------------------------------------------------------
    // The doctor run
    // -----------------------------------------------------------------------

    #[test]
    fn the_doctor_defaults_to_the_open_persona() {
        let mut e = AppEffects::new();
        let run = e.start_doctor(None, "alice", None);
        assert_eq!(run.persona, "alice");
        assert!(e.doctor_running());

        let run = e.start_doctor(Some("bob"), "alice", None);
        assert_eq!(run.persona, "bob");
        assert_ne!(run.token, 1, "each run gets its own token");
    }

    #[test]
    fn a_doctor_report_lands_with_its_status_and_clears_running() {
        let mut e = AppEffects::new();
        let run = e.start_doctor(None, "alice", None);
        assert_eq!(
            e.set_doctor_report(run.token, Ok(report(&run.persona))),
            None
        );
        assert_eq!(e.doctor_report().map(|r| r.persona.as_str()), Some("alice"));
        e.set_doctor_status(run.token, Some(rows("phantom")));
        e.doctor_done(run.token);
        assert!(!e.doctor_running());
        assert_eq!(e.doctor_status(), Some(&rows("phantom")));
    }

    #[test]
    fn a_failed_status_gather_keeps_the_report_and_clears_the_rows() {
        let mut e = AppEffects::new();
        let run = e.start_doctor(None, "alice", None);
        e.set_doctor_report(run.token, Ok(report(&run.persona)));
        e.set_doctor_status(run.token, Some(rows("phantom")));
        // A second doctor run whose probes fail: the rows are cleared.
        let second = e.start_doctor(None, "alice", None);
        e.set_doctor_report(second.token, Ok(report("bob")));
        e.set_doctor_status(second.token, None);
        e.doctor_done(second.token);
        assert_eq!(e.doctor_report().map(|r| r.persona.as_str()), Some("bob"));
        assert!(e.doctor_status().is_none());
    }

    #[test]
    fn the_dashboard_clears_the_last_report_before_the_next_run() {
        let mut e = AppEffects::new();
        let run = e.start_doctor(None, "alice", None);
        e.set_doctor_report(run.token, Ok(report(&run.persona)));
        e.set_doctor_status(run.token, Some(rows("phantom")));
        e.doctor_done(run.token);

        // Dashboard row for bob: clear, then start; bob's run fails.
        e.clear_doctor();
        let bob = e.start_doctor(Some("bob"), "alice", None);
        assert!(e.doctor_report().is_none());
        assert!(e.doctor_status().is_none());
        assert_eq!(
            e.set_doctor_report(bob.token, Err("boom".to_string()))
                .as_deref(),
            Some("doctor failed: boom")
        );
        e.doctor_done(bob.token);
        // Alice's report must not still be on bob's screen.
        assert!(e.doctor_report().is_none());
        assert!(e.doctor_status().is_none());
    }

    #[test]
    fn the_doctor_rerun_keeps_the_previous_report_while_it_runs() {
        let mut e = AppEffects::new();
        let run = e.start_doctor(None, "alice", None);
        e.set_doctor_report(run.token, Ok(report(&run.persona)));
        e.set_doctor_status(run.token, Some(rows("phantom")));
        e.doctor_done(run.token);

        // onRerun: no clear — the old report stays visible until the new one lands.
        let again = e.start_doctor(None, "alice", None);
        assert_eq!(e.doctor_report().map(|r| r.persona.as_str()), Some("alice"));
        assert_eq!(e.doctor_status(), Some(&rows("phantom")));
        e.doctor_done(again.token);
    }

    #[test]
    fn a_failed_doctor_reports_the_notice_and_leaves_the_last_report() {
        let mut e = AppEffects::new();
        let run = e.start_doctor(None, "alice", None);
        e.set_doctor_report(run.token, Ok(report(&run.persona)));
        e.set_doctor_status(run.token, Some(rows("phantom")));
        e.doctor_done(run.token);

        // The next run fails before producing a report.
        let next = e.start_doctor(None, "alice", None);
        assert_eq!(
            e.set_doctor_report(next.token, Err("boom".to_string()))
                .as_deref(),
            Some("doctor failed: boom")
        );
        e.doctor_done(next.token);
        assert!(!e.doctor_running());
        // The report and rows from the last good run are still there.
        assert_eq!(e.doctor_report().map(|r| r.persona.as_str()), Some("alice"));
        assert_eq!(e.doctor_status(), Some(&rows("phantom")));
    }

    #[test]
    fn a_superseded_doctor_run_ignores_its_late_answers() {
        let mut e = AppEffects::new();
        let first = e.start_doctor(None, "alice", None);
        let second = e.start_doctor(None, "alice", None);
        // The first run's report lands after the second started: ignored.
        assert_eq!(e.set_doctor_report(first.token, Ok(report("alice"))), None);
        assert!(e.doctor_report().is_none());
        assert!(e.doctor_running(), "the second run is still running");
        // The second run's answers land, and its finally clears the flag.
        assert_eq!(e.set_doctor_report(second.token, Ok(report("bob"))), None);
        assert_eq!(e.doctor_report().map(|r| r.persona.as_str()), Some("bob"));
        e.set_doctor_status(second.token, Some(rows("chain")));
        e.doctor_done(second.token);
        assert!(!e.doctor_running());
        assert_eq!(e.doctor_status(), Some(&rows("chain")));
        // A late first-run status answer cannot touch the finished run.
        e.set_doctor_status(first.token, Some(rows("stale")));
        assert_eq!(e.doctor_status(), Some(&rows("chain")));
    }

    // -----------------------------------------------------------------------
    // One render, every effect
    // -----------------------------------------------------------------------

    #[test]
    fn a_wizard_finish_arms_the_session_once() {
        let mut e = AppEffects::new();
        // Wizard screen: no session, no reading, no probe.
        assert!(e.sync(Screen::Wizard, "alice", false).is_empty());
        // The wizard lands in chat: the arm opens exactly one session.
        let jobs = e.sync(Screen::Chat, "alice", true);
        assert_eq!(jobs.len(), 1);
        assert!(matches!(jobs[0], Job::OpenSession { .. }));
        assert!(e.sync(Screen::Chat, "alice", true).is_empty());
    }

    #[test]
    fn re_entering_chat_does_not_reopen_the_session() {
        let mut e = AppEffects::new();
        let token = first_open(&mut e, "alice");
        e.session_opened(token, "alice");
        // ^s to the dashboard and esc back: same deps, nothing re-runs.
        let _ = e.sync(Screen::Dashboard, "alice", true);
        assert!(e.sync(Screen::Chat, "alice", true).is_empty());
        assert_eq!(e.session_persona(), Some("alice"));
    }
}

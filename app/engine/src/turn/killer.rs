//! Kill/timeout coordination for harness subprocesses
//! (src/lib/harnessRunner.ts: createKillCoordinator, killCauseToErrorChunk,
//! HARD_CAP_ERROR_SUFFIX / SOFT_CAP_ERROR_SUFFIX, defaultToolTimeoutMs,
//! DEFAULT_THINKING_TIMEOUT_MS).
//!
//! A harness subprocess runs in its own process group. One timer thread armed
//! with the idle / hard / soft / startup / tool / thinking deadlines fires
//! SIGTERM → grace → SIGKILL at the process group and records the kill cause.
//! Timers are driven by a mutex + condvar so `touch`, `tool_start`, `dispose`
//! and the deadlines all coordinate on one state block.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::turn::harness::{AbortSignal, HarnessError, KillCause};

/// Suffix marking the hard wall-clock cap error message.
pub const HARD_CAP_ERROR_SUFFIX: &str = "(hard wall-clock cap)";
/// Suffix marking the soft-deadline kill message (issue #639).
pub const SOFT_CAP_ERROR_SUFFIX: &str = "(soft deadline)";
/// Default thinking budget: 10 min of payload-less model activity without
/// productive output.
pub const DEFAULT_THINKING_TIMEOUT_MS: u64 = 600_000;
/// Grace period between SIGTERM and SIGKILL, as in the TypeScript default.
pub const DEFAULT_GRACE_MS: u64 = 5000;

pub fn is_hard_cap_error(error: &str) -> bool {
    error.ends_with(HARD_CAP_ERROR_SUFFIX)
}

/// `defaultToolTimeoutMs`: floored at 20 minutes, scaled with the idle window,
/// capped at the hard timeout when defined.
pub fn default_tool_timeout_ms(idle_timeout_ms: u64, hard_timeout_ms: Option<u64>) -> u64 {
    let floor = idle_timeout_ms.saturating_mul(4).max(1_200_000);
    match hard_timeout_ms {
        Some(hard) => floor.min(hard),
        None => floor,
    }
}

/// `HarnessActivity`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HarnessActivity {
    Model,
    Tool,
    Productive,
}

/// The process-group surface the coordinator kills.
pub trait KillTarget: Send + Sync {
    /// Leader pid (also the pgid on POSIX); None when not yet spawned.
    fn pid(&self) -> Option<u32>;
    /// True once the process has exited and been reaped.
    fn has_exited(&self) -> bool;
    /// Deliver a signal / tree kill to the whole group; false when gone.
    fn signal_group(&self, graceful: bool) -> bool;
}

/// Kill the whole process group of `target`: SIGTERM, wait up to `grace_ms`
/// for exit, then SIGKILL. Blocks until the process has exited or is gone.
pub fn kill_process_group(target: &dyn KillTarget, grace_ms: u64) {
    if target.pid().is_none_or(|pid| pid == 0) {
        return;
    }
    let wait_exit = |limit: Option<Duration>| -> bool {
        let start = Instant::now();
        while !target.has_exited() {
            if limit.is_some_and(|l| start.elapsed() >= l) {
                return false;
            }
            thread::sleep(Duration::from_millis(2));
        }
        true
    };
    if !target.signal_group(true) {
        // ESRCH path: already dead.
        wait_exit(None);
        return;
    }
    if wait_exit(Some(Duration::from_millis(grace_ms))) {
        return;
    }
    crate::log::warn(
        "processGroup: SIGTERM ignored within grace, escalating to SIGKILL",
        &[
            ("pid", serde_json::json!(target.pid())),
            ("graceMs", serde_json::json!(grace_ms)),
        ],
    );
    target.signal_group(false);
    wait_exit(None);
}

pub struct KillCoordinatorOpts {
    pub target: Arc<dyn KillTarget>,
    /// Kill if no chunk seen for this long. Resets via touch().
    pub idle_timeout_ms: u64,
    /// Hard wall-clock cap. Never resets.
    pub hard_timeout_ms: Option<u64>,
    /// Soft wall-clock deadline (issue #639), fires before the hard cap.
    pub soft_timeout_ms: Option<u64>,
    /// Cap on time to the FIRST stdout byte.
    pub startup_timeout_ms: Option<u64>,
    /// Wall-clock cap on one contiguous tool run.
    pub tool_timeout_ms: Option<u64>,
    /// Cap on how long payload-less model activity may defer the idle kill.
    pub thinking_timeout_ms: Option<u64>,
    /// External abort, e.g. the user typed /stop.
    pub signal: Option<AbortSignal>,
    /// For log lines only.
    pub harness_id: String,
    /// Grace period between SIGTERM and SIGKILL. Default 5000ms.
    pub grace_ms: Option<u64>,
}

struct Inner {
    cause: Option<KillCause>,
    disposed: bool,
    /// Tool id → its tool-timeout deadline (None when no tool timeout set).
    in_flight: HashMap<String, Option<Instant>>,
    tool_in_flight_at_kill: bool,
    last_productive_at: Instant,
    idle_deadline: Instant,
    startup_deadline: Option<Instant>,
    hard_deadline: Option<Instant>,
    soft_deadline: Option<Instant>,
    kill_complete: bool,
}

type Shared = Arc<(Mutex<Inner>, Condvar)>;

pub struct KillCoordinator {
    shared: Shared,
    target: Arc<dyn KillTarget>,
    harness_id: String,
    idle_timeout_ms: u64,
    thinking_timeout_ms: Option<u64>,
    tool_timeout_ms: Option<u64>,
    grace_ms: u64,
    timer: Mutex<Option<JoinHandle<()>>>,
}

fn trigger_kill(
    shared: &Shared,
    target: &Arc<dyn KillTarget>,
    harness_id: &str,
    cause: KillCause,
    grace_ms: u64,
) {
    let (lock, cv) = &**shared;
    let mut s = lock.lock().unwrap();
    if s.cause.is_some() || s.disposed {
        return;
    }
    s.tool_in_flight_at_kill = !s.in_flight.is_empty();
    s.cause = Some(cause);
    drop(s);
    crate::log::warn(
        &format!("{harness_id}.invoke killed: {}", cause.as_str()),
        &[],
    );
    let shared2 = Arc::clone(shared);
    let target2 = Arc::clone(target);
    thread::spawn(move || {
        kill_process_group(target2.as_ref(), grace_ms);
        let (lock, cv) = &*shared2;
        let mut s = lock.lock().unwrap();
        s.kill_complete = true;
        cv.notify_all();
    });
    cv.notify_all();
}

impl KillCoordinator {
    pub fn new(opts: KillCoordinatorOpts) -> Self {
        let now = Instant::now();
        let grace_ms = opts.grace_ms.unwrap_or(DEFAULT_GRACE_MS);
        let idle_deadline = now + Duration::from_millis(opts.idle_timeout_ms);
        let inner = Inner {
            cause: None,
            disposed: false,
            in_flight: HashMap::new(),
            tool_in_flight_at_kill: false,
            last_productive_at: now,
            idle_deadline,
            startup_deadline: opts
                .startup_timeout_ms
                .map(|ms| now + Duration::from_millis(ms)),
            hard_deadline: opts
                .hard_timeout_ms
                .map(|ms| now + Duration::from_millis(ms)),
            soft_deadline: opts
                .soft_timeout_ms
                .map(|ms| now + Duration::from_millis(ms)),
            kill_complete: false,
        };
        let shared: Shared = Arc::new((Mutex::new(inner), Condvar::new()));
        let harness_id = opts.harness_id.clone();
        let signal = opts.signal.clone();
        let target = Arc::clone(&opts.target);
        let timer_shared = Arc::clone(&shared);
        let timer_target = Arc::clone(&opts.target);
        let timer_harness = harness_id.clone();
        let timer = thread::spawn(crate::engine_scope::inherit_scope(move || {
            let (lock, cv) = &*timer_shared;
            loop {
                let s = lock.lock().unwrap();
                if s.disposed {
                    return;
                }
                if s.cause.is_none() && signal.as_ref().is_some_and(|sig| sig.is_aborted()) {
                    drop(s);
                    trigger_kill(
                        &timer_shared,
                        &timer_target,
                        &timer_harness,
                        KillCause::Aborted,
                        grace_ms,
                    );
                    continue;
                }
                if s.cause.is_some() {
                    let _ = cv.wait_timeout(s, Duration::from_millis(50)).unwrap();
                    continue;
                }
                let now = Instant::now();
                let mut next: Option<(Instant, KillCause)> = None;
                let consider =
                    |at: Instant, cause: KillCause, next: &mut Option<(Instant, KillCause)>| {
                        if next.as_ref().is_none_or(|(n, _)| at < *n) {
                            *next = Some((at, cause));
                        }
                    };
                // The idle timer is suspended while a tool is in flight.
                if s.in_flight.is_empty() {
                    consider(s.idle_deadline, KillCause::Idle, &mut next);
                }
                if let Some(at) = s.startup_deadline {
                    consider(at, KillCause::Startup, &mut next);
                }
                if let Some(at) = s.soft_deadline {
                    consider(at, KillCause::Soft, &mut next);
                }
                if let Some(at) = s.hard_deadline {
                    consider(at, KillCause::Timeout, &mut next);
                }
                for tool_deadline in s.in_flight.values().flatten() {
                    consider(*tool_deadline, KillCause::Tool, &mut next);
                }
                let Some((at, cause)) = next else {
                    let _ = cv.wait_timeout(s, Duration::from_millis(50)).unwrap();
                    continue;
                };
                if at <= now {
                    drop(s);
                    trigger_kill(
                        &timer_shared,
                        &timer_target,
                        &timer_harness,
                        cause,
                        grace_ms,
                    );
                    continue;
                }
                // An external abort has no condvar of its own: poll it at the
                // same 50ms cadence as the other wake-ups instead of sleeping
                // past a long deadline (TS listens on the signal's event).
                let wait = if signal.is_some() {
                    (at - now).min(Duration::from_millis(50))
                } else {
                    at - now
                };
                let _ = cv.wait_timeout(s, wait).unwrap();
            }
        }));
        KillCoordinator {
            shared,
            target,
            harness_id,
            idle_timeout_ms: opts.idle_timeout_ms,
            thinking_timeout_ms: opts.thinking_timeout_ms,
            tool_timeout_ms: opts.tool_timeout_ms.or(opts.hard_timeout_ms),
            grace_ms,
            timer: Mutex::new(Some(timer)),
        }
    }

    fn trigger(&self, cause: KillCause, grace_ms: u64) {
        trigger_kill(
            &self.shared,
            &self.target,
            &self.harness_id,
            cause,
            grace_ms,
        );
    }

    pub fn touch(&self, activity: HarnessActivity) {
        let (lock, cv) = &*self.shared;
        let mut s = lock.lock().unwrap();
        if s.cause.is_some() || s.disposed {
            return;
        }
        if !s.in_flight.is_empty() {
            return;
        }
        let now = Instant::now();
        if activity == HarnessActivity::Model {
            if let Some(thinking_ms) = self.thinking_timeout_ms {
                let target = (now + Duration::from_millis(self.idle_timeout_ms))
                    .min(s.last_productive_at + Duration::from_millis(thinking_ms));
                if target > s.idle_deadline {
                    s.idle_deadline = target;
                    cv.notify_all();
                }
                return;
            }
        }
        s.last_productive_at = now;
        s.idle_deadline = now + Duration::from_millis(self.idle_timeout_ms);
        cv.notify_all();
    }

    pub fn first_output(&self) {
        let (lock, cv) = &*self.shared;
        let mut s = lock.lock().unwrap();
        if s.cause.is_some() || s.disposed {
            return;
        }
        if s.startup_deadline.take().is_some() {
            cv.notify_all();
        }
    }

    pub fn tool_start(&self, id: &str) {
        let (lock, cv) = &*self.shared;
        let mut s = lock.lock().unwrap();
        if s.cause.is_some() || s.disposed || s.in_flight.contains_key(id) {
            return;
        }
        let deadline = self
            .tool_timeout_ms
            .map(|ms| Instant::now() + Duration::from_millis(ms));
        s.in_flight.insert(id.to_string(), deadline);
        cv.notify_all();
    }

    pub fn tool_end(&self, id: &str) {
        let (lock, cv) = &*self.shared;
        let mut s = lock.lock().unwrap();
        if s.disposed || !s.in_flight.contains_key(id) {
            return;
        }
        s.in_flight.remove(id);
        if s.cause.is_none() && s.in_flight.is_empty() {
            let now = Instant::now();
            s.last_productive_at = now;
            s.idle_deadline = now + Duration::from_millis(self.idle_timeout_ms);
        }
        cv.notify_all();
    }

    pub fn has_in_flight_tools(&self) -> bool {
        !self.shared.0.lock().unwrap().in_flight.is_empty()
    }

    pub fn tool_was_in_flight_at_kill(&self) -> bool {
        self.shared.0.lock().unwrap().tool_in_flight_at_kill
    }

    /// Kill the process group immediately as a POLICY violation.
    pub fn terminate(&self) {
        self.trigger(KillCause::Policy, self.grace_ms);
    }

    /// Kill because the consumer stopped reading: SIGKILL, no grace, and wait
    /// until the process has exited.
    pub fn abandon(&self) {
        let (lock, cv) = &*self.shared;
        let mut s = lock.lock().unwrap();
        if s.cause.is_none() {
            if s.disposed || self.target.has_exited() {
                return;
            }
            drop(s);
            self.trigger(KillCause::Abandoned, 0);
            s = lock.lock().unwrap();
        }
        while !s.kill_complete {
            s = cv.wait_timeout(s, Duration::from_millis(50)).unwrap().0;
        }
    }

    /// Stop all timers and detach the signal watch. Idempotent.
    pub fn dispose(&self) {
        let (lock, cv) = &*self.shared;
        {
            let mut s = lock.lock().unwrap();
            if s.disposed {
                return;
            }
            s.disposed = true;
            s.in_flight.clear();
        }
        cv.notify_all();
        if let Some(handle) = self.timer.lock().unwrap().take() {
            let _ = handle.join();
        }
    }

    /// Why the process was killed, if it was.
    pub fn kill_cause(&self) -> Option<KillCause> {
        self.shared.0.lock().unwrap().cause
    }
}

impl Drop for KillCoordinator {
    fn drop(&mut self) {
        let (lock, cv) = &*self.shared;
        if let Ok(mut s) = lock.lock() {
            s.disposed = true;
            s.in_flight.clear();
        }
        cv.notify_all();
    }
}

/// `killCauseToErrorChunk`: render the standard "killed by X" error chunk for
/// a kill cause; None when the process exited naturally.
pub fn kill_cause_to_error_chunk(
    cause: Option<KillCause>,
    harness_id: &str,
    hard_timeout_ms: Option<u64>,
    idle_timeout_ms: u64,
    startup_timeout_ms: Option<u64>,
    tool_in_flight_at_kill: bool,
    soft_timeout_ms: Option<u64>,
) -> Option<HarnessError> {
    let cause = cause?;
    let fmt_ms = |v: Option<u64>| v.map_or_else(|| "unknown".to_string(), |n| n.to_string());
    let mut err = HarnessError {
        kill_cause: Some(cause),
        ..Default::default()
    };
    match cause {
        KillCause::Timeout => {
            err.error = format!(
                "{harness_id} timed out after {}ms {HARD_CAP_ERROR_SUFFIX}",
                fmt_ms(hard_timeout_ms)
            );
            err.recoverable = true;
        }
        KillCause::Idle => {
            err.error = format!(
                "{harness_id} timed out after {idle_timeout_ms}ms with no output (likely wedged on a tool call)"
            );
            err.recoverable = !tool_in_flight_at_kill;
            err.tool_in_flight_at_kill = tool_in_flight_at_kill;
        }
        KillCause::Tool => {
            err.error = format!("{harness_id}:tool_timeout");
            err.recoverable = false;
        }
        KillCause::Startup => {
            err.error = format!(
                "{harness_id} produced no output within {}ms of startup (likely wedged on the MCP/init handshake)",
                fmt_ms(startup_timeout_ms)
            );
            err.recoverable = true;
        }
        KillCause::Aborted => {
            err.error = "stopped".to_string();
            err.recoverable = false;
        }
        KillCause::Policy => {
            err.error = format!("{harness_id} killed by policy tripwire");
            err.recoverable = true;
        }
        KillCause::Soft => {
            err.error = format!(
                "{harness_id} soft deadline after {}ms {SOFT_CAP_ERROR_SUFFIX}",
                fmt_ms(soft_timeout_ms)
            );
            err.recoverable = false;
        }
        KillCause::Abandoned => {
            err.error = format!("{harness_id} abandoned by the orchestrator");
            err.recoverable = true;
        }
    }
    Some(err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct FakeTarget {
        pid: u32,
        exited: AtomicBool,
        graceful: AtomicBool,
        hard: AtomicBool,
        /// When true the target only exits after the forced (SIGKILL) signal.
        ignores_term: bool,
    }

    impl FakeTarget {
        fn new(exited: bool) -> Arc<Self> {
            Arc::new(FakeTarget {
                pid: 4242,
                exited: AtomicBool::new(exited),
                graceful: AtomicBool::new(false),
                hard: AtomicBool::new(false),
                ignores_term: false,
            })
        }
    }

    impl KillTarget for FakeTarget {
        fn pid(&self) -> Option<u32> {
            Some(self.pid)
        }
        fn has_exited(&self) -> bool {
            self.exited.load(Ordering::SeqCst)
        }
        fn signal_group(&self, graceful: bool) -> bool {
            if self.has_exited() {
                return false;
            }
            if graceful {
                self.graceful.store(true, Ordering::SeqCst);
                if !self.ignores_term {
                    self.exited.store(true, Ordering::SeqCst);
                }
            } else {
                self.hard.store(true, Ordering::SeqCst);
                self.exited.store(true, Ordering::SeqCst);
            }
            true
        }
    }

    fn opts(target: Arc<dyn KillTarget>) -> KillCoordinatorOpts {
        KillCoordinatorOpts {
            target,
            idle_timeout_ms: 10_000,
            hard_timeout_ms: None,
            soft_timeout_ms: None,
            startup_timeout_ms: None,
            tool_timeout_ms: None,
            thinking_timeout_ms: None,
            signal: None,
            harness_id: "test".into(),
            grace_ms: Some(50),
        }
    }

    fn wait_cause(c: &KillCoordinator) -> Option<KillCause> {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(cause) = c.kill_cause() {
                return Some(cause);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn default_tool_timeout_is_floored_and_capped() {
        assert_eq!(default_tool_timeout_ms(30_000, None), 1_200_000);
        assert_eq!(default_tool_timeout_ms(600_000, None), 2_400_000);
        assert_eq!(default_tool_timeout_ms(600_000, Some(1_000_000)), 1_000_000);
        assert_eq!(default_tool_timeout_ms(30_000, Some(900_000)), 900_000);
    }

    #[test]
    fn kill_cause_chunks_match_ts() {
        let hard = kill_cause_to_error_chunk(
            Some(KillCause::Timeout),
            "claude",
            Some(3_600_000),
            300_000,
            None,
            false,
            None,
        )
        .unwrap();
        assert_eq!(
            hard.error,
            "claude timed out after 3600000ms (hard wall-clock cap)"
        );
        assert!(hard.recoverable);
        assert_eq!(hard.kill_cause, Some(KillCause::Timeout));
        assert!(is_hard_cap_error(&hard.error));

        let idle_clean = kill_cause_to_error_chunk(
            Some(KillCause::Idle),
            "pi",
            None,
            300_000,
            None,
            false,
            None,
        )
        .unwrap();
        assert_eq!(
            idle_clean.error,
            "pi timed out after 300000ms with no output (likely wedged on a tool call)"
        );
        assert!(idle_clean.recoverable);
        assert!(!idle_clean.tool_in_flight_at_kill);

        let idle_tool =
            kill_cause_to_error_chunk(Some(KillCause::Idle), "pi", None, 300_000, None, true, None)
                .unwrap();
        assert!(!idle_tool.recoverable);
        assert!(idle_tool.tool_in_flight_at_kill);

        let tool =
            kill_cause_to_error_chunk(Some(KillCause::Tool), "codex", None, 1, None, false, None)
                .unwrap();
        assert_eq!(tool.error, "codex:tool_timeout");
        assert!(!tool.recoverable);

        let startup = kill_cause_to_error_chunk(
            Some(KillCause::Startup),
            "claude",
            None,
            1,
            Some(20_000),
            false,
            None,
        )
        .unwrap();
        assert_eq!(
            startup.error,
            "claude produced no output within 20000ms of startup (likely wedged on the MCP/init handshake)"
        );
        assert!(startup.recoverable);

        let aborted =
            kill_cause_to_error_chunk(Some(KillCause::Aborted), "pi", None, 1, None, false, None)
                .unwrap();
        assert_eq!(aborted.error, "stopped");
        assert!(!aborted.recoverable);

        let policy =
            kill_cause_to_error_chunk(Some(KillCause::Policy), "pi", None, 1, None, false, None)
                .unwrap();
        assert_eq!(policy.error, "pi killed by policy tripwire");
        assert!(policy.recoverable);

        let soft = kill_cause_to_error_chunk(
            Some(KillCause::Soft),
            "claude",
            None,
            1,
            None,
            false,
            Some(240_000),
        )
        .unwrap();
        assert_eq!(
            soft.error,
            "claude soft deadline after 240000ms (soft deadline)"
        );
        assert!(!soft.recoverable);

        let abandoned = kill_cause_to_error_chunk(
            Some(KillCause::Abandoned),
            "claude",
            None,
            1,
            None,
            false,
            None,
        )
        .unwrap();
        assert_eq!(abandoned.error, "claude abandoned by the orchestrator");
        assert!(abandoned.recoverable);

        assert!(kill_cause_to_error_chunk(None, "claude", None, 1, None, false, None).is_none());
    }

    #[test]
    fn idle_kill_fires_and_bad_fields_use_unknown() {
        let t = FakeTarget::new(false);
        let mut o = opts(t.clone());
        o.idle_timeout_ms = 30;
        // Unknown ms formatting on hard/soft/startup.
        let c = KillCoordinator::new(o);
        assert_eq!(wait_cause(&c), Some(KillCause::Idle));
        let deadline = Instant::now() + Duration::from_secs(2);
        while !t.has_exited() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(t.graceful.load(Ordering::SeqCst));
        assert!(t.has_exited());
        c.dispose();
        let idle =
            kill_cause_to_error_chunk(Some(KillCause::Idle), "pi", Some(1), 30, None, false, None)
                .unwrap();
        assert_eq!(idle.kill_cause, Some(KillCause::Idle));
    }

    #[test]
    fn productive_touch_defers_idle() {
        let t = FakeTarget::new(false);
        let mut o = opts(t.clone());
        o.idle_timeout_ms = 80;
        let c = KillCoordinator::new(o);
        for _ in 0..3 {
            thread::sleep(Duration::from_millis(30));
            c.touch(HarnessActivity::Productive);
        }
        assert_eq!(c.kill_cause(), None);
        assert!(!t.has_exited());
        // Stop touching: it fires.
        assert_eq!(wait_cause(&c), Some(KillCause::Idle));
        c.dispose();
    }

    #[test]
    fn model_activity_is_capped_by_thinking_budget() {
        let t = FakeTarget::new(false);
        let mut o = opts(t.clone());
        o.idle_timeout_ms = 20;
        o.thinking_timeout_ms = Some(60);
        let c = KillCoordinator::new(o);
        // Heartbeats every 10ms can extend past the 20ms idle window but not
        // past lastProductiveAt + 60ms.
        let start = Instant::now();
        while c.kill_cause().is_none() && start.elapsed() < Duration::from_secs(2) {
            c.touch(HarnessActivity::Model);
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(c.kill_cause(), Some(KillCause::Idle));
        assert!(start.elapsed() >= Duration::from_millis(50));
        c.dispose();
    }

    #[test]
    fn tool_start_suspends_idle_and_tool_timeout_kills() {
        let t = FakeTarget::new(false);
        let mut o = opts(t.clone());
        o.idle_timeout_ms = 20;
        o.tool_timeout_ms = Some(60);
        let c = KillCoordinator::new(o);
        c.tool_start("t1");
        assert!(c.has_in_flight_tools());
        thread::sleep(Duration::from_millis(40));
        // Idle window passed but the tool is in flight.
        assert_eq!(c.kill_cause(), None);
        assert_eq!(wait_cause(&c), Some(KillCause::Tool));
        assert!(c.tool_was_in_flight_at_kill());
        c.dispose();
    }

    #[test]
    fn tool_end_restarts_idle_and_clears_in_flight() {
        let t = FakeTarget::new(false);
        let mut o = opts(t.clone());
        o.idle_timeout_ms = 60;
        let c = KillCoordinator::new(o);
        c.tool_start("t1");
        assert!(c.has_in_flight_tools());
        c.tool_start("t1"); // duplicate: no-op
        c.tool_end("t1");
        c.tool_end("missing"); // no-op
        assert!(!c.has_in_flight_tools());
        assert_eq!(wait_cause(&c), Some(KillCause::Idle));
        assert!(!c.tool_was_in_flight_at_kill());
        c.dispose();
    }

    #[test]
    fn first_output_cancels_startup_timer() {
        let t = FakeTarget::new(false);
        let mut o = opts(t.clone());
        o.idle_timeout_ms = 10_000;
        o.startup_timeout_ms = Some(40);
        let c = KillCoordinator::new(o);
        c.first_output();
        c.first_output(); // idempotent
        thread::sleep(Duration::from_millis(80));
        assert_eq!(c.kill_cause(), None);
        c.dispose();
    }

    #[test]
    fn startup_timer_fires_without_output() {
        let t = FakeTarget::new(false);
        let mut o = opts(t.clone());
        o.idle_timeout_ms = 10_000;
        o.startup_timeout_ms = Some(30);
        let c = KillCoordinator::new(o);
        assert_eq!(wait_cause(&c), Some(KillCause::Startup));
        c.dispose();
    }

    #[test]
    fn hard_and_soft_deadlines_fire_with_their_causes() {
        let t = FakeTarget::new(false);
        let mut o = opts(t.clone());
        o.hard_timeout_ms = Some(30);
        let c = KillCoordinator::new(o);
        assert_eq!(wait_cause(&c), Some(KillCause::Timeout));
        c.dispose();

        let t2 = FakeTarget::new(false);
        let mut o2 = opts(t2.clone());
        o2.hard_timeout_ms = Some(200);
        o2.soft_timeout_ms = Some(30);
        let c2 = KillCoordinator::new(o2);
        assert_eq!(wait_cause(&c2), Some(KillCause::Soft));
        c2.dispose();
    }

    #[test]
    fn terminate_is_policy_and_abandon_waits_for_exit() {
        let t = FakeTarget::new(false);
        let c = KillCoordinator::new(opts(t.clone()));
        c.terminate();
        assert_eq!(wait_cause(&c), Some(KillCause::Policy));
        c.dispose();

        // A target that ignores SIGTERM: abandon sends SIGKILL and waits.
        let t2 = Arc::new(FakeTarget {
            pid: 4242,
            exited: AtomicBool::new(false),
            graceful: AtomicBool::new(false),
            hard: AtomicBool::new(false),
            ignores_term: true,
        });
        let c2 = KillCoordinator::new(opts(t2.clone()));
        c2.abandon();
        assert_eq!(c2.kill_cause(), Some(KillCause::Abandoned));
        assert!(t2.hard.load(Ordering::SeqCst));
        assert!(t2.has_exited());
        c2.dispose();

        // Already exited: abandon is a no-op and records no cause.
        let t3 = FakeTarget::new(true);
        let c3 = KillCoordinator::new(opts(t3.clone()));
        c3.abandon();
        assert_eq!(c3.kill_cause(), None);
        c3.dispose();
    }

    #[test]
    fn abort_signal_kills_with_aborted() {
        let t = FakeTarget::new(false);
        let sig = AbortSignal::new();
        let mut o = opts(t.clone());
        o.idle_timeout_ms = 10_000;
        o.signal = Some(sig.clone());
        let c = KillCoordinator::new(o);
        sig.abort();
        assert_eq!(wait_cause(&c), Some(KillCause::Aborted));
        c.dispose();

        // Already-aborted signal fires immediately.
        let t2 = FakeTarget::new(false);
        let sig2 = AbortSignal::new();
        sig2.abort();
        let mut o2 = opts(t2.clone());
        o2.idle_timeout_ms = 10_000;
        o2.signal = Some(sig2);
        let c2 = KillCoordinator::new(o2);
        assert_eq!(wait_cause(&c2), Some(KillCause::Aborted));
        c2.dispose();
    }

    #[test]
    fn dispose_stops_timers_and_kill_escalates_after_grace() {
        let t = FakeTarget::new(false);
        let mut o = opts(t.clone());
        o.idle_timeout_ms = 30;
        let c = KillCoordinator::new(o);
        c.dispose();
        c.dispose(); // idempotent
        thread::sleep(Duration::from_millis(60));
        assert_eq!(c.kill_cause(), None);
        assert!(!t.has_exited());

        // Escalation: ignoring SIGTERM gets SIGKILL after the grace window.
        let t2 = Arc::new(FakeTarget {
            pid: 4242,
            exited: AtomicBool::new(false),
            graceful: AtomicBool::new(false),
            hard: AtomicBool::new(false),
            ignores_term: true,
        });
        kill_process_group(t2.as_ref(), 20);
        assert!(t2.graceful.load(Ordering::SeqCst));
        assert!(t2.hard.load(Ordering::SeqCst));
        assert!(t2.has_exited());

        // ESRCH path: signal_group returns false, wait returns at once.
        let t3 = FakeTarget::new(true);
        kill_process_group(t3.as_ref(), 20);
        assert!(!t3.graceful.load(Ordering::SeqCst));
    }
}

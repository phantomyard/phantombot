#![allow(dead_code)] // wired into the update/restart command paths with the R7 CLI actions.

//! `lib/lifecycleLock.ts`, ported: the single-flight lock for lifecycle
//! commands (phantombot#519).
//!
//! `/update` and `/restart` act on the PROCESS, not on a persona: one
//! phantombot serves every persona on the host, so either command swaps the
//! binary and/or bounces the service for ALL of them. Any served persona may
//! run one; the constraint is mutual exclusion — the second concurrent caller
//! is told an update is already in flight instead of racing the same swap.
//!
//! In-process by design: the thing protected is one process's binary and one
//! process's restart, so a module-level holder is the right scope. A held lock
//! is abandoned after [`LIFECYCLE_LOCK_TTL_MS`] so a swap that failed without
//! releasing cannot wedge lifecycle commands for the daemon's lifetime.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// How long a held lock survives without release before it is treated as
/// abandoned. Generous: a real download+swap on a slow link is minutes.
pub const LIFECYCLE_LOCK_TTL_MS: u64 = 10 * 60 * 1000;

/// The command that took the lock (e.g. `/update`) and the persona whose chat
/// issued it, for the refusal message and the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LifecycleHolder {
    pub command: String,
    pub persona: String,
    /// Epoch ms the lock was taken.
    pub started_at: u64,
}

/// Identity of one acquisition: a release only clears the lock while THIS
/// acquisition still holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Token(u64);

struct Held {
    holder: LifecycleHolder,
    token: Token,
}

static HELD: Mutex<Option<Held>> = Mutex::new(None);
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

fn lock() -> std::sync::MutexGuard<'static, Option<Held>> {
    HELD.lock().unwrap_or_else(|e| e.into_inner())
}

/// True when `h` is still within its TTL. A clock that moved backwards keeps
/// the holder live, as `now - startedAt < TTL` does in TS.
fn is_live(h: &LifecycleHolder, now: u64) -> bool {
    (now as i64) - (h.started_at as i64) < LIFECYCLE_LOCK_TTL_MS as i64
}

/// A held lock. `release` is idempotent and identity-checked; a late release
/// from an abandoned (TTL-expired, then re-acquired) run cannot free somebody
/// else's lock. Dropping the guard does NOT release — like the TS closure,
/// forgetting `release` leaves the lock held until the TTL expires.
#[derive(Debug)]
pub struct LifecycleGuard {
    token: Token,
}

impl LifecycleGuard {
    /// Free the lock if this acquisition still holds it.
    pub fn release(&self) {
        let mut held = lock();
        if matches!(held.as_ref(), Some(h) if h.token == self.token) {
            *held = None;
        }
    }
}

/// The result of [`acquire_lifecycle_lock`]: the lock, or who holds it.
#[derive(Debug)]
pub enum LifecycleLockResult {
    Acquired(LifecycleGuard),
    Busy(LifecycleHolder),
}

fn acquire_at(command: &str, persona: &str, now: u64) -> LifecycleLockResult {
    let mut held = lock();
    if let Some(h) = held.as_ref() {
        if is_live(&h.holder, now) {
            return LifecycleLockResult::Busy(h.holder.clone());
        }
    }
    let token = Token(NEXT_TOKEN.fetch_add(1, Ordering::Relaxed));
    *held = Some(Held {
        holder: LifecycleHolder {
            command: command.to_string(),
            persona: persona.to_string(),
            started_at: now,
        },
        token,
    });
    LifecycleLockResult::Acquired(LifecycleGuard { token })
}

/// Take the lifecycle lock, or report who holds it. `command` and `persona`
/// mirror the TS holder fields; `startedAt` is `now`.
pub fn acquire_lifecycle_lock_at(command: &str, persona: &str, now: u64) -> LifecycleLockResult {
    acquire_at(command, persona, now)
}

/// [`acquire_lifecycle_lock_at`] at the current wall clock (`Date.now()`).
pub fn acquire_lifecycle_lock(command: &str, persona: &str) -> LifecycleLockResult {
    acquire_at(command, persona, crate::js::now_ms() as u64)
}

/// Who holds the lock right now, or `None`. Expired holders read as free.
pub fn lifecycle_lock_holder_at(now: u64) -> Option<LifecycleHolder> {
    let held = lock();
    held.as_ref()
        .filter(|h| is_live(&h.holder, now))
        .map(|h| h.holder.clone())
}

/// [`lifecycle_lock_holder_at`] at the current wall clock.
pub fn lifecycle_lock_holder() -> Option<LifecycleHolder> {
    lifecycle_lock_holder_at(crate::js::now_ms() as u64)
}

/// Drop any holder. Test seam — production releases via the acquire result.
pub fn reset_lifecycle_lock() {
    *lock() = None;
}

/// Human-readable "already in progress" refusal.
pub fn lifecycle_busy_reply_at(command: &str, holder: &LifecycleHolder, now: u64) -> String {
    let secs = (((now as i64) - (holder.started_at as i64)) as f64 / 1000.0)
        .round()
        .max(0.0);
    format!(
        "{command} is already in progress — {} started {} {secs}s ago, and it restarts the whole phantombot process (every persona on this host shares it). Hold on; I'll be back in a moment.",
        holder.persona, holder.command
    )
}

/// [`lifecycle_busy_reply_at`] at the current wall clock.
pub fn lifecycle_busy_reply(command: &str, holder: &LifecycleHolder) -> String {
    lifecycle_busy_reply_at(command, holder, crate::js::now_ms() as u64)
}

/// The lock is process-global, so tests that touch it (this module and the
/// slash dispatcher's lifecycle cases) run one at a time — hold this guard
/// and call [`reset_lifecycle_lock`] first.
#[cfg(test)]
pub(crate) static TEST_SERIAL: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn reset() -> std::sync::MutexGuard<'static, ()> {
        let g = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        reset_lifecycle_lock();
        g
    }

    fn guard(r: LifecycleLockResult) -> LifecycleGuard {
        match r {
            LifecycleLockResult::Acquired(g) => g,
            LifecycleLockResult::Busy(h) => {
                panic!("expected the lock, held by {} {}", h.command, h.persona)
            }
        }
    }

    #[test]
    fn the_first_caller_gets_it_the_second_is_told_who_holds_it() {
        let _serial = reset();
        let _a = guard(acquire_lifecycle_lock_at("/update", "lena", 1000));
        match acquire_lifecycle_lock_at("/restart", "kai", 2000) {
            LifecycleLockResult::Acquired(_) => panic!("expected busy"),
            LifecycleLockResult::Busy(h) => {
                assert_eq!(h.persona, "lena");
                assert_eq!(h.command, "/update");
            }
        }
    }

    #[test]
    fn release_frees_it_for_the_next_caller() {
        let _serial = reset();
        let a = guard(acquire_lifecycle_lock_at("/update", "lena", 1000));
        a.release();
        assert_eq!(lifecycle_lock_holder_at(1001), None);
        let _b = guard(acquire_lifecycle_lock_at("/update", "kai", 1001));
    }

    #[test]
    fn release_is_idempotent() {
        let _serial = reset();
        let a = guard(acquire_lifecycle_lock_at("/update", "lena", 0));
        a.release();
        a.release();
        assert_eq!(lifecycle_lock_holder_at(1), None);
    }

    #[test]
    fn a_stale_release_cannot_free_somebody_elses_lock() {
        let _serial = reset();
        // Abandoned run: takes the lock, never releases, TTL expires.
        let stale = guard(acquire_lifecycle_lock_at("/update", "lena", 0));
        let _fresh = guard(acquire_lifecycle_lock_at(
            "/update",
            "kai",
            LIFECYCLE_LOCK_TTL_MS + 1,
        ));
        // The zombie finally releases — it must not unlock kai's run.
        stale.release();
        assert_eq!(
            lifecycle_lock_holder_at(LIFECYCLE_LOCK_TTL_MS + 2)
                .map(|h| h.persona)
                .as_deref(),
            Some("kai")
        );
    }

    #[test]
    fn a_holder_older_than_the_ttl_is_abandoned_not_honoured_forever() {
        let _serial = reset();
        let _a = guard(acquire_lifecycle_lock_at("/update", "lena", 0));
        assert_eq!(
            lifecycle_lock_holder_at(LIFECYCLE_LOCK_TTL_MS - 1)
                .map(|h| h.persona)
                .as_deref(),
            Some("lena")
        );
        assert_eq!(lifecycle_lock_holder_at(LIFECYCLE_LOCK_TTL_MS), None);
        let _b = guard(acquire_lifecycle_lock_at(
            "/update",
            "kai",
            LIFECYCLE_LOCK_TTL_MS,
        ));
    }

    #[test]
    fn busy_reply_names_the_holder_its_command_and_how_long_ago() {
        let reply = lifecycle_busy_reply_at(
            "/update",
            &LifecycleHolder {
                command: "/update".into(),
                persona: "lena".into(),
                started_at: 0,
            },
            12_000,
        );
        assert!(reply.contains("already in progress"));
        assert!(reply.contains("lena"));
        assert!(reply.contains("12s"));
        // The whole point of #519: no "ask X to run it" dead end.
        assert!(!reply.contains("default persona"));
    }
}

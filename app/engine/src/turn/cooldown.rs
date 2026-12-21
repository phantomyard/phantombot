//! Per-harness cooldown store (src/lib/cooldown.ts).
//!
//! A harness that sits on a provider 429 (or any 4XX) is benched for a
//! jittered, laddered window so the chain prefers a working fallback instead
//! of re-probing a closed quota. A successful turn clears the counter.
//!
//! The store is shared across turns (TS: one process-wide `cooldownStore`), so
//! in Rust the state sits behind a `Mutex<Inner>` and every method takes
//! `&self`. TS gets atomicity from its single event loop; here the mutex gives
//! it. Persistence is optional and called with the lock held so a burst of
//! saves cannot land out of order.

use std::collections::{BTreeMap, HashMap};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex, OnceLock};

/// Base cooldown for the first consecutive failure, in milliseconds.
pub const BASE_COOLDOWN_MS: i64 = 150_000;

/// Hard upper bound on a HEURISTIC (laddered) cooldown window.
pub const MAX_COOLDOWN_MS: i64 = 3_600_000;

/// Upper bound on an EXPLICIT provider instruction (Retry-After / parsed
/// "try again at ..." deadline). Higher than the ladder cap on purpose.
pub const MAX_EXPLICIT_COOLDOWN_MS: i64 = 6 * 3_600_000;

/// Jitter ratio: the window is uniform in [base * 0.75, base * 1.25).
pub const JITTER_RATIO: f64 = 0.25;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HarnessCooldownState {
    /// How many consecutive failures we've seen. Reset on success.
    pub consecutive_failures: u32,
    /// Epoch ms after which the harness is eligible again.
    pub cooldown_until_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CooldownStatus {
    pub cooled: bool,
    /// Epoch ms when the cooldown expires. 0 if never cooled.
    pub until_ms: i64,
    pub consecutive_failures: u32,
}

/// `CooldownPersistence.save`. Contracted never to throw (and mirrored here by
/// `catch_unwind`); it must not re-enter the store.
pub trait CooldownPersistence: Send + Sync {
    fn save(&self, entries: &BTreeMap<String, HarnessCooldownState>);
}

/// `baseCooldownForFailures`: 150 s doubling per consecutive failure, capped
/// at one hour.
pub fn base_cooldown_for_failures(failures: u32) -> i64 {
    if failures == 0 {
        return 0;
    }
    let mut raw = BASE_COOLDOWN_MS;
    for _ in 1..failures {
        if raw >= MAX_COOLDOWN_MS {
            return MAX_COOLDOWN_MS;
        }
        raw = raw.saturating_mul(2);
    }
    raw.min(MAX_COOLDOWN_MS)
}

/// `applyJitter`: ±25% around `base`, rounded like JS `Math.round` (positive
/// values, so ties go up).
pub fn apply_jitter(base: i64, random: f64) -> i64 {
    let factor = 1.0 - JITTER_RATIO + random * (2.0 * JITTER_RATIO);
    (base as f64 * factor).round() as i64
}

struct Inner {
    state: HashMap<String, HarnessCooldownState>,
    persistence: Option<Arc<dyn CooldownPersistence>>,
}

pub struct CooldownStore {
    inner: Mutex<Inner>,
    random: Box<dyn Fn() -> f64 + Send + Sync>,
    now: Box<dyn Fn() -> i64 + Send + Sync>,
}

impl CooldownStore {
    pub fn new(
        random: impl Fn() -> f64 + Send + Sync + 'static,
        now: impl Fn() -> i64 + Send + Sync + 'static,
    ) -> Self {
        Self {
            inner: Mutex::new(Inner {
                state: HashMap::new(),
                persistence: None,
            }),
            random: Box::new(random),
            now: Box::new(now),
        }
    }

    /// The process-wide store (TS `cooldownStore`): real clock, real random.
    pub fn default_store() -> &'static CooldownStore {
        static STORE: OnceLock<CooldownStore> = OnceLock::new();
        STORE.get_or_init(|| CooldownStore::new(rand::random::<f64>, default_now_ms))
    }

    /// `markFailure`. `retry_after_ms` is the provider's explicit instruction
    /// (issue #559): honored directly, clamped to [1 ms, 6 h], not jittered.
    /// The failure count still increments.
    pub fn mark_failure(&self, harness_id: &str, retry_after_ms: Option<i64>) -> CooldownStatus {
        let mut inner = self.inner.lock().unwrap();
        let failures = inner
            .state
            .get(harness_id)
            .map(|s| s.consecutive_failures)
            .unwrap_or(0)
            + 1;
        let now = (self.now)();
        let jittered = match retry_after_ms {
            Some(ms) if ms > 0 => ms.clamp(1, MAX_EXPLICIT_COOLDOWN_MS),
            _ => apply_jitter(base_cooldown_for_failures(failures), (self.random)()),
        };
        let until_ms = now + jittered;
        inner.state.insert(
            harness_id.to_string(),
            HarnessCooldownState {
                consecutive_failures: failures,
                cooldown_until_ms: until_ms,
            },
        );
        // Log AFTER markFailure so we can report the window it produced.
        let status = CooldownStatus {
            cooled: true,
            until_ms,
            consecutive_failures: failures,
        };
        flush(&mut inner);
        status
    }

    /// `markSuccess`: clears the failure counter and any active cooldown.
    pub fn mark_success(&self, harness_id: &str) {
        let mut inner = self.inner.lock().unwrap();
        if inner.state.remove(harness_id).is_some() {
            flush(&mut inner);
        }
    }

    /// `hydrate`: adopt persisted windows that are still in the future, and
    /// install (or clear) the persistence sink. An expired entry restores
    /// nothing, so a box that was down a day comes up clean.
    pub fn hydrate(
        &self,
        entries: &BTreeMap<String, HarnessCooldownState>,
        persistence: Option<Arc<dyn CooldownPersistence>>,
    ) {
        let now = (self.now)();
        let mut inner = self.inner.lock().unwrap();
        for (harness_id, entry) in entries {
            if entry.cooldown_until_ms <= now {
                continue;
            }
            inner.state.insert(
                harness_id.clone(),
                HarnessCooldownState {
                    consecutive_failures: entry.consecutive_failures.max(1),
                    cooldown_until_ms: entry.cooldown_until_ms,
                },
            );
        }
        inner.persistence = persistence;
    }

    /// `snapshot`: current windows, for persistence and diagnostics.
    pub fn snapshot(&self) -> BTreeMap<String, HarnessCooldownState> {
        self.inner
            .lock()
            .unwrap()
            .state
            .clone()
            .into_iter()
            .collect()
    }

    /// `isCooledDown`. Past the window, `cooled=false` but the failure count
    /// is preserved so a near-immediate re-failure lengthens the backoff.
    pub fn is_cooled_down(&self, harness_id: &str) -> CooldownStatus {
        let now = (self.now)();
        let inner = self.inner.lock().unwrap();
        match inner.state.get(harness_id) {
            None => CooldownStatus {
                cooled: false,
                until_ms: 0,
                consecutive_failures: 0,
            },
            Some(s) => CooldownStatus {
                cooled: now < s.cooldown_until_ms,
                until_ms: s.cooldown_until_ms,
                consecutive_failures: s.consecutive_failures,
            },
        }
    }

    /// `clear`: drop all state AND persist the drop (the sink survives).
    pub fn clear(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.state.clear();
        flush(&mut inner);
    }
}

fn flush(inner: &mut Inner) {
    let Some(sink) = inner.persistence.clone() else {
        return;
    };
    let snapshot: BTreeMap<String, HarnessCooldownState> =
        inner.state.clone().into_iter().collect();
    // Contracted never to throw; belt and braces for a sink that breaks it.
    let _ = catch_unwind(AssertUnwindSafe(|| sink.save(&snapshot)));
}

pub fn default_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    fn fixed_store(now: &Arc<StdMutex<i64>>) -> CooldownStore {
        let n = Arc::clone(now);
        CooldownStore::new(move || 0.5, move || *n.lock().unwrap())
    }

    #[test]
    fn base_cooldown_doubles_from_150s_to_a_1h_cap() {
        assert_eq!(base_cooldown_for_failures(0), 0);
        assert_eq!(base_cooldown_for_failures(1), 150_000);
        assert_eq!(base_cooldown_for_failures(2), 300_000);
        assert_eq!(base_cooldown_for_failures(3), 600_000);
        assert_eq!(base_cooldown_for_failures(4), 1_200_000);
        assert_eq!(base_cooldown_for_failures(5), 2_400_000);
        assert_eq!(base_cooldown_for_failures(6), MAX_COOLDOWN_MS);
        assert_eq!(base_cooldown_for_failures(100), MAX_COOLDOWN_MS);
        assert_eq!(base_cooldown_for_failures(1_000_000), MAX_COOLDOWN_MS);
    }

    #[test]
    fn jitter_lower_mid_upper_and_bounds() {
        assert_eq!(apply_jitter(100_000, 0.0), 75_000);
        assert_eq!(apply_jitter(100_000, 0.5), 100_000);
        assert_eq!(apply_jitter(100_000, 0.999_999), 125_000);
        let lo = (BASE_COOLDOWN_MS as f64 * (1.0 - JITTER_RATIO)).floor() as i64;
        let hi = (BASE_COOLDOWN_MS as f64 * (1.0 + JITTER_RATIO)).ceil() as i64;
        for i in 0..1000 {
            let r = i as f64 / 1000.0;
            let out = apply_jitter(BASE_COOLDOWN_MS, r);
            assert!(out >= lo && out <= hi, "out {out} not in [{lo},{hi}]");
        }
    }

    #[test]
    fn untouched_id_is_not_cooled() {
        let now = Arc::new(StdMutex::new(1_000_000));
        let s = fixed_store(&now);
        assert_eq!(
            s.is_cooled_down("gemini"),
            CooldownStatus {
                cooled: false,
                until_ms: 0,
                consecutive_failures: 0
            }
        );
    }

    #[test]
    fn first_failure_arms_first_tier_and_expires_at_edge() {
        let now = Arc::new(StdMutex::new(1_000_000));
        let s = fixed_store(&now);
        let result = s.mark_failure("gemini", None);
        assert!(result.cooled);
        assert_eq!(result.consecutive_failures, 1);
        assert_eq!(result.until_ms, 1_000_000 + BASE_COOLDOWN_MS);
        *now.lock().unwrap() += BASE_COOLDOWN_MS - 1;
        assert!(s.is_cooled_down("gemini").cooled);
        *now.lock().unwrap() += 1;
        let after = s.is_cooled_down("gemini");
        assert!(!after.cooled);
        // Counter preserved across expiry — only success clears.
        assert_eq!(after.consecutive_failures, 1);
    }

    #[test]
    fn repeated_failures_double_to_cap() {
        let now = Arc::new(StdMutex::new(0));
        let s = fixed_store(&now);
        let mut widths = Vec::new();
        for _ in 0..8 {
            widths.push(s.mark_failure("gemini", None).until_ms);
        }
        assert_eq!(
            widths,
            vec![150_000, 300_000, 600_000, 1_200_000, 2_400_000, 3_600_000, 3_600_000, 3_600_000]
        );
    }

    #[test]
    fn success_clears_count_and_cooldown() {
        let now = Arc::new(StdMutex::new(0));
        let s = fixed_store(&now);
        s.mark_failure("gemini", None);
        s.mark_failure("gemini", None);
        assert_eq!(s.is_cooled_down("gemini").consecutive_failures, 2);
        s.mark_success("gemini");
        assert_eq!(
            s.is_cooled_down("gemini"),
            CooldownStatus {
                cooled: false,
                until_ms: 0,
                consecutive_failures: 0
            }
        );
        let r = s.mark_failure("gemini", None);
        assert_eq!(r.consecutive_failures, 1);
        assert_eq!(r.until_ms, BASE_COOLDOWN_MS);
    }

    #[test]
    fn refailure_after_expiry_continues_the_ladder() {
        let now = Arc::new(StdMutex::new(0));
        let s = fixed_store(&now);
        s.mark_failure("gemini", None);
        *now.lock().unwrap() += BASE_COOLDOWN_MS + 1;
        assert!(!s.is_cooled_down("gemini").cooled);
        let r = s.mark_failure("gemini", None);
        assert_eq!(r.consecutive_failures, 2);
        assert_eq!(r.until_ms - *now.lock().unwrap(), 300_000);
    }

    #[test]
    fn state_is_per_harness_id() {
        let now = Arc::new(StdMutex::new(0));
        let s = fixed_store(&now);
        for _ in 0..3 {
            s.mark_failure("gemini", None);
        }
        assert!(s.is_cooled_down("gemini").cooled);
        assert!(!s.is_cooled_down("pi").cooled);
        assert!(!s.is_cooled_down("claude").cooled);
    }

    #[test]
    fn clear_drops_everything() {
        let s = CooldownStore::new(|| 0.5, || 0);
        s.mark_failure("gemini", None);
        s.mark_failure("pi", None);
        s.clear();
        assert!(!s.is_cooled_down("gemini").cooled);
        assert!(!s.is_cooled_down("pi").cooled);
        assert!(s.snapshot().is_empty());
    }

    #[test]
    fn retry_after_is_exact_unclamped_ladder_free_and_unjittered() {
        let s = CooldownStore::new(|| 0.99, || 0);
        let r = s.mark_failure("gemini", Some(45_000));
        assert!(r.cooled);
        assert_eq!(r.consecutive_failures, 1);
        assert_eq!(r.until_ms, 45_000);
        // Explicit hints may exceed the ladder cap.
        let r = s.mark_failure("codex", Some(4 * 3_600_000));
        assert_eq!(r.until_ms, 4 * 3_600_000);
        assert!(r.until_ms > MAX_COOLDOWN_MS);
        // ...but are clamped to the 6 h explicit cap.
        let r = s.mark_failure("gemini", Some(86_400_000));
        assert_eq!(r.until_ms, MAX_EXPLICIT_COOLDOWN_MS);
    }

    #[test]
    fn ladder_stays_capped_and_failure_count_survives_retry_after() {
        let now = Arc::new(StdMutex::new(0));
        let s = fixed_store(&now);
        for _ in 0..12 {
            s.mark_failure("gemini", None);
        }
        assert_eq!(s.is_cooled_down("gemini").until_ms, MAX_COOLDOWN_MS);

        let now2 = Arc::new(StdMutex::new(0));
        let s2 = fixed_store(&now2);
        s2.mark_failure("gemini", Some(60_000));
        *now2.lock().unwrap() += 60_001;
        assert!(!s2.is_cooled_down("gemini").cooled);
        let r = s2.mark_failure("gemini", None);
        assert_eq!(r.consecutive_failures, 2);
        assert_eq!(r.until_ms - *now2.lock().unwrap(), 300_000);
    }

    #[test]
    fn zero_or_negative_retry_after_falls_back_to_ladder() {
        let s = CooldownStore::new(|| 0.5, || 0);
        assert_eq!(s.mark_failure("gemini", Some(0)).until_ms, BASE_COOLDOWN_MS);
        assert_eq!(s.mark_failure("codex", Some(-5)).until_ms, BASE_COOLDOWN_MS);
    }

    #[test]
    fn hydrate_adopts_open_windows_and_drops_expired_ones() {
        let now = Arc::new(StdMutex::new(1_000_000));
        let s = fixed_store(&now);
        let mut entries = BTreeMap::new();
        entries.insert(
            "codex".to_string(),
            HarnessCooldownState {
                consecutive_failures: 3,
                cooldown_until_ms: 1_060_000,
            },
        );
        entries.insert(
            "pi".to_string(),
            HarnessCooldownState {
                consecutive_failures: 3,
                cooldown_until_ms: 999_999,
            },
        );
        s.hydrate(&entries, None);
        let codex = s.is_cooled_down("codex");
        assert!(codex.cooled);
        assert_eq!(codex.consecutive_failures, 3);
        let pi = s.is_cooled_down("pi");
        assert!(!pi.cooled);
        assert_eq!(pi.consecutive_failures, 0);
    }

    #[test]
    fn persistence_writes_through_survives_clear_and_swallows_a_panicking_sink() {
        struct Sink {
            writes: StdMutex<Vec<BTreeMap<String, HarnessCooldownState>>>,
            boom: bool,
        }
        impl CooldownPersistence for Sink {
            fn save(&self, entries: &BTreeMap<String, HarnessCooldownState>) {
                if self.boom {
                    panic!("disk full");
                }
                self.writes.lock().unwrap().push(entries.clone());
            }
        }
        let sink = Arc::new(Sink {
            writes: StdMutex::new(Vec::new()),
            boom: false,
        });
        let s = CooldownStore::new(|| 0.5, || 0);
        s.hydrate(&BTreeMap::new(), Some(sink.clone()));
        s.mark_failure("codex", Some(60_000));
        assert_eq!(
            sink.writes.lock().unwrap().last().unwrap()["codex"],
            HarnessCooldownState {
                consecutive_failures: 1,
                cooldown_until_ms: 60_000
            }
        );
        // Clear persists the empty state and keeps the sink.
        s.clear();
        assert!(sink.writes.lock().unwrap().last().unwrap().is_empty());
        s.mark_failure("codex", Some(60_000));
        assert_eq!(sink.writes.lock().unwrap().len(), 3);

        // A success for an unknown id writes nothing.
        let before = sink.writes.lock().unwrap().len();
        s.mark_success("never-failed");
        assert_eq!(sink.writes.lock().unwrap().len(), before);

        // A panicking sink cannot break a turn.
        let boom = Arc::new(Sink {
            writes: StdMutex::new(Vec::new()),
            boom: true,
        });
        let s2 = CooldownStore::new(|| 0.5, || 0);
        s2.hydrate(&BTreeMap::new(), Some(boom));
        let r = s2.mark_failure("codex", None);
        assert!(r.cooled);
        assert!(s2.is_cooled_down("codex").cooled);
    }
}

//! Soft-deadline fitting for turns under a chain-wide wall-clock deadline
//! (src/orchestrator/softDeadline.ts, issue #668).
//!
//! A wake's hard cap is the time REMAINING before the chain deadline (#631),
//! recomputed per attempt. A soft deadline configured against the full
//! interactive hour is at or past that clamped cap as often as not, so it is
//! FITTED to each attempt's cap rather than dropped.

/// Share of an attempt's hard cap spent before the wrap-up nudge fires.
pub const CHAIN_SOFT_FRACTION: f64 = 0.8;

/// Smallest wrap-up window worth interrupting for. When fitting would leave
/// the nudge pass less than this before the hard kill, the interrupt costs a
/// process restart and buys nothing, so the soft deadline stays disarmed.
pub const MIN_CHAIN_WRAPUP_MS: i64 = 30_000;

/// The soft deadline one attempt should run with, given the configured soft
/// deadline and the hard cap that attempt was actually handed.
///
///   - disabled (None or <= 0)             → None (never overridden)
///   - no hard cap                         → the configured value
///   - configured value fits under the cap → the configured value
///   - otherwise                           → 80% of the cap, or None when that
///     leaves under MIN_CHAIN_WRAPUP_MS to wrap up in
pub fn fit_soft_timeout_to_cap(
    soft_timeout_ms: Option<i64>,
    hard_cap_ms: Option<i64>,
) -> Option<i64> {
    let soft = soft_timeout_ms?;
    if soft <= 0 {
        return None;
    }
    let Some(cap) = hard_cap_ms else {
        return Some(soft);
    };
    if soft < cap {
        return Some(soft);
    }
    let fitted = (cap as f64 * CHAIN_SOFT_FRACTION).floor() as i64;
    if fitted <= 0 || cap - fitted < MIN_CHAIN_WRAPUP_MS {
        return None;
    }
    Some(fitted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_issue_case_fits_to_80_percent() {
        assert_eq!(
            fit_soft_timeout_to_cap(Some(3_000_000), Some(1_800_000)),
            Some(1_440_000)
        );
    }

    #[test]
    fn a_soft_deadline_under_the_cap_is_left_as_configured() {
        assert_eq!(
            fit_soft_timeout_to_cap(Some(3_000_000), Some(3_600_000)),
            Some(3_000_000)
        );
        assert_eq!(
            fit_soft_timeout_to_cap(Some(60_000), Some(1_800_000)),
            Some(60_000)
        );
    }

    #[test]
    fn soft_equal_to_the_cap_is_fitted() {
        assert_eq!(
            fit_soft_timeout_to_cap(Some(1_800_000), Some(1_800_000)),
            Some(1_440_000)
        );
    }

    #[test]
    fn disabled_never_arms() {
        assert_eq!(fit_soft_timeout_to_cap(Some(0), Some(1_800_000)), None);
        assert_eq!(fit_soft_timeout_to_cap(Some(-1), Some(1_800_000)), None);
        assert_eq!(fit_soft_timeout_to_cap(None, Some(1_800_000)), None);
    }

    #[test]
    fn no_hard_cap_keeps_the_configured_value() {
        assert_eq!(
            fit_soft_timeout_to_cap(Some(3_000_000), None),
            Some(3_000_000)
        );
    }

    #[test]
    fn a_cap_too_short_for_a_useful_wrapup_disarms() {
        let smallest_useful = (MIN_CHAIN_WRAPUP_MS as f64 / (1.0 - CHAIN_SOFT_FRACTION)) as i64;
        assert_eq!(
            fit_soft_timeout_to_cap(Some(3_000_000), Some(smallest_useful)),
            Some((smallest_useful as f64 * CHAIN_SOFT_FRACTION).floor() as i64)
        );
        assert_eq!(
            fit_soft_timeout_to_cap(Some(3_000_000), Some(smallest_useful - 1_000)),
            None
        );
        assert_eq!(fit_soft_timeout_to_cap(Some(3_000_000), Some(5_000)), None);
    }

    #[test]
    fn fitted_value_always_leaves_the_wrapup_window() {
        for cap in [150_000i64, 600_000, 1_800_000, 3_600_000, 7_200_000] {
            let fitted = fit_soft_timeout_to_cap(Some(i64::MAX), Some(cap)).unwrap();
            assert!(fitted < cap);
            assert!(cap - fitted >= MIN_CHAIN_WRAPUP_MS);
        }
    }
}

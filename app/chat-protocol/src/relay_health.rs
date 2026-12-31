//! Publish-only relay health. Read subscriptions must always use `read_targets`.
//! Clock and jitter are supplied by the transport; this module owns no timers.
use serde::Serialize;
use std::collections::{HashMap, HashSet};

pub const READBACK_STRIKE_THRESHOLD: u64 = 5;
pub const QUARANTINE_BASE_MS: u64 = 180_000;
pub const QUARANTINE_MAX_MS: u64 = 900_000;
pub const MIN_PUBLISH_RELAYS: usize = 3;
pub const SLOW_RELAY_ACCEPT_MS: f64 = 2000.0;
pub const SLOW_RELAY_MIN_SAMPLES: u64 = 5;
pub const LATENCY_EWMA_ALPHA: f64 = 0.3;
pub const PROBE_INTERVAL_MS: u64 = 60_000;
pub const PUBLISH_CONFIRM_QUORUM: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum QuarantineReason {
    Dropping,
    Slow,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayHealthRecord {
    pub strikes: u64,
    pub confirmed: u64,
    pub dropped: u64,
    pub quarantined_until: u64,
    pub quarantine_count: u64,
    pub quarantine_reason: Option<QuarantineReason>,
    pub accept_ewma_ms: f64,
    pub accept_samples: u64,
}

impl RelayHealthRecord {
    pub fn score(&self) -> f64 {
        let total = self.confirmed + self.dropped;
        let ratio = if total == 0 {
            1.0
        } else {
            self.confirmed as f64 / total as f64
        };
        let penalty = self.strikes.min(READBACK_STRIKE_THRESHOLD) as f64
            / (READBACK_STRIKE_THRESHOLD * 10) as f64;
        (ratio - penalty).max(0.0)
    }
    fn quarantine(
        &mut self,
        reason: QuarantineReason,
        now: u64,
        jitter: f64,
        (base, longest): (u64, u64),
    ) {
        let span = base
            .saturating_mul(
                1_u64
                    .checked_shl(self.quarantine_count.min(63) as u32)
                    .unwrap_or(u64::MAX),
            )
            .min(longest);
        self.quarantined_until = now.saturating_add(jitter_ms(span, jitter));
        self.quarantine_count += 1;
        self.quarantine_reason = Some(reason);
        self.accept_samples = 0;
    }
}
fn jitter_ms(span: u64, factor: f64) -> u64 {
    // Production passes a fresh random factor in [0.75, 1.25]; injected for parity tests.
    (span as f64 * factor).round().max(0.0) as u64
}

pub struct RelayHealthTracker {
    /// The first quarantine, and the longest: each next one is twice as long.
    pub quarantine_ms: (u64, u64),
    relays: Vec<String>,
    health: HashMap<String, RelayHealthRecord>,
}
#[derive(Debug, Serialize)]
pub struct RelayReport {
    pub relay: String,
    pub score: f64,
    pub quarantined: bool,
    #[serde(flatten)]
    pub record: RelayHealthRecord,
}
impl RelayHealthTracker {
    pub fn new(relays: Vec<String>) -> Self {
        Self {
            quarantine_ms: (QUARANTINE_BASE_MS, QUARANTINE_MAX_MS),
            relays,
            health: HashMap::new(),
        }
    }
    pub fn set_relays(&mut self, relays: Vec<String>) {
        let live: HashSet<_> = relays.iter().collect();
        self.health.retain(|url, _| live.contains(url));
        self.relays = relays;
    }
    /// Quarantine never removes a read target or closes its warm socket.
    pub fn read_targets(&self) -> &[String] {
        &self.relays
    }
    pub fn record(&mut self, url: &str, confirmed: bool, now: u64, jitter: f64) {
        let r = self.health.entry(url.to_owned()).or_default();
        if confirmed {
            r.confirmed += 1;
            r.strikes = 0;
            if r.quarantined_until > now && r.quarantine_reason == Some(QuarantineReason::Dropping)
            {
                r.quarantined_until = 0;
            }
        } else {
            r.dropped += 1;
            r.strikes += 1;
            if r.strikes >= READBACK_STRIKE_THRESHOLD && r.quarantined_until <= now {
                r.strikes = 0;
                r.quarantine(QuarantineReason::Dropping, now, jitter, self.quarantine_ms);
            }
        }
    }
    pub fn record_accept(
        &mut self,
        url: &str,
        elapsed_ms: f64,
        accepted: bool,
        now: u64,
        jitter: f64,
    ) {
        let r = self.health.entry(url.to_owned()).or_default();
        let sample = if accepted {
            elapsed_ms.max(0.0)
        } else {
            elapsed_ms.max(SLOW_RELAY_ACCEPT_MS * 2.0)
        };
        r.accept_ewma_ms = if r.accept_samples == 0 && r.accept_ewma_ms == 0.0 {
            sample
        } else {
            LATENCY_EWMA_ALPHA * sample + (1.0 - LATENCY_EWMA_ALPHA) * r.accept_ewma_ms
        };
        r.accept_samples += 1;
        if r.accept_samples >= SLOW_RELAY_MIN_SAMPLES
            && r.accept_ewma_ms > SLOW_RELAY_ACCEPT_MS
            && r.quarantined_until <= now
        {
            r.quarantine(QuarantineReason::Slow, now, jitter, self.quarantine_ms);
        }
    }
    pub fn is_quarantined(&self, url: &str, now: u64) -> bool {
        self.health
            .get(url)
            .is_some_and(|r| r.quarantined_until > now)
    }
    fn ranked(&self) -> Vec<String> {
        let mut ranked = self.relays.clone();
        ranked.sort_by(|a, b| {
            let score = |url: &str| self.health.get(url).map_or(1.0, RelayHealthRecord::score);
            let diff = score(b) - score(a);
            if diff.abs() > 1e-9 {
                diff.partial_cmp(&0.0).unwrap_or(std::cmp::Ordering::Equal)
            } else {
                a.encode_utf16().cmp(b.encode_utf16())
            }
        });
        ranked
    }
    pub fn probe_eligible_relays(&self, now: u64) -> Vec<String> {
        self.ranked()
            .into_iter()
            .filter(|url| {
                self.is_quarantined(url, now)
                    && self.health[url].quarantine_reason == Some(QuarantineReason::Dropping)
            })
            .collect()
    }
    pub fn release_from_probe(&mut self, url: &str, now: u64) -> bool {
        let Some(r) = self.health.get_mut(url) else {
            return false;
        };
        if r.quarantine_reason != Some(QuarantineReason::Dropping) || r.quarantined_until <= now {
            return false;
        }
        r.quarantined_until = 0;
        r.accept_samples = 0;
        true
    }
    pub fn publish_targets(&self, now: u64) -> Vec<String> {
        let ranked = self.ranked();
        let mut active: Vec<_> = ranked
            .iter()
            .filter(|url| !self.is_quarantined(url, now))
            .cloned()
            .collect();
        if active.len() >= MIN_PUBLISH_RELAYS {
            return active;
        }
        // A slow relay still stores, so prefer it over a dropping spare.
        for reason in [QuarantineReason::Slow, QuarantineReason::Dropping] {
            for url in &ranked {
                if active.len() >= MIN_PUBLISH_RELAYS {
                    return active;
                }
                if self.is_quarantined(url, now)
                    && self.health[url].quarantine_reason == Some(reason)
                {
                    active.push(url.clone());
                }
            }
        }
        active
    }
    pub fn report(&self, now: u64) -> Vec<RelayReport> {
        self.ranked()
            .into_iter()
            .map(|relay| {
                let record = self.health.get(&relay).cloned().unwrap_or_default();
                RelayReport {
                    score: record.score(),
                    quarantined: self.is_quarantined(&relay, now),
                    relay,
                    record,
                }
            })
            .collect()
    }
}

/// One warm-spare read per inbound cadence window, independent of publish volume.
/// The transport must finish every started probe, including error/timeout paths.
#[derive(Default)]
pub struct RelayRecovery {
    known_events: HashMap<String, String>,
    next_probe_at: Option<u64>,
    running: Option<ProbeRequest>,
    cursor: usize,
    closed: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeRequest {
    pub relay: String,
    pub event_id: String,
}
impl RelayRecovery {
    /// Call only after a relay-specific read-back has confirmed this exact event.
    pub fn confirmed(&mut self, relay: &str, event_id: &str) {
        self.known_events
            .insert(relay.to_owned(), event_id.to_owned());
    }
    pub fn set_relays(&mut self, relays: &[String]) {
        self.known_events.retain(|url, _| relays.contains(url));
    }
    pub fn begin_probe(
        &mut self,
        health: &RelayHealthTracker,
        now: u64,
        jitter: f64,
    ) -> Option<ProbeRequest> {
        if self.closed || self.running.is_some() {
            return None;
        }
        let Some(next) = self.next_probe_at else {
            self.next_probe_at = Some(now.saturating_add(jitter_ms(PROBE_INTERVAL_MS, jitter)));
            return None;
        };
        if now < next {
            return None;
        }
        self.next_probe_at = Some(now.saturating_add(jitter_ms(PROBE_INTERVAL_MS, jitter)));
        let candidates: Vec<_> = health
            .probe_eligible_relays(now)
            .into_iter()
            .filter(|url| self.known_events.contains_key(url))
            .collect();
        if candidates.is_empty() {
            return None;
        }
        let relay = candidates[self.cursor % candidates.len()].clone();
        self.cursor = self.cursor.wrapping_add(1);
        let request = ProbeRequest {
            event_id: self.known_events[&relay].clone(),
            relay,
        };
        self.running = Some(request.clone());
        Some(request)
    }
    pub fn finish_probe(&mut self, health: &mut RelayHealthTracker, found: bool, now: u64) -> bool {
        let Some(request) = self.running.take() else {
            return false;
        };
        if self.closed || !health.read_targets().contains(&request.relay) {
            return false;
        }
        found && health.release_from_probe(&request.relay, now)
    }
    pub fn close(&mut self) {
        self.closed = true;
        self.running = None;
        self.known_events.clear();
    }
}
#[cfg(test)]
mod tests;

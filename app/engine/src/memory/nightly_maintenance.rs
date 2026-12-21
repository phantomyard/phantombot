//! The nightly's housekeeping on the memory DATABASE
//! (src/lib/nightlyMaintenance.ts), ported for R1e part 3 (#861).

use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::SystemTime;

use regex::Regex;

use super::api::{DrawerKind, Result};
use super::drawers::DrawerStatus;
use super::heartbeat::scheduler_commitment;
use super::journal_render::{render_closed_days, JournalRenderResult, JOURNAL_BACKLOG_ALARM_DAYS};
use super::store;
use super::store::SqliteMemoryStore;
use crate::js;

fn commitment_prefix() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)^\s*\[commitment\]\s*").unwrap())
}
fn stamp_suffix() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"\s*·\s*\d{1,2}:\d{2}Z\s*$").unwrap())
}
fn ws_run() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"\s+").unwrap())
}

/// `normaliseCommitment`: what two copies of one commitment share.
pub fn normalise_commitment(content: &str) -> String {
    let s = commitment_prefix().replace(content, "").to_string();
    let s = stamp_suffix().replace(&s, "").to_string();
    let s = ws_run().replace_all(s.trim(), " ").to_string();
    s.to_lowercase()
}

fn alnum_count(s: &str) -> usize {
    s.chars().filter(|c| c.is_alphanumeric()).count()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CommitmentHygieneResult {
    pub empty: usize,
    pub scheduler: usize,
    pub duplicate: usize,
}

/// `expireJunkCommitments`: expire empty, scheduler-format and exact
/// duplicate ACTIVE commitments (the newest survives). Idempotent.
pub fn expire_junk_commitments(
    store: &SqliteMemoryStore,
    persona: &str,
) -> Result<CommitmentHygieneResult> {
    let mut r = CommitmentHygieneResult::default();
    let mut groups: HashMap<String, Vec<(usize, super::drawers::DrawerEntry)>> = HashMap::new();
    let entries = store.drawer_list(persona, Some(DrawerKind::Commitments))?;
    for (idx, e) in entries.into_iter().enumerate() {
        if e.status != DrawerStatus::Active {
            continue;
        }
        let norm = normalise_commitment(&e.content);
        if alnum_count(&norm) < 3 {
            store.drawer_set_status(&e.id, DrawerStatus::Expired)?;
            r.empty += 1;
        } else if scheduler_commitment().is_match(&e.content) {
            store.drawer_set_status(&e.id, DrawerStatus::Expired)?;
            r.scheduler += 1;
        } else {
            groups.entry(norm).or_default().push((idx, e));
        }
    }
    for (_, mut g) in groups {
        if g.len() < 2 {
            continue;
        }
        g.sort_by(|(ia, a), (ib, b)| {
            let num = |s: &str| js::parse_iso(s).filter(|x| !x.is_nan()).unwrap_or(0.0);
            // b - a (newest first), then b.lastReaffirmed - a.lastReaffirmed.
            let first = num(&b.asserted_at).partial_cmp(&num(&a.asserted_at));
            match first {
                Some(std::cmp::Ordering::Equal) | None => {
                    let second =
                        num(&b.last_reaffirmed_at).partial_cmp(&num(&a.last_reaffirmed_at));
                    match second {
                        Some(std::cmp::Ordering::Equal) | None => ia.cmp(ib),
                        Some(o) => o,
                    }
                }
                Some(o) => o,
            }
        });
        for (_, e) in g.iter().skip(1) {
            store.drawer_set_status(&e.id, DrawerStatus::Expired)?;
            r.duplicate += 1;
        }
    }
    Ok(r)
}

#[derive(Debug, Clone, Default)]
pub struct MaintenanceResult {
    pub dormant: usize,
    pub commitment_hygiene: Option<CommitmentHygieneResult>,
    pub journal: Option<JournalRenderResult>,
    pub errors: Vec<String>,
}

/// `runMemoryMaintenance`: dormancy sweep, commitment hygiene and journal
/// render (the snapshot stage lands with `dbBackup`, R1f). Never throws —
/// failures are returned. Each stage is independent and its error is
/// collected separately, as the TS try/catch blocks are: a database open
/// failure contributes one error per stage and later stages still run.
pub fn run_memory_maintenance(
    db_path: &std::path::Path,
    persona: &str,
    persona_dir: Option<&std::path::Path>,
    now: SystemTime,
    skip_render: bool,
    index_path: Option<&std::path::Path>,
) -> MaintenanceResult {
    let mut result = MaintenanceResult::default();

    match store::open(db_path).and_then(|s| s.drawer_sweep_dormant(persona, now)) {
        Ok(moved) => result.dormant = moved.len(),
        Err(e) => {
            result.errors.push(format!("dormancy sweep: {e}"));
            crate::log::warn(
                "nightly: dormancy sweep failed",
                &[("error", serde_json::json!(e.to_string()))],
            );
        }
    }

    match store::open(db_path).and_then(|s| expire_junk_commitments(&s, persona)) {
        Ok(h) => result.commitment_hygiene = Some(h),
        Err(e) => {
            result.errors.push(format!("commitment hygiene: {e}"));
            crate::log::warn(
                "nightly: commitment hygiene failed",
                &[("error", serde_json::json!(e.to_string()))],
            );
        }
    }

    if let Some(dir) = persona_dir {
        if !skip_render {
            let today: String = js::iso(js::ms_of(now)).chars().take(10).collect();
            let render = store::open(db_path)
                .and_then(|s| render_closed_days(&s, dir, persona, &today, now, index_path));
            match render {
                Ok(j) => {
                    for date in &j.failed {
                        result.errors.push(format!(
                            "journal render {date}: artefact did not verify (rows kept)"
                        ));
                    }
                    if j.backlog_days > JOURNAL_BACKLOG_ALARM_DAYS {
                        result.errors.push(format!(
                            "journal: {} closed day(s) still unrendered — run 'phantombot memory journal --render'",
                            j.backlog_days
                        ));
                    }
                    result.journal = Some(j);
                }
                Err(e) => {
                    result.errors.push(format!("journal render: {e}"));
                    crate::log::warn(
                        "nightly: journal render failed",
                        &[("error", serde_json::json!(e.to_string()))],
                    );
                }
            }
        }
    }
    result
}

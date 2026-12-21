//! Nightly compaction (src/lib/nightlyCompact.ts plus `buildCompactionPrompt`
//! from src/lib/nightly.ts).
//!
//! The distill and kb stages only ever APPEND. Compaction is the other half:
//! it prunes an over-budget file (today just `MEMORY.md`).
//!
//! Three rules shape the design:
//!
//!   1. NOTHING IS EVER DELETED. Every pass copies the file's exact bytes to
//!      `memory/archive/<YYYY-MM-DD>/` before the stage rewrites it. A later
//!      pass gets its OWN pre-image, never reusing an earlier one.
//!   2. A PASS THAT EATS TOO MUCH IS REVERTED, not surfaced-and-kept. A
//!      rewrite over `maxShrinkPct`, or one that empties/removes the file, is
//!      rolled back from the archive copy and recorded as `reverted`.
//!   3. ONLY OVER-BUDGET FILES ARE TOUCHED. The shrink allowance itself is
//!      never overridable by the persona's budget file.
//!
//! Daily files and drawers are NOT in scope (see the TS header for #461).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::log;
use crate::turn::cooldown_persist::write_file_atomic;
use crate::turn::nightly::nightly_preamble;

/// 16KB of orientation text is already ~4k tokens on EVERY turn.
pub const MEMORY_BUDGET_BYTES: u64 = 16 * 1024;
/// Optional per-persona override, e.g. `{"MEMORY.md": 32768}`.
pub const BUDGET_OVERRIDE_FILE: &str = "memory/.compaction-budgets.json";

/// `CompactionKind`: the legacy `"daily"` member can still appear in old
/// ledger records, so persisted values pass through as strings.
pub type CompactionKind = String;

#[derive(Debug, Clone, PartialEq)]
pub struct CompactionBudget {
    /// Persona-relative path, e.g. `MEMORY.md`.
    pub path: String,
    pub kind: CompactionKind,
    /// Compaction is considered only once the file exceeds this many bytes.
    pub budget_bytes: u64,
    /// Largest share of the file a single pass may remove. Exceeding it reverts.
    pub max_shrink_pct: f64,
}

pub fn default_budgets() -> Vec<CompactionBudget> {
    vec![CompactionBudget {
        path: "MEMORY.md".to_string(),
        kind: "memory".to_string(),
        budget_bytes: MEMORY_BUDGET_BYTES,
        max_shrink_pct: 40.0,
    }]
}

/// Merge the persona's optional budget overrides over the defaults. Only the
/// byte budget is overridable — `maxShrinkPct` is a safety guard.
pub fn resolve_budgets(persona_dir: &Path) -> Vec<CompactionBudget> {
    let base = default_budgets();
    let p = persona_dir.join(BUDGET_OVERRIDE_FILE);
    if !p.exists() {
        return base;
    }
    let parsed: Value = match fs::read_to_string(&p)
        .map_err(|e| e.to_string())
        .and_then(|s| serde_json::from_str(&s).map_err(|e| e.to_string()))
    {
        Ok(v) => v,
        Err(e) => {
            log::warn(
                "nightly: budget override unreadable; using defaults",
                &[
                    ("path", Value::from(p.display().to_string())),
                    ("error", Value::from(e)),
                ],
            );
            return base;
        }
    };
    let Some(raw) = parsed.as_object() else {
        return base;
    };
    base.into_iter()
        .map(|b| {
            let v = raw.get(&b.path).and_then(Value::as_f64);
            match v {
                Some(x) if x.is_finite() && x > 0.0 => CompactionBudget {
                    budget_bytes: x.floor() as u64,
                    ..b
                },
                _ => b,
            }
        })
        .collect()
}

/// One file this sweep intends to compact.
#[derive(Debug, Clone, PartialEq)]
pub struct CompactionCandidate {
    pub path: String,
    pub kind: CompactionKind,
    pub budget_bytes: u64,
    pub max_shrink_pct: f64,
    pub abs_path: PathBuf,
    pub size_bytes: u64,
}

/// Which files are over budget right now.
pub fn compaction_candidates(persona_dir: &Path) -> Vec<CompactionCandidate> {
    compaction_candidates_with(persona_dir, None)
}

pub fn compaction_candidates_with(
    persona_dir: &Path,
    budgets: Option<&[CompactionBudget]>,
) -> Vec<CompactionCandidate> {
    let resolved;
    let budgets = match budgets {
        Some(b) => b,
        None => {
            resolved = resolve_budgets(persona_dir);
            &resolved
        }
    };
    let mut out = Vec::new();
    for b in budgets {
        let abs_path = persona_dir.join(&b.path);
        let Ok(meta) = fs::metadata(&abs_path) else {
            continue; // a drawer that has never been written is not a candidate
        };
        let size = meta.len();
        if size > b.budget_bytes {
            out.push(CompactionCandidate {
                path: b.path.clone(),
                kind: b.kind.clone(),
                budget_bytes: b.budget_bytes,
                max_shrink_pct: b.max_shrink_pct,
                abs_path,
                size_bytes: size,
            });
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Archive
// ---------------------------------------------------------------------------

pub fn archive_dir_path(persona_dir: &Path, stamp: &str) -> PathBuf {
    persona_dir.join("memory").join("archive").join(stamp)
}

/// Copy a file's exact bytes into `memory/archive/<stamp>/` and return the
/// archive path. Every pass gets its OWN copy: a second same-day pass lands
/// beside its predecessor rather than over it.
pub fn archive_for_compaction(
    persona_dir: &Path,
    candidate: &CompactionCandidate,
    stamp: &str,
) -> io::Result<PathBuf> {
    let dir = archive_dir_path(persona_dir, stamp);
    fs::create_dir_all(&dir)?;
    let base = candidate.path.replace(['\\', '/'], "__");
    let mut dest = dir.join(&base);
    for n in 2..1000 {
        if !dest.exists() {
            break;
        }
        let stem = if let Some(s) = base.strip_suffix(".md") {
            format!("{s}.{n}.md")
        } else {
            format!("{base}.{n}")
        };
        dest = dir.join(stem);
    }
    fs::copy(&candidate.abs_path, &dest)?;
    Ok(dest)
}

/// Put the archived bytes back over the live file, atomically.
pub fn restore_from_archive(archive_path: &Path, abs_path: &Path) -> io::Result<()> {
    let body = fs::read_to_string(archive_path)?;
    write_file_atomic(abs_path, &body)
}

// ---------------------------------------------------------------------------
// Verdict
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionStatus {
    Compacted,
    Unchanged,
    Grew,
    Reverted,
}

impl CompactionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            CompactionStatus::Compacted => "compacted",
            CompactionStatus::Unchanged => "unchanged",
            CompactionStatus::Grew => "grew",
            CompactionStatus::Reverted => "reverted",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CompactionOutcome {
    pub path: String,
    pub kind: CompactionKind,
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub status: CompactionStatus,
    pub note: Option<String>,
}

pub fn compaction_verdict(
    candidate: &CompactionCandidate,
    bytes_after: u64,
) -> (CompactionStatus, Option<String>) {
    if bytes_after == 0 {
        return (
            CompactionStatus::Reverted,
            Some("pass emptied the file".to_string()),
        );
    }
    if bytes_after > candidate.size_bytes {
        return (CompactionStatus::Grew, None);
    }
    if bytes_after == candidate.size_bytes {
        return (CompactionStatus::Unchanged, None);
    }
    let removed_pct =
        ((candidate.size_bytes - bytes_after) as f64 / candidate.size_bytes as f64) * 100.0;
    if removed_pct > candidate.max_shrink_pct {
        return (
            CompactionStatus::Reverted,
            Some(format!(
                "pass removed {:.1}% (limit {}%)",
                removed_pct,
                format_pct(candidate.max_shrink_pct)
            )),
        );
    }
    (CompactionStatus::Compacted, None)
}

/// JS `Number#toString` for the small integers `maxShrinkPct` holds: `40`,
/// not `40.0` or `40.00`.
fn format_pct(v: f64) -> String {
    if v.fract() == 0.0 && v.is_finite() && v.abs() < 1e21 {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}

/// Stat the rewritten file, judge it, and roll it back if the verdict says so.
/// A file that has vanished entirely is treated like an emptied one.
pub fn settle_compaction(
    candidate: &CompactionCandidate,
    archive_path: &Path,
) -> CompactionOutcome {
    let bytes_after = fs::metadata(&candidate.abs_path)
        .map(|m| m.len())
        .unwrap_or(0);
    let (status, note) = compaction_verdict(candidate, bytes_after);
    if status == CompactionStatus::Reverted {
        if let Err(e) = restore_from_archive(archive_path, &candidate.abs_path) {
            log::warn(
                "nightly: compaction rollback failed",
                &[
                    ("path", Value::from(candidate.path.clone())),
                    ("error", Value::from(e.to_string())),
                ],
            );
        }
        log::warn(
            "nightly: compaction reverted",
            &[
                ("path", Value::from(candidate.path.clone())),
                ("before", Value::from(candidate.size_bytes)),
                ("after", Value::from(bytes_after)),
                ("note", Value::from(note.clone().unwrap_or_default())),
            ],
        );
        return CompactionOutcome {
            path: candidate.path.clone(),
            kind: candidate.kind.clone(),
            bytes_before: candidate.size_bytes,
            bytes_after: candidate.size_bytes,
            status,
            note,
        };
    }
    CompactionOutcome {
        path: candidate.path.clone(),
        kind: candidate.kind.clone(),
        bytes_before: candidate.size_bytes,
        bytes_after,
        status,
        note,
    }
}

/// One line per file, for the sweep's stdout.
pub fn format_compaction_summary(outcomes: &[CompactionOutcome]) -> String {
    if outcomes.is_empty() {
        return "nightly: compaction — nothing over budget\n".to_string();
    }
    let before: u64 = outcomes.iter().map(|o| o.bytes_before).sum();
    let after: u64 = outcomes.iter().map(|o| o.bytes_after).sum();
    let lines: Vec<String> = outcomes
        .iter()
        .map(|o| {
            format!(
                "  {}: {} → {} bytes ({}{})",
                o.path,
                o.bytes_before,
                o.bytes_after,
                o.status.as_str(),
                o.note
                    .as_ref()
                    .map(|n| format!(" — {n}"))
                    .unwrap_or_default()
            )
        })
        .collect();
    format!(
        "nightly: compaction — {} file(s), {} → {} bytes\n{}\n",
        outcomes.len(),
        before,
        after,
        lines.join("\n")
    )
}

// ---------------------------------------------------------------------------
// Prompt
// ---------------------------------------------------------------------------

const COMPACTION_KIND_BODY_MEMORY: &str = r###"MEMORY.md is loaded into context on EVERY turn, so every byte is
    rent. Prune it: drop "## Recent" bullets that are stale, superseded, or now
    have a permanent home in a drawer or KB note; collapse anything that has
    bloated into prose down to one line plus a [[pointer]]. Do NOT remove
    standing facts about your owner, trust rules, or infrastructure state that
    has no home elsewhere — move those, don't delete them."###;

fn compaction_kind_body(kind: &str) -> &'static str {
    match kind {
        "memory" => COMPACTION_KIND_BODY_MEMORY,
        _ => COMPACTION_KIND_BODY_MEMORY,
    }
}

/// Build the compaction stage prompt. Runs ONCE per sweep (not once per date).
pub fn build_compaction_prompt(
    persona_name: &str,
    today: &str,
    candidates: &[&CompactionCandidate],
    archive_dir: &str,
) -> String {
    let list = candidates
        .iter()
        .map(|c| {
            let body: String = compaction_kind_body(&c.kind)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            format!(
                "  - {} — {} bytes (budget {})\n    {}",
                c.path, c.size_bytes, c.budget_bytes, body
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        r###"{}

STAGE: COMPACT (shrink what has grown past its budget)

The distill and kb stages only append. This stage is the other half: it removes
what is dead, duplicated, or has a permanent home elsewhere. It runs alone —
no sibling stage is writing right now.

Every file below has ALREADY been copied verbatim to {}, so a
mistake is recoverable. Do not read, write or clean up that directory.

Files over budget:
{}

Rules that apply to all of them:
  - Rewrite a file IN PLACE. Never delete a file, never move one, never create
    a new file to replace one.
  - Keep the file's existing shape: same headings, same ordering, same style.
    A reader should see the same document with less in it.
  - A pass that removes more than its allowance is automatically reverted by
    phantombot, so aim to prune, not to rebuild from scratch.
  - When you are unsure whether something is still live, KEEP IT. Another
    night will get it.

Finish with one line per file: path, roughly what you removed, and what you
deliberately kept."###,
        nightly_preamble(persona_name, today),
        archive_dir,
        list
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static N: AtomicUsize = AtomicUsize::new(0);

    fn tmp() -> PathBuf {
        let n = N.fetch_add(1, Ordering::SeqCst);
        let d = std::env::temp_dir().join(format!(
            "phantombot-compact-{}-{}-{}",
            std::process::id(),
            n,
            rand::random::<u32>()
        ));
        fs::create_dir_all(d.join("memory")).unwrap();
        d
    }

    fn big(n: usize) -> String {
        "x".repeat(n)
    }

    fn candidate(abs_path: PathBuf, size: u64, max_shrink_pct: f64) -> CompactionCandidate {
        CompactionCandidate {
            path: "MEMORY.md".into(),
            kind: "memory".into(),
            budget_bytes: 10,
            max_shrink_pct,
            abs_path,
            size_bytes: size,
        }
    }

    #[test]
    fn candidates_pick_only_files_over_budget() {
        let dir = tmp();
        fs::write(dir.join("MEMORY.md"), big(20 * 1024)).unwrap();
        fs::write(dir.join("memory/decisions.md"), big(1024)).unwrap();
        let got = compaction_candidates(&dir);
        assert_eq!(
            got.iter().map(|c| c.path.as_str()).collect::<Vec<_>>(),
            vec!["MEMORY.md"]
        );
        assert_eq!(got[0].kind, "memory");
        assert_eq!(got[0].size_bytes, 20 * 1024);
        assert_eq!(got[0].max_shrink_pct, 40.0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_files_are_not_candidates() {
        let dir = tmp();
        assert!(compaction_candidates(&dir).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn over_budget_drawer_and_daily_files_are_never_candidates() {
        let dir = tmp();
        fs::write(dir.join("memory/commitments.md"), big(700 * 1024)).unwrap();
        fs::write(dir.join("memory/decisions.md"), big(700 * 1024)).unwrap();
        fs::write(dir.join("memory/2026-01-01.md"), big(64 * 1024)).unwrap();
        fs::write(dir.join("memory/2020-01-01.md"), big(512 * 1024)).unwrap();
        assert!(compaction_candidates(&dir).is_empty());
        assert_eq!(
            default_budgets()
                .iter()
                .map(|b| b.path.as_str())
                .collect::<Vec<_>>(),
            vec!["MEMORY.md"]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn override_raises_a_byte_budget_but_never_the_shrink_guard() {
        let dir = tmp();
        fs::write(
            dir.join(BUDGET_OVERRIDE_FILE),
            r#"{"MEMORY.md": 99999, "maxShrinkPct": 100}"#,
        )
        .unwrap();
        let b = resolve_budgets(&dir);
        let mem = b.iter().find(|x| x.path == "MEMORY.md").unwrap();
        assert_eq!(mem.budget_bytes, 99_999);
        assert_eq!(mem.max_shrink_pct, 40.0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unreadable_override_falls_back_to_defaults() {
        let dir = tmp();
        fs::write(dir.join(BUDGET_OVERRIDE_FILE), "{not json").unwrap();
        assert_eq!(resolve_budgets(&dir), default_budgets());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn verdict_classifies_each_outcome() {
        let c = candidate(PathBuf::from("/nope"), 100, 40.0);
        assert_eq!(compaction_verdict(&c, 80).0, CompactionStatus::Compacted);
        assert_eq!(compaction_verdict(&c, 100).0, CompactionStatus::Unchanged);
        assert_eq!(compaction_verdict(&c, 120).0, CompactionStatus::Grew);
        assert_eq!(compaction_verdict(&c, 0).0, CompactionStatus::Reverted);
    }

    #[test]
    fn shrinking_past_the_allowance_reverts_at_the_boundary_it_does_not() {
        let c = candidate(PathBuf::from("/nope"), 100, 40.0);
        assert_eq!(compaction_verdict(&c, 60).0, CompactionStatus::Compacted);
        let (status, note) = compaction_verdict(&c, 59);
        assert_eq!(status, CompactionStatus::Reverted);
        assert!(note.unwrap().contains("limit 40%"));
    }

    #[test]
    fn the_shrink_allowance_is_read_off_the_candidate() {
        let c = candidate(PathBuf::from("/nope"), 1000, 90.0);
        assert_eq!(compaction_verdict(&c, 100).0, CompactionStatus::Compacted);
        assert_eq!(compaction_verdict(&c, 99).0, CompactionStatus::Reverted);
    }

    #[test]
    fn archive_copies_exact_bytes_before_a_pass() {
        let dir = tmp();
        let p = dir.join("MEMORY.md");
        fs::write(&p, "original").unwrap();
        let archived =
            archive_for_compaction(&dir, &candidate(p.clone(), 8, 40.0), "2026-08-20").unwrap();
        assert!(archived.starts_with(archive_dir_path(&dir, "2026-08-20")));
        assert_eq!(fs::read_to_string(&archived).unwrap(), "original");
        assert_eq!(fs::read_to_string(&p).unwrap(), "original");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pass_within_allowance_is_kept_and_accounted() {
        let dir = tmp();
        let p = dir.join("MEMORY.md");
        fs::write(&p, big(100)).unwrap();
        let c = candidate(p.clone(), 100, 40.0);
        let archived = archive_for_compaction(&dir, &c, "2026-08-20").unwrap();
        fs::write(&p, big(70)).unwrap();
        let o = settle_compaction(&c, &archived);
        assert_eq!(o.status, CompactionStatus::Compacted);
        assert_eq!(o.bytes_before, 100);
        assert_eq!(o.bytes_after, 70);
        assert_eq!(fs::metadata(&p).unwrap().len(), 70);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn over_eager_pass_is_rolled_back_from_the_archive() {
        let dir = tmp();
        let p = dir.join("MEMORY.md");
        let original = "keep me".repeat(20);
        fs::write(&p, &original).unwrap();
        let size = fs::metadata(&p).unwrap().len();
        let c = candidate(p.clone(), size, 40.0);
        let archived = archive_for_compaction(&dir, &c, "2026-08-20").unwrap();
        fs::write(&p, "oops").unwrap();
        let o = settle_compaction(&c, &archived);
        assert_eq!(o.status, CompactionStatus::Reverted);
        assert_eq!(o.bytes_after, o.bytes_before);
        assert_eq!(fs::read_to_string(&p).unwrap(), original);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn second_same_day_pass_archives_its_own_pre_image() {
        let dir = tmp();
        let p = dir.join("MEMORY.md");
        fs::write(&p, "A".repeat(100)).unwrap();
        let first =
            archive_for_compaction(&dir, &candidate(p.clone(), 100, 40.0), "2026-08-20").unwrap();
        fs::write(&p, "B".repeat(70)).unwrap();
        let c2 = candidate(p.clone(), 70, 40.0);
        let second = archive_for_compaction(&dir, &c2, "2026-08-20").unwrap();
        assert_ne!(second, first);
        assert_eq!(fs::read_to_string(&second).unwrap(), "B".repeat(70));
        assert_eq!(fs::read_to_string(&first).unwrap(), "A".repeat(100));
        fs::write(&p, "C").unwrap();
        let o = settle_compaction(&c2, &second);
        assert_eq!(o.status, CompactionStatus::Reverted);
        assert_eq!(fs::read_to_string(&p).unwrap(), "B".repeat(70));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_deleted_by_the_pass_is_restored() {
        let dir = tmp();
        let p = dir.join("MEMORY.md");
        fs::write(&p, "content").unwrap();
        let c = candidate(p.clone(), 7, 40.0);
        let archived = archive_for_compaction(&dir, &c, "2026-08-20").unwrap();
        fs::remove_file(&p).unwrap();
        let o = settle_compaction(&c, &archived);
        assert_eq!(o.status, CompactionStatus::Reverted);
        assert_eq!(fs::read_to_string(&p).unwrap(), "content");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn summary_reports_totals_and_per_file_bytes() {
        let s = format_compaction_summary(&[CompactionOutcome {
            path: "MEMORY.md".into(),
            kind: "memory".into(),
            bytes_before: 100,
            bytes_after: 60,
            status: CompactionStatus::Compacted,
            note: None,
        }]);
        assert!(s.contains("100 → 60 bytes"));
        assert!(s.contains("MEMORY.md"));
        assert!(format_compaction_summary(&[]).contains("nothing over budget"));
    }

    #[test]
    fn compaction_prompt_matches_typescript_sha256() {
        use sha2::{Digest, Sha256};
        let c = CompactionCandidate {
            path: "MEMORY.md".into(),
            kind: "memory".into(),
            budget_bytes: 16384,
            max_shrink_pct: 40.0,
            abs_path: PathBuf::from("/x"),
            size_bytes: 20480,
        };
        let refs = vec![&c];
        let p = build_compaction_prompt("__PERSONA__", "__TODAY__", &refs, "/ARCHIVE");
        let hex: String = Sha256::digest(p.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(
            hex,
            "e3dae4cef941633b59798277d057e5c97473a5830e3eb35a0eaa28e15121f566"
        );
    }
}

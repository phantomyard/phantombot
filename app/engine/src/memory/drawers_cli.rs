//! `phantombot memory drawers` (src/cli/memory.ts `runMemoryDrawers`, R1):
//! show the ranked drawer rows every turn is shown; file one, close a
//! commitment (--discharge / --expire), export / import the markdown
//! drawers, retire filed files, or project them with --sync.
//!
//! Behind `PHANTOMYARD_CONTRACT_ROUTE=memory` until R9, like the other R1
//! writes: the TypeScript engine stays the live writer of the memory db.

use std::io::Read;
use std::path::Path;
use std::time::SystemTime;

use super::api::{DrawerKind, FactSource, JournalSource};
use super::drawer_export::{self, ExportOptions};
use super::drawer_import::{self, ImportOutcome};
use super::drawer_index::sync_drawer_index;
use super::drawer_retire;
use super::drawer_sync;
use super::drawers::{self, DrawerEntry, DrawerStatus};
use super::journal_ingest;
use super::store::{self, SqliteMemoryStore};
use crate::cli::{Parsed, RawStr};
use crate::vault::out;

const HAND_OVER: i32 = i32::MIN;

/// `Number(s)` for the CLI's `--limit` / `--offset`: trimmed empty = 0,
/// anything `Number` would not read as finite gives `None`.
fn js_number(s: &str) -> Option<f64> {
    let t = s.trim();
    if t.is_empty() {
        return Some(0.0);
    }
    let n: f64 = t.parse().ok()?;
    n.is_finite().then_some(n)
}

/// A positive integer option (`Number.isFinite(n) && n > 0 ? Math.floor(n)`).
fn positive_int(p: &Parsed, name: &str) -> Result<Option<usize>, ()> {
    match p.str_value(name) {
        RawStr::Absent => Ok(None),
        RawStr::Str(s) => {
            let n = js_number(s).ok_or(())?;
            Ok((n > 0.0).then(|| n.floor() as usize))
        }
        RawStr::Other => Err(()),
    }
}

/// The literal `-` stdio sentinel. The CLI's value reader takes anything
/// starting with `-` for a flag, so `--export -` never reaches the flag's
/// value: recover it from raw argv (space form `--export -`, equals form
/// `--export=-`), matching the TypeScript's `literalDash` recovery.
fn literal_dash(p: &Parsed, flag: &str) -> bool {
    let want = format!("--{flag}");
    let eq = format!("--{flag}=-");
    let raw = p.raw_args();
    for (k, a) in raw.iter().enumerate() {
        if *a == want {
            return raw.get(k + 1).map(String::as_str) == Some("-");
        }
        if *a == eq {
            return true;
        }
    }
    false
}

/// `stdioSentinel(flag, v)`: the flag's string value, with the bare `-`
/// recovered from raw argv. `Err` = a shape TypeScript has to answer.
fn stdio_sentinel(p: &Parsed, flag: &str) -> Result<Option<String>, ()> {
    let dash = literal_dash(p, flag);
    match p.str_value(flag) {
        RawStr::Absent => Ok(None),
        RawStr::Str("-") => Ok(Some("-".to_string())),
        RawStr::Str("") => {
            if dash {
                Ok(Some("-".to_string()))
            } else {
                Err(())
            }
        }
        RawStr::Str(s) => Ok(Some(s.to_string())),
        RawStr::Other => {
            if dash {
                Ok(Some("-".to_string()))
            } else {
                Err(())
            }
        }
    }
}

/// `Number(x.toFixed(digits))`: JS breaks a tie toward the larger magnitude
/// (Rust's `{:.*}` is half-to-even), so round on the exact binary value.
fn to_fixed(v: f64, digits: usize) -> String {
    if !v.is_finite() {
        return format!("{v:.digits$}");
    }
    let sign = if v < 0.0 { "-" } else { "" };
    // `{:.60}` prints the exact decimal expansion of the binary double, so
    // the rounding decision is made on the true value (as JS does).
    let exact = format!("{:.60}", v.abs());
    let (int_part, frac) = exact.split_once('.').expect("fixed format has a dot");
    let frac = frac.as_bytes();
    let mut kept: Vec<u8> = int_part
        .bytes()
        .chain(frac.iter().take(digits).copied())
        .map(|b| b - b'0')
        .collect();
    // The first dropped digit >= 5 rounds the last kept one up — that
    // includes the exact tie, which JS breaks away from zero.
    if frac[digits] >= b'5' {
        let mut i = kept.len();
        loop {
            if i == 0 {
                kept.insert(0, 1);
                break;
            }
            i -= 1;
            if kept[i] == 9 {
                kept[i] = 0;
            } else {
                kept[i] += 1;
                break;
            }
        }
    }
    let text: String = kept.iter().map(|d| (d + b'0') as char).collect();
    if digits == 0 {
        return format!("{sign}{text}");
    }
    let split = text.len() - digits;
    format!("{sign}{}.{}", &text[..split], &text[split..])
}

/// `Number(s.toFixed(4))`: the rounded value as a double, as the JSON
/// payload carries it.
fn rounded4(v: f64) -> f64 {
    to_fixed(v, 4).parse::<f64>().unwrap_or(0.0)
}

/// One drawer's slice of the listing: the ranked rows shown and the whole
/// filed count.
struct DrawerBlock {
    kind: DrawerKind,
    entries: Vec<(DrawerEntry, f64)>,
    total: usize,
}

/// `JSON.stringify({ persona, drawers }, null, 2)`.
fn json_payload(persona: &str, drawers: &[DrawerBlock]) -> String {
    let string = |s: &str| serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into());
    let mut o = String::from("{\n");
    o.push_str(&format!("  \"persona\": {},\n", string(persona)));
    if drawers.is_empty() {
        o.push_str("  \"drawers\": []\n}");
        return o;
    }
    o.push_str("  \"drawers\": [\n");
    for (
        i,
        DrawerBlock {
            kind,
            entries,
            total,
        },
    ) in drawers.iter().enumerate()
    {
        o.push_str("    {\n");
        o.push_str(&format!("      \"kind\": {},\n", string(kind.as_str())));
        if entries.is_empty() {
            o.push_str("      \"entries\": [],\n");
        } else {
            o.push_str("      \"entries\": [\n");
            for (j, (e, score)) in entries.iter().enumerate() {
                o.push_str("        {\n");
                o.push_str(&format!("          \"id\": {},\n", string(&e.id)));
                o.push_str(&format!("          \"content\": {},\n", string(&e.content)));
                o.push_str(&format!(
                    "          \"score\": {},\n",
                    super::json::js_number(rounded4(*score))
                ));
                o.push_str(&format!(
                    "          \"weight\": {},\n",
                    super::json::js_number(e.weight)
                ));
                o.push_str(&format!(
                    "          \"source\": {},\n",
                    string(e.source.as_str())
                ));
                o.push_str(&format!(
                    "          \"assertedAt\": {},\n",
                    string(&iso_of(&e.asserted_at))
                ));
                o.push_str(&format!(
                    "          \"lastReaffirmedAt\": {}\n",
                    string(&iso_of(&e.last_reaffirmed_at))
                ));
                o.push_str(if j + 1 == entries.len() {
                    "        }\n"
                } else {
                    "        },\n"
                });
            }
            o.push_str("      ],\n");
        }
        o.push_str(&format!("      \"total\": {total}\n"));
        o.push_str(if i + 1 == drawers.len() {
            "    }\n"
        } else {
            "    },\n"
        });
    }
    o.push_str("  ]\n}");
    o
}

/// `new Date(x).toISOString()` for a stored timestamp: re-rendered from its
/// instant, as the TypeScript row mapping does.
fn iso_of(s: &str) -> String {
    match crate::js::parse_iso(s) {
        Some(ms) => crate::js::iso(ms),
        None => s.to_string(),
    }
}

/// `content.replace(/\s*\n\s*/g, " ")` for the one-line listing.
fn one_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\n' {
            // Swallow the whitespace before (already pushed) and after.
            while out.ends_with(char::is_whitespace) {
                out.pop();
            }
            while matches!(chars.peek(), Some(n) if n.is_whitespace()) {
                chars.next();
            }
            out.push(' ');
            continue;
        }
        if c.is_whitespace() {
            // A run of whitespace followed by a newline is part of the match.
            let mut run = String::new();
            run.push(c);
            while matches!(chars.peek(), Some(n) if n.is_whitespace() && *n != '\n') {
                run.push(chars.next().unwrap());
            }
            if chars.peek() == Some(&'\n') {
                chars.next();
                while matches!(chars.peek(), Some(n) if n.is_whitespace()) {
                    chars.next();
                }
                out.push(' ');
            } else {
                out.push_str(&run);
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// Publish the drawer index after a CLI write, so a filed entry is
/// searchable — and a closed commitment unsearchable — in the same minute.
/// Never fails the write.
fn publish_drawer_index(st: &SqliteMemoryStore, persona: &str) {
    let path = super::index_path(persona);
    if let Ok(w) = super::index_write::open(&path) {
        let _ = sync_drawer_index(&w, st, persona);
    }
}

/// `runMemoryDrawers`: the whole subcommand.
pub fn run(p: &Parsed) -> i32 {
    if !crate::contract_route("memory") {
        return HAND_OVER;
    }
    let Some((persona, dir, cfg)) = super::context(p) else {
        return HAND_OVER;
    };
    let kind_arg = p.truthy_text("kind");
    if let Some(k) = &kind_arg {
        if DrawerKind::parse(k).is_none() {
            let names: Vec<&str> = drawers::DRAWER_KINDS.iter().map(|k| k.as_str()).collect();
            out(&format!(
                "unknown drawer '{k}' (expected: {})\n",
                names.join(", ")
            ));
            return 1;
        }
    }
    let kinds: Vec<DrawerKind> = match &kind_arg {
        Some(k) => vec![DrawerKind::parse(k).unwrap()],
        None => drawers::DRAWER_KINDS.to_vec(),
    };

    let file_arg = match p.str_value("file") {
        RawStr::Absent => None,
        RawStr::Str(s) => Some(s.to_string()),
        RawStr::Other => return HAND_OVER,
    };
    if file_arg.is_some() && kind_arg.is_none() {
        out("--file needs --kind (which drawer the entry belongs in)\n");
        return 1;
    }
    let export_arg = match stdio_sentinel(p, "export") {
        Ok(v) => v,
        Err(_) => return HAND_OVER,
    };
    let import_arg = match stdio_sentinel(p, "import") {
        Ok(v) => v,
        Err(_) => return HAND_OVER,
    };
    if import_arg.as_deref() == Some("-") && kind_arg.is_none() {
        out(
            "--import - needs --kind (stdin is one drawer; the directory form \
             reads the kind off each filename)\n",
        );
        return 1;
    }
    let (limit, offset) = match (positive_int(p, "limit"), positive_int(p, "offset")) {
        (Ok(l), Ok(o)) => (l, o),
        _ => return HAND_OVER,
    };
    let json = p.truthy("json");

    let st = match store::open(&cfg.memory_db) {
        Ok(s) => s,
        Err(_) => return HAND_OVER,
    };

    if let Some(content) = file_arg {
        let r = st.drawer_file_entry(&drawers::FileDrawerEntry {
            persona: persona.clone(),
            kind: Some(kinds[0]),
            content,
            weight: None,
            supersedes: None,
            source: Some(FactSource::SelfObserved),
            origin: Some("cli".to_string()),
            asserted_at_ms: None,
        });
        let outcome = match r {
            Ok(o) => o,
            Err(_) => return HAND_OVER,
        };
        out(&format!(
            "filed {} {}\n",
            outcome.entry.kind.as_str(),
            outcome.entry.id
        ));
        publish_drawer_index(&st, &persona);
        return 0;
    }

    let discharge = match p.str_value("discharge") {
        RawStr::Absent => None,
        RawStr::Str(s) => Some(s.to_string()),
        RawStr::Other => return HAND_OVER,
    };
    let expire = match p.str_value("expire") {
        RawStr::Absent => None,
        RawStr::Str(s) => Some(s.to_string()),
        RawStr::Other => return HAND_OVER,
    };
    if discharge.is_some() || expire.is_some() {
        if discharge.is_some() && expire.is_some() {
            out("--discharge and --expire are exclusive: a commitment is met or missed\n");
            return 1;
        }
        let status = if discharge.is_some() {
            DrawerStatus::Discharged
        } else {
            DrawerStatus::Expired
        };
        let raw_id = discharge.or(expire).unwrap_or_default();
        let id = crate::js::trim(&raw_id).to_string();
        let entry = if id.is_empty() {
            None
        } else {
            match st.drawer_get(&id) {
                Ok(e) => e,
                Err(_) => return HAND_OVER,
            }
        };
        let Some(entry) =
            entry.filter(|e| e.persona == persona && e.kind == DrawerKind::Commitments)
        else {
            out(&format!("no commitment '{id}' for persona '{persona}'\n"));
            return 1;
        };
        if entry.status != DrawerStatus::Active {
            out(&format!(
                "commitment {id} is already {}\n",
                entry.status.as_str()
            ));
            return if entry.status == status { 0 } else { 1 };
        }
        if st.drawer_set_status(&id, status).is_err() {
            return HAND_OVER;
        }
        out(&format!("{} commitment {id}\n", status.as_str()));
        publish_drawer_index(&st, &persona);
        return 0;
    }

    if let Some(target) = export_arg {
        let opts = ExportOptions {
            statuses: None,
            with_id: p.truthy("with-id"),
        };
        for kind in &kinds {
            let trip = match drawer_export::verify_drawer_round_trip(&st, &persona, *kind, &opts) {
                Ok(t) => t,
                Err(_) => return HAND_OVER,
            };
            if target == "-" {
                out(&trip.markdown);
                continue;
            }
            if std::fs::create_dir_all(&target).is_err() {
                return HAND_OVER;
            }
            let dest = Path::new(&target).join(format!("{}.md", kind.as_str()));
            if std::fs::write(&dest, &trip.markdown).is_err() {
                return HAND_OVER;
            }
            out(&format!(
                "{}: {}\n",
                dest.display(),
                drawer_export::describe_round_trip(&trip)
            ));
        }
        return 0;
    }

    if let Some(src) = import_arg {
        let today: String = crate::js::iso(crate::js::now_ms())
            .chars()
            .take(10)
            .collect();
        let mut log_entries: Vec<(String, SystemTime)> = Vec::new();
        for kind in &kinds {
            let abs = if src == "-" {
                "-".to_string()
            } else {
                Path::new(&src)
                    .join(format!("{}.md", kind.as_str()))
                    .display()
                    .to_string()
            };
            let text = if src == "-" {
                let mut buf = Vec::new();
                if std::io::stdin().read_to_end(&mut buf).is_err() {
                    return HAND_OVER;
                }
                Some(String::from_utf8_lossy(&buf).into_owned())
            } else if Path::new(&abs).exists() {
                match std::fs::read(&abs) {
                    Ok(b) => Some(String::from_utf8_lossy(&b).into_owned()),
                    Err(_) => return HAND_OVER,
                }
            } else {
                None
            };
            let Some(text) = text else {
                out(&format!("{abs}: no file, skipped\n"));
                continue;
            };
            let result = match drawer_import::import_drawer_markdown(
                &st,
                &persona,
                *kind,
                &text,
                &drawer_import::ImportOptions::default(),
            ) {
                Ok(r) => r,
                Err(_) => return HAND_OVER,
            };
            out(&format!(
                "{}: {}\n",
                if abs == "-" {
                    kind.as_str()
                } else {
                    abs.as_str()
                },
                drawer_import::describe_import(&result)
            ));
            for e in &result.entries {
                if let Some(rej) = e.marker_rejected {
                    let (mk, mid) = match &e.marker {
                        Some((k, i)) => (k.as_str(), i.as_str()),
                        None => ("", ""),
                    };
                    match rej {
                        drawer_import::MarkerRejection::Mismatch => out(&format!(
                            "  rejected marker: names kind '{mk}', not '{}' — filed as new entry instead: \"{}\"\n",
                            kind.as_str(),
                            e.content
                        )),
                        drawer_import::MarkerRejection::Unknown => out(&format!(
                            "  rejected marker: {mk}:{mid} does not name a row here — filed as new entry: \"{}\"\n",
                            e.content
                        )),
                    }
                }
                if e.outcome == ImportOutcome::Superseded {
                    log_entries.push((supersede_audit_content(*kind, e), SystemTime::now()));
                }
            }
        }
        for (content, at) in log_entries {
            let _ = journal_ingest::write_journal_entry(
                &cfg.memory_db,
                &dir,
                &super::api::AppendJournal {
                    persona: persona.clone(),
                    date: today.clone(),
                    content,
                    tags: vec![],
                    source: JournalSource::Heartbeat,
                    conversation: Some("cli:memory-drawers-import".to_string()),
                    created_at: Some(at),
                },
                None,
                false,
            );
        }
        publish_drawer_index(&st, &persona);
        return 0;
    }

    if p.truthy("retire") {
        let results = match drawer_retire::retire_drawers(
            &st,
            &dir,
            &persona,
            Some(&kinds),
            SystemTime::now(),
        ) {
            Ok(r) => r,
            Err(_) => return HAND_OVER,
        };
        for r in &results {
            out(&format!("{}\n", drawer_retire::describe_retirement(r)));
        }
        return if results.iter().any(|r| r.status == "held") {
            1
        } else {
            0
        };
    }

    if p.truthy("sync") || p.truthy("force") {
        let result = match drawer_sync::sync_drawers(
            &st,
            &dir,
            &persona,
            p.truthy("force"),
            SystemTime::now(),
        ) {
            Ok(r) => r,
            Err(_) => return HAND_OVER,
        };
        if !json {
            for r in &result.ingested {
                out(&format!("{}\n", super::drawer_ingest::describe_ingest(r)));
            }
            if !result.unchanged.is_empty() {
                out(&format!(
                    "unchanged: {}\n",
                    result
                        .unchanged
                        .iter()
                        .map(|k| k.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            if !result.missing.is_empty() {
                out(&format!(
                    "no file: {}\n",
                    result
                        .missing
                        .iter()
                        .map(|k| k.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            out("\n");
        }
    }

    let now = SystemTime::now();
    let mut payload: Vec<DrawerBlock> = Vec::new();
    for kind in &kinds {
        let ranked = match st.drawer_ranked(&persona, *kind, None, now) {
            Ok(r) => r,
            Err(_) => return HAND_OVER,
        };
        let start = offset.unwrap_or(0).min(ranked.len());
        let end = match limit {
            None => ranked.len(),
            Some(l) => (offset.unwrap_or(0) + l).min(ranked.len()),
        };
        let entries: Vec<(DrawerEntry, f64)> = ranked[start..end]
            .iter()
            .map(|r| (r.entry.clone(), r.score))
            .collect();
        let total = match st.drawer_list(&persona, Some(*kind)) {
            Ok(l) => l.len(),
            Err(_) => return HAND_OVER,
        };
        payload.push(DrawerBlock {
            kind: *kind,
            entries,
            total,
        });
    }

    if json {
        out(&format!("{}\n", json_payload(&persona, &payload)));
        return 0;
    }
    for DrawerBlock {
        kind,
        entries,
        total,
    } in &payload
    {
        out(&format!(
            "## {} — {} injectable of {} filed\n",
            kind.as_str(),
            entries.len(),
            total
        ));
        for (e, score) in entries {
            let id = if *kind == DrawerKind::Commitments {
                format!("{} ", e.id)
            } else {
                String::new()
            };
            out(&format!(
                "  [{}] {id}{}\n",
                to_fixed(rounded4(*score), 3),
                one_line(&e.content)
            ));
        }
        out("\n");
    }
    0
}

/// The `drawer-import: superseded …` audit row `onSupersede` writes
/// (src/cli/memory.ts:1049-1062): the retired row is `supersededId` (not the
/// marker's id once a lineage is >1 deep), the destination is the row just
/// filed `id`, and `named` fires only when `supersededId !== marker.id`.
fn supersede_audit_content(kind: DrawerKind, e: &drawer_import::ImportEntryResult) -> String {
    let out_id = e.id.as_str();
    let (mk, marker_id) = match &e.marker {
        Some((k, i)) => (k.as_str(), i.as_str()),
        None => (kind.as_str(), out_id),
    };
    let superseded_id = e.superseded_id.as_deref().unwrap_or(out_id);
    let named = if superseded_id != marker_id {
        format!(" (marker named {mk}:{marker_id})")
    } else {
        String::new()
    };
    let prev = serde_json::to_string(&e.previous_content.clone().unwrap_or_default())
        .unwrap_or_else(|_| "\"\"".into());
    let cur = serde_json::to_string(&e.content).unwrap_or_else(|_| "\"\"".into());
    format!("drawer-import: superseded {mk}:{superseded_id}{named} -> {out_id}: {prev} -> {cur}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_fixed_matches_js_rounding() {
        assert_eq!(to_fixed(1.25, 1), "1.3");
        assert_eq!(to_fixed(1.23456, 3), "1.235");
        assert_eq!(to_fixed(0.0, 3), "0.000");
        assert_eq!(to_fixed(1.0, 4), "1.0000");
        assert_eq!(to_fixed(0.99999, 4), "1.0000");
        assert_eq!(to_fixed(9.9995, 3), "9.999");
        assert_eq!(rounded4(0.12345), 0.1235);
        // Text listing rounds the already-4-rounded payload score to 3
        // (TS: Number(scoreEntry(e, now).toFixed(4)).toFixed(3)).
        assert_eq!(to_fixed(rounded4(0.2495478058462136), 3), "0.249");
        assert_eq!(to_fixed(rounded4(0.5475466966482914), 3), "0.547");
        assert_eq!(to_fixed(0.2495478058462136, 3), "0.250");
    }

    #[test]
    fn one_line_collapses_newline_runs_like_the_typescript() {
        assert_eq!(one_line("a\nb"), "a b");
        assert_eq!(one_line("a  \n  b"), "a b");
        assert_eq!(one_line("a b\n\tc"), "a b c");
        assert_eq!(one_line("keep  inner  spaces"), "keep  inner  spaces");
    }

    #[test]
    fn js_number_reads_what_number_reads() {
        assert_eq!(js_number(" 12 "), Some(12.0));
        assert_eq!(js_number(""), Some(0.0));
        assert_eq!(js_number("abc"), None);
        assert_eq!(js_number("1.5"), Some(1.5));
    }

    #[test]
    fn payload_is_json_stringify_with_two_spaces() {
        let entry = DrawerEntry {
            id: "abc".into(),
            persona: "p".into(),
            kind: DrawerKind::Lessons,
            content: "hi \"there\"".into(),
            weight: 1.0,
            status: DrawerStatus::Active,
            supersedes: None,
            source: FactSource::SelfObserved,
            origin: None,
            asserted_at: "2026-12-01T00:00:00.000Z".into(),
            last_reaffirmed_at: "2026-12-01T00:00:00.000Z".into(),
        };
        let block = DrawerBlock {
            kind: DrawerKind::Lessons,
            entries: vec![(entry, 0.5)],
            total: 3,
        };
        let text = json_payload("p", &[block]);
        assert_eq!(
            text,
            "{\n  \"persona\": \"p\",\n  \"drawers\": [\n    {\n      \"kind\": \"lessons\",\n      \"entries\": [\n        {\n          \"id\": \"abc\",\n          \"content\": \"hi \\\"there\\\"\",\n          \"score\": 0.5,\n          \"weight\": 1,\n          \"source\": \"self\",\n          \"assertedAt\": \"2026-12-01T00:00:00.000Z\",\n          \"lastReaffirmedAt\": \"2026-12-01T00:00:00.000Z\"\n        }\n      ],\n      \"total\": 3\n    }\n  ]\n}"
        );
        assert_eq!(
            json_payload(
                "p",
                &[DrawerBlock {
                    kind: DrawerKind::Norms,
                    entries: vec![],
                    total: 0,
                }]
            ),
            "{\n  \"persona\": \"p\",\n  \"drawers\": [\n    {\n      \"kind\": \"norms\",\n      \"entries\": [],\n      \"total\": 0\n    }\n  ]\n}"
        );
    }

    #[test]
    fn supersede_audit_line_matches_the_typescript_depth_1_and_depth_2() {
        use crate::memory::drawer_export::format_id_marker;
        use crate::memory::drawer_import::{import_drawer_markdown, ImportOptions};
        use crate::memory::drawers::drawer_entry_id;
        use crate::memory::store::open;

        let dir = tempfile::tempdir().unwrap();
        let st = open(&dir.path().join("memory.sqlite")).unwrap();
        let id1 = drawer_entry_id("p", DrawerKind::Norms, "old");
        let doc = |content: &str| {
            format!(
                "# Norms\n\n> Generated from drawer_entries by `phantombot memory drawers --export`.\n\n## 2026-12-20\n\n- {content}\n{}\n",
                format_id_marker(DrawerKind::Norms, &id1)
            )
        };
        let opts = ImportOptions::default();

        // Seed id1.
        import_drawer_markdown(&st, "p", DrawerKind::Norms, &doc("old"), &opts).unwrap();

        // Depth 1: marker M (=id1) superseded by new row N; N's id != M.
        let r1 = import_drawer_markdown(&st, "p", DrawerKind::Norms, &doc("new"), &opts).unwrap();
        let e1 = &r1.entries[0];
        let n = e1.id.clone();
        assert_ne!(n, id1);
        assert_eq!(
            supersede_audit_content(DrawerKind::Norms, e1),
            format!("drawer-import: superseded norms:{id1} -> {n}: \"old\" -> \"new\"")
        );

        // Depth 2: file still names M (=id1) while live row is N; new row P.
        let r2 = import_drawer_markdown(&st, "p", DrawerKind::Norms, &doc("newer"), &opts).unwrap();
        let e2 = &r2.entries[0];
        let p = e2.id.clone();
        assert_ne!(p, n);
        assert_eq!(e2.superseded_id.as_deref(), Some(n.as_str()));
        assert_eq!(
            supersede_audit_content(DrawerKind::Norms, e2),
            format!(
                "drawer-import: superseded norms:{n} (marker named norms:{id1}) -> {p}: \"new\" -> \"newer\""
            )
        );
    }
}

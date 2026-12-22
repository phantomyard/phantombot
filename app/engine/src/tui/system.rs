//! Screen 6 — the System screen (`src/tui/screens/System.tsx`), R8.
//!
//! The overview tab: the SERVICES table (daemon, heartbeat, tick) with the
//! cross-platform runtime state, the footnote and the key-hint footer.
//! Rendered as text into a [`Canvas`]; the golden
//! `app/tui-frames/system.txt` (100x40) is the contract.

use super::canvas::Canvas;
use super::frame::{draw_frame, rule, FooterKey, FrameSpec};
use super::layout::{put_cell, resolve_row};
use super::theme::*;
use crate::cli::js_number_string;
use crate::js;
use crate::localtime;
use crate::paths;
use crate::timer_health;
use rusqlite::{Connection, OpenFlags};
use std::path::Path;

/// `SystemState` in `src/tui/systemSnapshot.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemState {
    Healthy,
    Running,
    Delayed,
    Failed,
    Unavailable,
}

impl SystemState {
    pub fn label(self) -> &'static str {
        match self {
            SystemState::Healthy => "healthy",
            SystemState::Running => "running",
            SystemState::Delayed => "delayed",
            SystemState::Failed => "failed",
            SystemState::Unavailable => "unavailable",
        }
    }

    /// The glyph the state column shows before the label.
    pub fn glyph(self) -> &'static str {
        match self {
            SystemState::Healthy | SystemState::Running => GLYPH_UP,
            SystemState::Unavailable => "—",
            SystemState::Delayed | SystemState::Failed => GLYPH_WARN,
        }
    }
}

/// One row of the SERVICES table (`ServiceMetric`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceMetric {
    pub id: String,
    pub state: SystemState,
    pub detail: String,
    pub last: Option<String>,
    pub next: Option<String>,
    pub runs: Option<u64>,
    pub failures: Option<u64>,
    pub history: Vec<u8>,
}

/// `SystemSnapshot` as the overview tab reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemSnapshot {
    pub services: Vec<ServiceMetric>,
    pub captured_at: String,
}

/// The persona fields `systemSnapshot()` reads from `PersonaSnapshot`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SnapshotPersona {
    pub name: String,
    pub is_default: bool,
    pub autostart: bool,
    /// `memory.dbPath`: the persona's memory sqlite, where `tasks` and
    /// `task_runs` live.
    pub memory_db_path: String,
}

/// The host fields `systemSnapshot()` reads from `HostSnapshot`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SystemHostSnapshot {
    /// `None` = the service manager gave no answer.
    pub service_active: Option<bool>,
    pub personas: Vec<SnapshotPersona>,
}

/// `taskSummary`: the soonest `next_run_at` across personas, the error count
/// and the recent ok/error history (oldest first) of the last 12 runs.
struct TaskSummary {
    next: Option<String>,
    failures: u64,
    history: Vec<u8>,
}

fn task_summary(host: &SystemHostSnapshot) -> TaskSummary {
    let mut next: Option<String> = None;
    let mut failures: u64 = 0;
    let mut history: Vec<u8> = Vec::new();
    for persona in &host.personas {
        let path = Path::new(&persona.memory_db_path);
        if !path.exists() {
            continue;
        }
        let Ok(conn) = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) else {
            continue;
        };
        // Missing/old task tables are unavailable data, never a broken TUI.
        // `next` is applied as soon as the tasks query succeeds — before the
        // task_runs read — so a missing task_runs table does not discard it,
        // matching the TS where the assignment sits between the two queries.
        let Ok(at) = conn.query_row::<Option<String>, _, _>(
            "SELECT MIN(next_run_at) AS at FROM tasks WHERE active = 1",
            [],
            |r| r.get(0),
        ) else {
            continue;
        };
        if let Some(at) = at {
            if !at.is_empty() && next.as_deref().is_none_or(|n| at.as_str() < n) {
                next = Some(at);
            }
        }
        let statuses = (|| -> rusqlite::Result<Vec<String>> {
            let mut stmt =
                conn.prepare("SELECT status FROM task_runs ORDER BY fired_at DESC LIMIT 12")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<String>>>()
        })();
        let Ok(statuses) = statuses else { continue };
        failures += statuses.iter().filter(|s| s.as_str() == "error").count() as u64;
        for status in statuses.iter().rev() {
            history.push(if status == "ok" { 1 } else { 0 });
        }
    }
    let len = history.len();
    if len > 12 {
        history.drain(..len - 12);
    }
    TaskSummary {
        next,
        failures,
        history,
    }
}

/// `systemSnapshot` (`src/tui/systemSnapshot.ts`) against the host's XDG
/// state dir.
pub fn system_snapshot(host: &SystemHostSnapshot, now_ms: f64) -> SystemSnapshot {
    system_snapshot_in(host, now_ms, &paths::xdg_state_home().join("phantombot"))
}

/// `systemSnapshot` against an explicit state dir (where the timer markers
/// live) so the builder can be tested off the host.
pub fn system_snapshot_in(
    host: &SystemHostSnapshot,
    now_ms: f64,
    state_dir: &Path,
) -> SystemSnapshot {
    let heartbeats: Vec<timer_health::TimerLastFired> = host
        .personas
        .iter()
        .filter(|p| p.autostart)
        .map(|p| {
            timer_health::load_persona_heartbeat_last_fired_in(
                state_dir,
                &p.name,
                p.is_default,
                now_ms,
            )
        })
        .collect();
    let mut heartbeat_age: Option<f64> = None;
    let mut heartbeat_runs: u64 = 0;
    for h in &heartbeats {
        if let Some(age) = h.age_minutes {
            heartbeat_age = Some(match heartbeat_age {
                Some(oldest) => oldest.max(age),
                None => 0.0_f64.max(age),
            });
        }
        heartbeat_runs += h.runs.unwrap_or(0);
    }
    let heartbeat_last = heartbeats
        .iter()
        .filter_map(|h| h.iso.as_deref())
        .filter(|iso| !iso.is_empty())
        .min()
        .map(str::to_string);
    let tick = timer_health::load_last_fired(&state_dir.join("tick.last-fired"), now_ms);
    let tasks = task_summary(host);

    let daemon = ServiceMetric {
        id: "daemon".to_string(),
        state: match host.service_active {
            None => SystemState::Unavailable,
            Some(true) => SystemState::Running,
            Some(false) => SystemState::Failed,
        },
        detail: match host.service_active {
            None => "service state unavailable".to_string(),
            Some(true) => "listener service active".to_string(),
            Some(false) => "listener service stopped".to_string(),
        },
        last: None,
        next: None,
        runs: None,
        failures: None,
        history: Vec::new(),
    };

    let heartbeat = ServiceMetric {
        id: "heartbeat".to_string(),
        state: match heartbeat_age {
            None => SystemState::Unavailable,
            Some(age) if age > timer_health::HEARTBEAT_STALE_MINUTES => SystemState::Delayed,
            Some(_) => SystemState::Healthy,
        },
        detail: match heartbeat_age {
            None => "no fire marker".to_string(),
            Some(age) => format!(
                "{}m since oldest served persona fired",
                js_number_string(age)
            ),
        },
        last: heartbeat_last,
        next: None,
        // `heartbeatRuns || undefined`: a zero total is omitted.
        runs: if heartbeat_runs > 0 {
            Some(heartbeat_runs)
        } else {
            None
        },
        failures: None,
        history: heartbeats
            .iter()
            .map(|h| match h.age_minutes {
                Some(age) if age <= timer_health::HEARTBEAT_STALE_MINUTES => 1,
                _ => 0,
            })
            .collect(),
    };

    let tick_metric = ServiceMetric {
        id: "tick".to_string(),
        state: match tick.age_minutes {
            None => SystemState::Unavailable,
            Some(age) if age > timer_health::TICK_STALE_MINUTES => SystemState::Delayed,
            Some(_) if tasks.failures > 0 => SystemState::Failed,
            Some(_) => SystemState::Healthy,
        },
        detail: match tick.age_minutes {
            None => "no fire marker".to_string(),
            Some(age) => format!("{}m since scheduler fired", js_number_string(age)),
        },
        last: tick.iso,
        next: tasks.next,
        runs: tick.runs,
        failures: Some(tasks.failures),
        history: tasks.history,
    };

    SystemSnapshot {
        services: vec![daemon, heartbeat, tick_metric],
        captured_at: js::iso(now_ms),
    }
}

/// Column shares of the SERVICES table, in order: process 18, state 15,
/// detail 29, last 12, next 12, recent 14 percent.
const ROW_PCTS: [f64; 6] = [0.18, 0.15, 0.29, 0.12, 0.12, 0.14];

const HEADERS: [&str; 6] = ["process", "state", "detail", "last", "next", "recent"];

const FOOTER: [FooterKey; 2] = [
    FooterKey {
        icon: Some(BADGE_OPEN),
        key: "tab",
        label: "Logs",
    },
    FooterKey {
        icon: Some(BADGE_BACK),
        key: "esc",
        label: "Back",
    },
];

const NOTE: &str = "Unavailable metrics never block the terminal. Failed and delayed services remain visible until their runtime markers recover.";

/// `shortTime`: the reading as local wall-clock `hh:mm AM/PM`
/// (`toLocaleTimeString` with hour and minute), or `—` when absent/unreadable.
/// Date parsing follows [`js::parse_iso`]'s forms.
pub fn short_time(value: Option<&str>) -> String {
    let Some(value) = value else {
        return "—".to_string();
    };
    let Some(ms) = js::parse_iso(value) else {
        return "—".to_string();
    };
    localtime::clock_local(ms as i64).unwrap_or_else(|| "—".to_string())
}

/// `spark`: one block per history sample (`▇` up, `▁` down), `—` if none.
pub fn spark(history: &[u8]) -> String {
    if history.is_empty() {
        return "—".to_string();
    }
    history
        .iter()
        .map(|v| if *v != 0 { "▇" } else { "▁" })
        .collect()
}

/// Greedy word wrap at `width` columns (Ink's default `Text` wrapping).
pub fn wrap_words(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut cur = String::new();
    for word in text.split_whitespace() {
        if cur.is_empty() {
            cur.push_str(word);
        } else if cur.chars().count() + 1 + word.chars().count() <= width {
            cur.push(' ');
            cur.push_str(word);
        } else {
            lines.push(std::mem::take(&mut cur));
            cur.push_str(word);
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}

/// Render the System screen's overview tab into a fresh `cols` x `rows`
/// canvas.
pub fn render_system_overview(
    snapshot: &SystemSnapshot,
    version: &str,
    cols: usize,
    rows: usize,
) -> Canvas {
    let mut canvas = Canvas::new(cols, rows);
    let spec = FrameSpec {
        title: &["phantombot", "system", "overview"],
        status: Some(format!(
            "sampled {}",
            short_time(Some(&snapshot.captured_at))
        )),
        footer: &FOOTER,
    };
    let body = draw_frame(&mut canvas, rows, &spec, version);
    let left = body.left;
    let width = body.width;
    let mut y = body.top;

    // SERVICES heading with the cross-platform note right-aligned.
    canvas.put(left, y, "SERVICES");
    let note = "cross-platform runtime state";
    let note_len = note.chars().count();
    canvas.put(left + width.saturating_sub(note_len), y, note);
    y += 1;
    rule(&mut canvas, &body, y);
    y += 1;

    // Column header row: shares of the body width, shrinking if they overflow.
    let bases: Vec<f64> = ROW_PCTS.iter().map(|p| width as f64 * p).collect();
    let slots = resolve_row(width as f64, &bases, true);
    for (slot, label) in slots.iter().zip(HEADERS.iter()) {
        put_cell(&mut canvas, left, y, *slot, label);
    }
    y += 1;
    rule(&mut canvas, &body, y);
    y += 1;

    // One row per service.
    for service in &snapshot.services {
        let state_text = format!("{} {}", service.state.glyph(), service.state.label());
        let texts = [
            service.id.clone(),
            state_text,
            service.detail.clone(),
            short_time(service.last.as_deref()),
            short_time(service.next.as_deref()),
            spark(&service.history),
        ];
        for (slot, text) in slots.iter().zip(texts.iter()) {
            put_cell(&mut canvas, left, y, *slot, text);
        }
        y += 1;
    }
    rule(&mut canvas, &body, y);
    y += 1;

    // Footnote, wrapped at the body width.
    for line in wrap_words(NOTE, width) {
        canvas.put(left, y, &line);
        y += 1;
    }

    canvas
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const VERSION: &str = "0.1.0-dev";

    fn golden(name: &str) -> Vec<String> {
        let path: PathBuf = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../app/tui-frames")
            .join(format!("{name}.txt"));
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        text.split('\n').map(|s| s.to_string()).collect()
    }

    fn fixture_snapshot() -> SystemSnapshot {
        let service =
            |id: &str, state: SystemState, detail: &str, history: Vec<u8>| ServiceMetric {
                id: id.to_string(),
                state,
                detail: detail.to_string(),
                last: None,
                next: None,
                runs: None,
                failures: None,
                history,
            };
        SystemSnapshot {
            captured_at: "2026-12-22T03:15:00.000Z".to_string(),
            services: vec![
                service(
                    "daemon",
                    SystemState::Failed,
                    "listener service stopped",
                    vec![],
                ),
                service(
                    "heartbeat",
                    SystemState::Unavailable,
                    "no fire marker",
                    vec![0],
                ),
                service("tick", SystemState::Unavailable, "no fire marker", vec![]),
            ],
        }
    }

    /// The golden header carries the `<TIME>` placeholder for the sampled
    /// clock reading (`sampled \d{1,2}:\d{2}(?: [AP]M)?` in the recorder).
    /// The placeholder is shorter than the reading it replaced, so its column
    /// alignment is not part of the golden: the title and the reading are.
    #[test]
    fn system_frame_matches_the_ink_golden() {
        let snapshot = fixture_snapshot();
        let canvas = render_system_overview(&snapshot, VERSION, 100, 40);
        let want: Vec<String> = golden("system")
            .into_iter()
            .map(|l| l.replace("<VERSION>", VERSION))
            .collect();

        // Row 0: the title matches exactly up to the status and the reading
        // sits right-aligned at the header edge.
        let want_head = &want[0];
        let at = want_head
            .find("sampled <TIME>")
            .expect("golden has sampled <TIME>");
        let actual = canvas.line(0);
        assert!(
            actual.starts_with(want_head[..at].trim_end()),
            "header title differs:\nactual: {actual}\nwant:   {want_head}"
        );
        let reading = short_time(Some(&snapshot.captured_at));
        assert!(
            actual.ends_with(&format!("sampled {reading}")),
            "sampled reading missing:\n{actual}"
        );
        assert_eq!(actual.chars().count(), 99);

        for y in 1..40 {
            assert_eq!(
                canvas.line(y),
                want.get(y).cloned().unwrap_or_default(),
                "row {y} differs from the recorded frame"
            );
        }
    }

    #[test]
    fn short_time_reads_local_clock_and_marks_absent() {
        let reading = short_time(Some("2026-12-22T03:15:00.000Z"));
        assert_eq!(
            reading,
            localtime::clock_local(js::parse_iso("2026-12-22T03:15:00.000Z").unwrap() as i64)
                .unwrap()
        );
        assert_eq!(reading.len(), 8, "{reading}");
        assert!(
            reading.ends_with(" AM") || reading.ends_with(" PM"),
            "{reading}"
        );
        assert_eq!(short_time(None), "—");
        assert_eq!(short_time(Some("")), "—");
        assert_eq!(short_time(Some("not-a-date")), "—");
        assert_eq!(
            short_time(Some("2026-12-22")),
            short_time(Some("2026-12-22T00:00:00Z"))
        );
    }

    #[test]
    fn spark_maps_history_to_blocks() {
        assert_eq!(spark(&[]), "—");
        assert_eq!(spark(&[0]), "▁");
        assert_eq!(spark(&[1, 0, 1]), "▇▁▇");
    }

    #[test]
    fn state_glyphs_match_the_screen_mapping() {
        assert_eq!(SystemState::Healthy.glyph(), "●");
        assert_eq!(SystemState::Running.glyph(), "●");
        assert_eq!(SystemState::Delayed.glyph(), "⚠");
        assert_eq!(SystemState::Failed.glyph(), "⚠");
        assert_eq!(SystemState::Unavailable.glyph(), "—");
    }

    /// 2026-12-22T12:00:00.000Z.
    const NOW: f64 = 1_797_940_800_000.0;
    const MINUTE: f64 = 60_000.0;

    fn persona(name: &str, autostart: bool, db: &str) -> SnapshotPersona {
        SnapshotPersona {
            name: name.to_string(),
            is_default: false,
            autostart,
            memory_db_path: db.to_string(),
        }
    }

    fn by_id<'a>(snapshot: &'a SystemSnapshot, id: &str) -> &'a ServiceMetric {
        snapshot
            .services
            .iter()
            .find(|s| s.id == id)
            .unwrap_or_else(|| panic!("no service {id}"))
    }

    #[test]
    fn daemon_state_tracks_service_active() {
        let dir = tempfile::tempdir().unwrap();
        for (active, state, detail) in [
            (Some(true), SystemState::Running, "listener service active"),
            (Some(false), SystemState::Failed, "listener service stopped"),
            (None, SystemState::Unavailable, "service state unavailable"),
        ] {
            let host = SystemHostSnapshot {
                service_active: active,
                personas: vec![],
            };
            let snap = system_snapshot_in(&host, NOW, dir.path());
            let daemon = by_id(&snap, "daemon");
            assert_eq!(daemon.state, state);
            assert_eq!(daemon.detail, detail);
            assert!(daemon.last.is_none() && daemon.next.is_none());
            assert!(daemon.runs.is_none() && daemon.failures.is_none());
            assert!(daemon.history.is_empty());
            assert_eq!(snap.captured_at, "2026-12-22T12:00:00.000Z");
        }
    }

    #[test]
    fn no_markers_reads_unavailable_for_both_timers() {
        let dir = tempfile::tempdir().unwrap();
        let host = SystemHostSnapshot {
            service_active: Some(true),
            personas: vec![persona("ada", true, "/nonexistent/memory.sqlite")],
        };
        let snap = system_snapshot_in(&host, NOW, dir.path());
        let hb = by_id(&snap, "heartbeat");
        assert_eq!(hb.state, SystemState::Unavailable);
        assert_eq!(hb.detail, "no fire marker");
        assert_eq!(hb.last, None);
        // A total of zero runs is omitted, like `heartbeatRuns || undefined`.
        assert_eq!(hb.runs, None);
        assert_eq!(hb.history, vec![0]);
        let tick = by_id(&snap, "tick");
        assert_eq!(tick.state, SystemState::Unavailable);
        assert_eq!(tick.detail, "no fire marker");
        assert_eq!(tick.last, None);
        assert_eq!(tick.next, None);
        assert_eq!(tick.runs, None);
        assert_eq!(tick.failures, Some(0));
        assert!(tick.history.is_empty());
    }

    #[test]
    fn heartbeat_takes_the_oldest_autostart_persona() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        // ada fired 10m ago, ben 60m ago, cara is not autostart (its stale
        // marker must not count).
        timer_health::record_fired(&state.join("heartbeat.ada.last-fired"), NOW - 10.0 * MINUTE);
        timer_health::record_fired(&state.join("heartbeat.ben.last-fired"), NOW - 60.0 * MINUTE);
        timer_health::record_fired(
            &state.join("heartbeat.cara.last-fired"),
            NOW - 300.0 * MINUTE,
        );
        let host = SystemHostSnapshot {
            service_active: Some(true),
            personas: vec![
                persona("ada", true, ""),
                persona("ben", true, ""),
                persona("cara", false, ""),
            ],
        };
        let snap = system_snapshot_in(&host, NOW, state);
        let hb = by_id(&snap, "heartbeat");
        assert_eq!(hb.state, SystemState::Healthy);
        assert_eq!(hb.detail, "60m since oldest served persona fired");
        // `sort().at(0)`: the earliest marker reading.
        assert_eq!(hb.last.as_deref(), Some("2026-12-22T11:00:00.000Z"));
        assert_eq!(hb.runs, Some(2));
        assert_eq!(hb.history, vec![1, 1]);
    }

    #[test]
    fn heartbeat_turns_delayed_past_the_stale_bar() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        timer_health::record_fired(&state.join("heartbeat.ada.last-fired"), NOW - 5.0 * MINUTE);
        timer_health::record_fired(&state.join("heartbeat.ben.last-fired"), NOW - 90.0 * MINUTE);
        let host = SystemHostSnapshot {
            service_active: Some(true),
            personas: vec![persona("ada", true, ""), persona("ben", true, "")],
        };
        let hb = by_id(&system_snapshot_in(&host, NOW, state), "heartbeat").clone();
        assert_eq!(hb.state, SystemState::Delayed);
        assert_eq!(hb.detail, "90m since oldest served persona fired");
        assert_eq!(hb.history, vec![1, 0]);
        assert_eq!(hb.runs, Some(2));
    }

    #[test]
    fn default_persona_falls_back_to_the_legacy_heartbeat_marker() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        timer_health::record_fired(&state.join("heartbeat.last-fired"), NOW - 20.0 * MINUTE);
        let host = SystemHostSnapshot {
            service_active: Some(true),
            personas: vec![SnapshotPersona {
                name: "ada".to_string(),
                is_default: true,
                autostart: true,
                memory_db_path: String::new(),
            }],
        };
        let hb = by_id(&system_snapshot_in(&host, NOW, state), "heartbeat").clone();
        assert_eq!(hb.state, SystemState::Healthy);
        assert_eq!(hb.detail, "20m since oldest served persona fired");
    }

    fn tasks_db(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE tasks (active INTEGER, next_run_at TEXT);
             CREATE TABLE task_runs (status TEXT, fired_at TEXT);",
        )
        .unwrap();
    }

    #[test]
    fn tick_reads_the_task_summary_across_persona_dbs() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        timer_health::record_fired(&state.join("tick.last-fired"), NOW - MINUTE);
        let ada_db = dir.path().join("ada.sqlite");
        let ben_db = dir.path().join("ben.sqlite");
        tasks_db(&ada_db);
        tasks_db(&ben_db);
        {
            let conn = Connection::open(&ada_db).unwrap();
            conn.execute_batch(
                "INSERT INTO tasks VALUES (1, '2026-12-22T13:00:00.000Z'),
                                         (0, '2026-12-22T12:01:00.000Z'),
                                         (1, '2026-12-22T12:30:00.000Z');
                 INSERT INTO task_runs VALUES ('ok',   '2026-12-22T11:50:00.000Z'),
                                              ('error','2026-12-22T11:55:00.000Z');",
            )
            .unwrap();
        }
        {
            // The soonest active next_run_at is ben's 12:30; the inactive ada
            // task at 12:01 must not win.
            let conn = Connection::open(&ben_db).unwrap();
            conn.execute_batch(
                "INSERT INTO tasks VALUES (1, '2026-12-22T12:30:00.000Z');
                 INSERT INTO task_runs VALUES ('ok', '2026-12-22T11:58:00.000Z');",
            )
            .unwrap();
        }
        let host = SystemHostSnapshot {
            service_active: Some(true),
            personas: vec![
                persona("ada", true, ada_db.to_str().unwrap()),
                persona("ben", true, ben_db.to_str().unwrap()),
            ],
        };
        let snap = system_snapshot_in(&host, NOW, state);
        let tick = by_id(&snap, "tick");
        // One error in the last 12 runs makes the tick metric failed.
        assert_eq!(tick.state, SystemState::Failed);
        assert_eq!(tick.detail, "1m since scheduler fired");
        assert_eq!(tick.runs, Some(1));
        assert_eq!(tick.next.as_deref(), Some("2026-12-22T12:30:00.000Z"));
        assert_eq!(tick.failures, Some(1));
        // Rows come newest-first from SQL, reversed into oldest-first history.
        assert_eq!(tick.history, vec![1, 0, 1]);
    }

    #[test]
    fn tick_keeps_next_when_task_runs_table_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        timer_health::record_fired(&state.join("tick.last-fired"), NOW - MINUTE);
        let db = dir.path().join("ada.sqlite");
        {
            // Old schema: tasks exists, task_runs does not.
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE tasks (active INTEGER, next_run_at TEXT);
                 INSERT INTO tasks VALUES (1, '2026-12-22T12:30:00.000Z');",
            )
            .unwrap();
        }
        let host = SystemHostSnapshot {
            service_active: Some(true),
            personas: vec![persona("ada", true, db.to_str().unwrap())],
        };
        let tick = by_id(&system_snapshot_in(&host, NOW, state), "tick").clone();
        assert_eq!(tick.next.as_deref(), Some("2026-12-22T12:30:00.000Z"));
        assert_eq!(tick.failures, Some(0));
        assert!(tick.history.is_empty());
    }

    #[test]
    fn tick_fails_on_errors_and_delays_past_the_stale_bar() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        let db = dir.path().join("ada.sqlite");
        tasks_db(&db);
        Connection::open(&db)
            .unwrap()
            .execute_batch("INSERT INTO task_runs VALUES ('error', '2026-12-22T11:59:00.000Z');")
            .unwrap();
        let host = SystemHostSnapshot {
            service_active: Some(true),
            personas: vec![persona("ada", true, db.to_str().unwrap())],
        };
        // Fresh tick with one error in the last 12 runs → failed.
        timer_health::record_fired(&state.join("tick.last-fired"), NOW - 2.0 * MINUTE);
        let fresh = by_id(&system_snapshot_in(&host, NOW, state), "tick").clone();
        assert_eq!(fresh.state, SystemState::Failed);
        assert_eq!(fresh.failures, Some(1));
        assert_eq!(fresh.history, vec![0]);
        // A stale tick outranks the failure count → delayed.
        timer_health::record_fired(&state.join("tick.last-fired"), NOW - 9.0 * MINUTE);
        let stale = by_id(&system_snapshot_in(&host, NOW, state), "tick").clone();
        assert_eq!(stale.state, SystemState::Delayed);
    }

    #[test]
    fn task_summary_skips_missing_and_unreadable_dbs() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        timer_health::record_fired(&state.join("tick.last-fired"), NOW - MINUTE);
        let broken = dir.path().join("broken.sqlite");
        std::fs::write(&broken, b"not a database").unwrap();
        let empty = dir.path().join("empty.sqlite");
        std::fs::write(&empty, b"").unwrap();
        let host = SystemHostSnapshot {
            service_active: Some(true),
            personas: vec![
                persona("missing", true, "/nonexistent/memory.sqlite"),
                persona("broken", true, broken.to_str().unwrap()),
                persona("empty", true, empty.to_str().unwrap()),
            ],
        };
        let tick = by_id(&system_snapshot_in(&host, NOW, state), "tick").clone();
        assert_eq!(tick.state, SystemState::Healthy);
        assert_eq!(tick.next, None);
        assert_eq!(tick.failures, Some(0));
        assert!(tick.history.is_empty());
    }

    #[test]
    fn note_wraps_at_the_body_width() {
        let lines = wrap_words(NOTE, 98);
        assert_eq!(lines.len(), 2);
        assert_eq!(
            lines[0],
            "Unavailable metrics never block the terminal. Failed and delayed services remain visible until"
        );
        assert_eq!(lines[1], "their runtime markers recover.");
    }

    #[test]
    fn service_rows_use_the_frame_column_shares() {
        let snapshot = fixture_snapshot();
        let canvas = render_system_overview(&snapshot, VERSION, 100, 40);
        let row = canvas.line(6);
        let cols: Vec<char> = row.chars().collect();
        // Body columns at 1 (left) + 0/18/32/61/73/84 of the 98-col body.
        let text =
            |start: usize, len: usize| -> String { cols[start..start + len].iter().collect() };
        assert_eq!(text(1, 6), "daemon");
        assert_eq!(cols[19], '⚠');
        assert_eq!(text(21, 6), "failed");
        assert_eq!(text(33, 24), "listener service stopped");
        assert_eq!(cols[62], '—');
        assert_eq!(cols[74], '—');
        assert_eq!(cols[85], '—');
    }
}

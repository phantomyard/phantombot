//! `src/tui/systemSnapshot.ts` — the data behind the System screen's SERVICES
//! table, R8.
//!
//! Turns what is actually on disk (the timer fire markers and the task tables)
//! plus the daemon's service state into the three [`ServiceMetric`] rows the
//! System overview renders. Nothing here writes, and every read is guarded on
//! its own: a missing or half-written database is unavailable data, never a
//! broken screen.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};

use super::system::{ServiceMetric, SystemSnapshot, SystemState};
use crate::js;
use crate::paths;
use crate::timer_health::{
    self, load_last_fired, TimerLastFired, HEARTBEAT_STALE_MINUTES, TICK_STALE_MINUTES,
};

/// The slice of `PersonaSnapshot` the System screen reads.
#[derive(Debug, Clone, Default)]
pub struct SystemPersona {
    pub name: String,
    pub is_default: bool,
    /// `servedPersonasOf`: the default persona plus `autostart_personas`.
    pub autostart: bool,
    /// `persona.memory.dbPath` — where this persona's task tables live.
    pub memory_db_path: Option<PathBuf>,
}

/// The slice of `HostSnapshot` the System screen reads. The full snapshot
/// (`snapshot.ts`) is a later slice; this is everything `systemSnapshot` uses.
#[derive(Debug, Clone, Default)]
pub struct SystemHost {
    /// `host.serviceActive`: `None` until the service probe has answered.
    pub service_active: Option<bool>,
    pub personas: Vec<SystemPersona>,
}

struct TaskSummary {
    next: Option<String>,
    failures: u64,
    history: Vec<u8>,
}

/// One persona's task tables. Every read is part of ONE guarded attempt, as
/// in the TS `try` block: a missing `tasks` table (an older DB) drops that
/// persona's next-fire, failure count and history together rather than
/// half-reading it.
fn persona_tasks(path: &Path) -> rusqlite::Result<TaskSummary> {
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    // `SELECT MIN(next_run_at)` — an absent or empty stamp is skipped (JS
    // truthiness on `n?.at`).
    let at: Option<String> = db
        .query_row(
            "SELECT MIN(next_run_at) AS at FROM tasks WHERE active = 1",
            [],
            |r| r.get::<_, Option<String>>(0),
        )?
        .filter(|s| !s.is_empty());
    // The last twelve fires, newest first. Failures are counted over those
    // same twelve rows (the TS filter runs before `reverse()`).
    let mut stmt = db.prepare("SELECT status FROM task_runs ORDER BY fired_at DESC LIMIT 12")?;
    let rows: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let failures = rows.iter().filter(|s| s.as_str() == "error").count() as u64;
    let history = rows
        .iter()
        .rev()
        .map(|s| u8::from(s.as_str() == "ok"))
        .collect();
    Ok(TaskSummary {
        next: at,
        failures,
        history,
    })
}

/// `taskSummary`: the next scheduled fire and the last twelve run outcomes,
/// across every persona's `memory.sqlite`. A missing file, a missing table or
/// a lock is unavailable data, never an error.
fn task_summary(host: &SystemHost) -> TaskSummary {
    let mut next: Option<String> = None;
    let mut failures: u64 = 0;
    let mut history: Vec<u8> = Vec::new();
    for persona in &host.personas {
        let Some(path) = persona.memory_db_path.as_deref() else {
            continue;
        };
        if !path.is_file() {
            continue;
        }
        let Ok(tasks) = persona_tasks(path) else {
            continue;
        };
        if let Some(at) = tasks.next {
            let earlier = next.as_deref().map(|n| at.as_str() < n).unwrap_or(true);
            if earlier {
                next = Some(at);
            }
        }
        failures += tasks.failures;
        history.extend(tasks.history);
    }
    // `history.slice(-12)` — the newest twelve rows, in fire order.
    let skip = history.len().saturating_sub(12);
    TaskSummary {
        next,
        failures,
        history: history[skip..].to_vec(),
    }
}

/// `systemSnapshot(host, now)`: the three SERVICE rows and the capture time.
pub fn system_snapshot(host: &SystemHost, now_ms: f64) -> SystemSnapshot {
    system_snapshot_in(host, now_ms, &paths::xdg_state_home().join("phantombot"))
}

/// `systemSnapshot` against an explicit state dir (the markers live in
/// `$XDG_STATE_HOME/phantombot`), so tests can seed them off the host.
pub fn system_snapshot_in(host: &SystemHost, now_ms: f64, state_dir: &Path) -> SystemSnapshot {
    let heartbeats: Vec<TimerLastFired> = host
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
    // The OLDEST served persona's fire is the age the row reports: one wedged
    // heartbeat@instance is a delayed timer even when the others are fresh.
    let heartbeat_age: Option<f64> =
        heartbeats
            .iter()
            .filter_map(|h| h.age_minutes)
            .fold(None, |oldest, age| {
                Some(match oldest {
                    None => 0.0_f64.max(age),
                    Some(o) => o.max(age),
                })
            });
    let heartbeat_runs: u64 = heartbeats.iter().map(|h| h.runs.unwrap_or(0)).sum();
    let heartbeat_last: Option<String> = heartbeats
        .iter()
        .filter_map(|h| h.iso.as_deref())
        .filter(|s| !s.is_empty())
        .min()
        .map(str::to_string);
    let tick = load_last_fired(&state_dir.join("tick.last-fired"), now_ms);
    let tasks = task_summary(host);

    let daemon = ServiceMetric {
        id: "daemon".to_string(),
        state: match host.service_active {
            None => SystemState::Unavailable,
            Some(true) => SystemState::Running,
            Some(false) => SystemState::Failed,
        },
        detail: match host.service_active {
            None => "service state unavailable",
            Some(true) => "listener service active",
            Some(false) => "listener service stopped",
        }
        .to_string(),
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
            Some(age) if age > HEARTBEAT_STALE_MINUTES => SystemState::Delayed,
            Some(_) => SystemState::Healthy,
        },
        detail: match heartbeat_age {
            None => "no fire marker".to_string(),
            Some(age) => format!("{age}m since oldest served persona fired"),
        },
        last: heartbeat_last,
        next: None,
        // `heartbeatRuns || undefined`: zero runs is no information at all.
        runs: (heartbeat_runs > 0).then_some(heartbeat_runs),
        failures: None,
        history: heartbeats
            .iter()
            .map(|h| match h.age_minutes {
                Some(age) if age <= HEARTBEAT_STALE_MINUTES => 1,
                _ => 0,
            })
            .collect(),
    };

    let tick_state = match tick.age_minutes {
        None => SystemState::Unavailable,
        Some(age) if age > TICK_STALE_MINUTES => SystemState::Delayed,
        Some(_) if tasks.failures > 0 => SystemState::Failed,
        Some(_) => SystemState::Healthy,
    };
    let tick = ServiceMetric {
        id: "tick".to_string(),
        state: tick_state,
        detail: match tick.age_minutes {
            None => "no fire marker".to_string(),
            Some(age) => format!("{age}m since scheduler fired"),
        },
        last: tick.iso.clone(),
        next: tasks.next,
        runs: tick.runs,
        failures: Some(tasks.failures),
        history: tasks.history,
    };

    SystemSnapshot {
        services: vec![daemon, heartbeat, tick],
        captured_at: js::iso(now_ms),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timer_health::heartbeat_marker_file;

    const NOW: f64 = 1_788_264_000_000.0; // 2026-09-01T12:00:00.000Z

    fn iso_minutes_ago(minutes: u64) -> String {
        js::iso(NOW - (minutes as f64) * 60_000.0)
    }

    fn marker(dir: &Path, name: &str, iso: &str, runs: u64) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(name), format!("ISO={iso} runs={runs}\n")).unwrap();
    }

    fn host(personas: Vec<SystemPersona>, service_active: Option<bool>) -> SystemHost {
        SystemHost {
            service_active,
            personas,
        }
    }

    fn persona(name: &str, autostart: bool, db: Option<PathBuf>) -> SystemPersona {
        SystemPersona {
            name: name.to_string(),
            is_default: false,
            autostart,
            memory_db_path: db,
        }
    }

    fn service<'a>(snapshot: &'a SystemSnapshot, id: &str) -> &'a ServiceMetric {
        snapshot
            .services
            .iter()
            .find(|s| s.id == id)
            .expect("service row")
    }

    #[test]
    fn missing_runtime_markers_degrade_instead_of_throwing() {
        let dir = tempfile::tempdir().unwrap();
        let host = host(Vec::new(), Some(false));
        let snapshot = system_snapshot_in(&host, NOW, dir.path());
        assert_eq!(service(&snapshot, "daemon").state, SystemState::Failed);
        assert_eq!(
            service(&snapshot, "daemon").detail,
            "listener service stopped"
        );
        assert_eq!(
            service(&snapshot, "heartbeat").state,
            SystemState::Unavailable
        );
        assert_eq!(service(&snapshot, "heartbeat").detail, "no fire marker");
        assert_eq!(service(&snapshot, "tick").state, SystemState::Unavailable);
        assert_eq!(service(&snapshot, "tick").detail, "no fire marker");
        assert_eq!(snapshot.captured_at, js::iso(NOW));
        assert_eq!(
            snapshot
                .services
                .iter()
                .map(|s| s.id.as_str())
                .collect::<Vec<_>>(),
            vec!["daemon", "heartbeat", "tick"]
        );
    }

    #[test]
    fn daemon_state_follows_the_service_probe() {
        let dir = tempfile::tempdir().unwrap();
        let unknown = system_snapshot_in(&host(Vec::new(), None), NOW, dir.path());
        assert_eq!(service(&unknown, "daemon").state, SystemState::Unavailable);
        assert_eq!(
            service(&unknown, "daemon").detail,
            "service state unavailable"
        );
        let up = system_snapshot_in(&host(Vec::new(), Some(true)), NOW, dir.path());
        assert_eq!(service(&up, "daemon").state, SystemState::Running);
        assert_eq!(service(&up, "daemon").detail, "listener service active");
    }

    #[test]
    fn a_fresh_heartbeat_is_healthy_with_runs_and_one_history_point() {
        let dir = tempfile::tempdir().unwrap();
        marker(
            dir.path(),
            &heartbeat_marker_file(Some("alice")),
            &iso_minutes_ago(10),
            4,
        );
        let snapshot = system_snapshot_in(
            &host(vec![persona("alice", true, None)], Some(true)),
            NOW,
            dir.path(),
        );
        let hb = service(&snapshot, "heartbeat");
        assert_eq!(hb.state, SystemState::Healthy);
        assert_eq!(hb.detail, "10m since oldest served persona fired");
        assert_eq!(hb.last.as_deref(), Some(iso_minutes_ago(10).as_str()));
        assert_eq!(hb.runs, Some(4));
        assert_eq!(hb.history, vec![1]);
    }

    #[test]
    fn the_oldest_served_persona_governs_the_heartbeat_row() {
        let dir = tempfile::tempdir().unwrap();
        marker(
            dir.path(),
            &heartbeat_marker_file(Some("alice")),
            &iso_minutes_ago(10),
            2,
        );
        marker(
            dir.path(),
            &heartbeat_marker_file(Some("bob")),
            &iso_minutes_ago(90),
            3,
        );
        let snapshot = system_snapshot_in(
            &host(
                vec![persona("alice", true, None), persona("bob", true, None)],
                Some(true),
            ),
            NOW,
            dir.path(),
        );
        let hb = service(&snapshot, "heartbeat");
        assert_eq!(hb.state, SystemState::Delayed);
        assert_eq!(hb.detail, "90m since oldest served persona fired");
        assert_eq!(
            hb.last.as_deref(),
            Some(iso_minutes_ago(90).as_str()),
            "the earliest served fire is the one shown"
        );
        assert_eq!(hb.runs, Some(5));
        assert_eq!(hb.history, vec![1, 0]);
    }

    #[test]
    fn personas_that_do_not_autostart_are_not_counted() {
        let dir = tempfile::tempdir().unwrap();
        marker(
            dir.path(),
            &heartbeat_marker_file(Some("alice")),
            &iso_minutes_ago(5),
            1,
        );
        marker(
            dir.path(),
            &heartbeat_marker_file(Some("dead")),
            &iso_minutes_ago(500),
            9,
        );
        let snapshot = system_snapshot_in(
            &host(
                vec![persona("alice", true, None), persona("dead", false, None)],
                Some(true),
            ),
            NOW,
            dir.path(),
        );
        let hb = service(&snapshot, "heartbeat");
        assert_eq!(hb.state, SystemState::Healthy);
        assert_eq!(hb.runs, Some(1));
        assert_eq!(hb.history, vec![1]);
    }

    #[test]
    fn a_marker_without_runs_reports_no_run_count() {
        let dir = tempfile::tempdir().unwrap();
        marker(
            dir.path(),
            &heartbeat_marker_file(Some("alice")),
            &iso_minutes_ago(5),
            0,
        );
        let snapshot = system_snapshot_in(
            &host(vec![persona("alice", true, None)], Some(true)),
            NOW,
            dir.path(),
        );
        assert_eq!(service(&snapshot, "heartbeat").runs, None);
    }

    #[test]
    fn a_stale_tick_is_delayed_even_when_runs_failed() {
        let dir = tempfile::tempdir().unwrap();
        marker(dir.path(), "tick.last-fired", &iso_minutes_ago(10), 7);
        let db = dir.path().join("memory.sqlite");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE tasks (id INTEGER PRIMARY KEY, active INTEGER, next_run_at TEXT);
             CREATE TABLE task_runs (id INTEGER PRIMARY KEY, fired_at TEXT, status TEXT);
             INSERT INTO task_runs (fired_at, status) VALUES ('2026-09-01T11:00:00.000Z', 'error');",
        )
        .unwrap();
        drop(conn);
        let snapshot = system_snapshot_in(
            &host(vec![persona("alice", true, Some(db))], Some(true)),
            NOW,
            dir.path(),
        );
        let tick = service(&snapshot, "tick");
        assert_eq!(tick.state, SystemState::Delayed);
        assert_eq!(tick.detail, "10m since scheduler fired");
        assert_eq!(tick.failures, Some(1));
    }

    #[test]
    fn a_fresh_tick_with_a_failed_run_is_failed_and_maps_history() {
        let dir = tempfile::tempdir().unwrap();
        marker(dir.path(), "tick.last-fired", &iso_minutes_ago(1), 12);
        let db = dir.path().join("memory.sqlite");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE tasks (id INTEGER PRIMARY KEY, active INTEGER, next_run_at TEXT);
             CREATE TABLE task_runs (id INTEGER PRIMARY KEY, fired_at TEXT, status TEXT);
             INSERT INTO task_runs (fired_at, status) VALUES
               ('2026-09-01T11:58:00.000Z', 'ok'),
               ('2026-09-01T11:59:00.000Z', 'error'),
               ('2026-09-01T11:57:00.000Z', 'skipped');",
        )
        .unwrap();
        drop(conn);
        let snapshot = system_snapshot_in(
            &host(vec![persona("alice", true, Some(db))], Some(true)),
            NOW,
            dir.path(),
        );
        let tick = service(&snapshot, "tick");
        assert_eq!(tick.state, SystemState::Failed);
        assert_eq!(tick.detail, "1m since scheduler fired");
        assert_eq!(tick.last.as_deref(), Some(iso_minutes_ago(1).as_str()));
        assert_eq!(tick.runs, Some(12));
        assert_eq!(tick.failures, Some(1));
        // Newest first in SQL, reversed into fire order; only `ok` is 1.
        assert_eq!(tick.history, vec![0, 1, 0]);
    }

    #[test]
    fn the_next_task_fire_is_the_earliest_active_row_across_personas() {
        let dir = tempfile::tempdir().unwrap();
        marker(dir.path(), "tick.last-fired", &iso_minutes_ago(1), 3);
        let a = dir.path().join("a.sqlite");
        let b = dir.path().join("b.sqlite");
        let ca = Connection::open(&a).unwrap();
        ca.execute_batch(
            "CREATE TABLE tasks (id INTEGER PRIMARY KEY, active INTEGER, next_run_at TEXT);
             CREATE TABLE task_runs (id INTEGER PRIMARY KEY, fired_at TEXT, status TEXT);
             INSERT INTO tasks (active, next_run_at) VALUES
               (1, '2026-09-01T12:30:00.000Z'),
               (0, '2026-09-01T12:05:00.000Z');",
        )
        .unwrap();
        drop(ca);
        let cb = Connection::open(&b).unwrap();
        cb.execute_batch(
            "CREATE TABLE tasks (id INTEGER PRIMARY KEY, active INTEGER, next_run_at TEXT);
             CREATE TABLE task_runs (id INTEGER PRIMARY KEY, fired_at TEXT, status TEXT);
             INSERT INTO tasks (active, next_run_at) VALUES
               (1, '2026-09-01T12:10:00.000Z');",
        )
        .unwrap();
        drop(cb);
        let snapshot = system_snapshot_in(
            &host(
                vec![
                    persona("alice", true, Some(a)),
                    persona("bob", true, Some(b)),
                    persona("carol", true, Some(dir.path().join("missing.sqlite"))),
                ],
                Some(true),
            ),
            NOW,
            dir.path(),
        );
        let tick = service(&snapshot, "tick");
        assert_eq!(tick.state, SystemState::Healthy);
        assert_eq!(tick.next.as_deref(), Some("2026-09-01T12:10:00.000Z"));
        assert_eq!(tick.failures, Some(0));
        assert!(tick.history.is_empty());
    }

    #[test]
    fn a_database_without_task_tables_is_unavailable_data_not_a_failure() {
        let dir = tempfile::tempdir().unwrap();
        marker(dir.path(), "tick.last-fired", &iso_minutes_ago(1), 3);
        let db = dir.path().join("memory.sqlite");
        Connection::open(&db)
            .unwrap()
            .execute_batch("CREATE TABLE unrelated (id INTEGER PRIMARY KEY);")
            .unwrap();
        let snapshot = system_snapshot_in(
            &host(vec![persona("alice", true, Some(db))], Some(true)),
            NOW,
            dir.path(),
        );
        let tick = service(&snapshot, "tick");
        assert_eq!(tick.state, SystemState::Healthy);
        assert_eq!(tick.next, None);
        assert_eq!(tick.failures, Some(0));
    }

    #[test]
    fn an_old_database_without_a_tasks_table_drops_the_personas_runs_too() {
        // TS wraps the whole per-persona read in one try: when `tasks` is
        // missing, `task_runs` is never read either.
        let dir = tempfile::tempdir().unwrap();
        marker(dir.path(), "tick.last-fired", &iso_minutes_ago(1), 3);
        let db = dir.path().join("memory.sqlite");
        Connection::open(&db)
            .unwrap()
            .execute_batch(
                "CREATE TABLE task_runs (id INTEGER PRIMARY KEY, fired_at TEXT, status TEXT);
                 INSERT INTO task_runs (fired_at, status) VALUES
                   ('2026-09-01T11:58:00.000Z', 'ok'),
                   ('2026-09-01T11:59:00.000Z', 'error');",
            )
            .unwrap();
        let snapshot = system_snapshot_in(
            &host(vec![persona("alice", true, Some(db))], Some(true)),
            NOW,
            dir.path(),
        );
        let tick = service(&snapshot, "tick");
        assert_eq!(tick.state, SystemState::Healthy);
        assert_eq!(tick.failures, Some(0));
        assert!(tick.history.is_empty());
    }

    #[test]
    fn history_keeps_the_newest_twelve_rows_across_personas() {
        let dir = tempfile::tempdir().unwrap();
        marker(dir.path(), "tick.last-fired", &iso_minutes_ago(1), 3);
        let mk = |name: &str, statuses: &[&str]| -> PathBuf {
            let db = dir.path().join(format!("{name}.sqlite"));
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE tasks (id INTEGER PRIMARY KEY, active INTEGER, next_run_at TEXT);
                 CREATE TABLE task_runs (id INTEGER PRIMARY KEY, fired_at TEXT, status TEXT);",
            )
            .unwrap();
            for (i, status) in statuses.iter().enumerate() {
                conn.execute(
                    "INSERT INTO task_runs (fired_at, status) VALUES (?, ?)",
                    rusqlite::params![format!("2026-09-01T11:{:02}:00.000Z", 10 + i), status],
                )
                .unwrap();
            }
            db
        };
        let a = mk(
            "alice",
            &["ok", "ok", "error", "ok", "ok", "ok", "ok", "ok"],
        );
        let b = mk("bob", &["ok", "error", "ok", "ok", "ok", "ok", "ok", "ok"]);
        let snapshot = system_snapshot_in(
            &host(
                vec![
                    persona("alice", true, Some(a)),
                    persona("bob", true, Some(b)),
                ],
                Some(true),
            ),
            NOW,
            dir.path(),
        );
        let tick = service(&snapshot, "tick");
        assert_eq!(tick.failures, Some(2));
        assert_eq!(tick.history, vec![1, 1, 1, 1, 1, 0, 1, 1, 1, 1, 1, 1]);
    }

    #[test]
    fn the_default_persona_falls_back_to_the_legacy_heartbeat_marker() {
        let dir = tempfile::tempdir().unwrap();
        marker(dir.path(), "heartbeat.last-fired", &iso_minutes_ago(20), 6);
        let mut phantom = persona("phantom", true, None);
        phantom.is_default = true;
        let snapshot = system_snapshot_in(&host(vec![phantom], Some(true)), NOW, dir.path());
        let hb = service(&snapshot, "heartbeat");
        assert_eq!(hb.state, SystemState::Healthy);
        assert_eq!(hb.detail, "20m since oldest served persona fired");
        assert_eq!(hb.last.as_deref(), Some(iso_minutes_ago(20).as_str()));
        assert_eq!(hb.runs, Some(6));
    }
}

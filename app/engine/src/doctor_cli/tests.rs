//! `tests/cli-doctor.test.ts`, `tests/cli-doctor-nativeKeyAudit.test.ts` and
//! `tests/cli-doctor-persona-env.test.ts`, over a temp host. The test binary
//! is not the installed phantombot, so every check that would touch systemd,
//! editors or `~/.pi` stays off unless a test supplies it.

use std::cell::RefCell;
use std::fs;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use serde_json::json;

use super::*;
use crate::config::harness_availability::{HarnessAvailability, StateKey};
use crate::config::{DecisionConsumer, DecisionJudge, DecisionModel, HarnessInstance, PiRouting};
use crate::services::systemd::{
    phantombot_unit_targets, PhantombotUnitPathOverrides, SystemctlResult, SystemctlRunner,
};
use crate::tasks::store::{self as task_store, NewTask};
use crate::vault::{identity, store::Vault};

const HOUR: f64 = 3_600_000.0;

struct Fx {
    root: tempfile::TempDir,
    config: Config,
    layers: Vec<(String, Config)>,
    env: BTreeMap<String, String>,
}

struct Outcome {
    code: i32,
    out: String,
    err: String,
}

impl Outcome {
    fn json(&self) -> Value {
        serde_json::from_str(&self.out).unwrap()
    }
    #[track_caller]
    fn has(&self, needle: &str) -> &Self {
        assert!(self.out.contains(needle), "no {needle:?} in:\n{}", self.out);
        self
    }
    #[track_caller]
    fn lacks(&self, needle: &str) -> &Self {
        assert!(!self.out.contains(needle), "{needle:?} in:\n{}", self.out);
        self
    }
}

fn no_load(_: Option<&str>) -> Result<Config, String> {
    Err("no config on disk in this test".to_string())
}

fn ago(hours: f64) -> String {
    js::iso(js::now_ms() - hours * HOUR)
}

impl Fx {
    /// One persona, `phantom`, whose last sweep was clean and just now.
    fn new() -> Fx {
        let root = tempfile::tempdir().unwrap();
        let personas = root.path().join("personas");
        fs::create_dir_all(personas.join("phantom/memory")).unwrap();
        let mut config = crate::embedding_cli::tests::cfg(root.path(), Value::Null);
        fs::remove_dir(root.path().join("nova")).unwrap();
        config.default_persona = "phantom".into();
        config.personas_dir = personas;
        config.memory_db_path = root.path().join("memory.sqlite");
        config.config_path = root.path().join("config.toml");
        config.channels = json!({});
        config.embeddings = json!({"provider": "none"});
        let fx = Fx {
            root,
            config,
            layers: Vec::new(),
            env: BTreeMap::new(),
        };
        fx.sweep(json!({"last_run": ago(0.0), "last_status": "ok"}));
        fx
    }

    fn dir(&self, persona: &str) -> PathBuf {
        self.config.personas_dir.join(persona)
    }

    fn sweep(&self, state: Value) {
        self.sweep_for("phantom", state);
    }

    fn sweep_for(&self, persona: &str, state: Value) {
        let memory = self.dir(persona).join("memory");
        fs::create_dir_all(&memory).unwrap();
        fs::write(memory.join(".nightly-state.json"), state.to_string()).unwrap();
    }

    fn daily(&self, date: &str) {
        let path = self.dir("phantom").join(format!("memory/{date}.md"));
        fs::write(path, format!("notes for {date}")).unwrap();
    }

    fn run(&self) -> Outcome {
        self.run_with(|_| {})
    }

    fn run_with(&self, set: impl FnOnce(&mut RunDoctorInput<'_>)) -> Outcome {
        self.run_loading(Some(self.config.clone()), &no_load, set)
    }

    fn run_loading(
        &self,
        config: Option<Config>,
        load: LoadConfig<'_>,
        set: impl FnOnce(&mut RunDoctorInput<'_>),
    ) -> Outcome {
        let mut ask = |_: &str| -> Option<String> { panic!("doctor asked for a key") };
        let mut input = RunDoctorInput {
            config,
            persona_configs: self.layers.clone(),
            state_path: self.root.path().join("state.json"),
            env: self.env.clone(),
            service_log_dir: Check::Skip,
            ..RunDoctorInput::new(load, &mut ask)
        };
        set(&mut input);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_doctor(input, &mut out, &mut err);
        Outcome {
            code,
            out: String::from_utf8(out).unwrap(),
            err: String::from_utf8(err).unwrap(),
        }
    }
}

fn account() -> Value {
    json!({"token": "t", "pollTimeoutS": 30, "allowedUserIds": []})
}

// ── core ───────────────────────────────────────────────────────────────────

#[test]
fn a_missing_persona_exits_2() {
    let r = Fx::new().run_with(|i| i.persona = Some("nope"));
    assert_eq!(r.code, 2);
    assert!(r.err.contains("persona 'nope' not found at"));
}

#[test]
fn a_config_that_does_not_load_exits_1_with_the_reason() {
    let r = Fx::new().run_loading(None, &no_load, |_| {});
    assert_eq!(r.code, 1);
    assert_eq!(r.err, "doctor: no config on disk in this test\n");
}

#[test]
fn nothing_pending_is_ok() {
    let r = Fx::new().run();
    assert_eq!(r.code, 0, "{}", r.out);
    r.has("phantombot doctor — persona 'phantom'\n")
        .has("  nightly: ok — ")
        .has("nothing pending")
        .has("  capture: ok — 0 capture(s), 0 user turn(s) in the last 24h\n");
}

#[test]
fn turns_without_captures_are_a_dry_day() {
    let fx = Fx::new();
    let store = crate::memory::store::open(&fx.config.memory_db_path).unwrap();
    let insert = |conversation: &str, at: &str| {
        store
            .db
            .execute(
                "INSERT INTO turns (persona, conversation, role, text, created_at) VALUES ('phantom', ?, 'user', 'x', ?)",
                [conversation, at],
            )
            .unwrap();
    };
    for _ in 0..20 {
        insert("telegram:1", &ago(1.0));
    }
    // Neither of these counts: an old turn, and another channel.
    insert("telegram:1", &ago(30.0));
    insert("phantomchat:1", &ago(1.0));
    fx.run()
        .has("capture: WARN — 0 capture(s), 20 user turn(s) in the last 24h — DRY DAY");
    store
        .db
        .execute(
            "INSERT INTO capture_log (persona, conversation, tags, created_at) VALUES ('phantom', 'telegram:1', '[]', ?)",
            [ago(1.0)],
        )
        .unwrap();
    fx.run().has("capture: ok — 1 capture(s), 20 user turn(s)");
}

// ── telegram ───────────────────────────────────────────────────────────────

#[test]
fn a_stated_but_incomplete_telegram_account_fails() {
    let mut fx = Fx::new();
    fx.config.channels = json!({"telegramStated": true});
    let r = fx.run();
    assert_eq!(r.code, 1);
    r.has("telegram: WARN")
        .has("persona 'phantom': 0 listener(s), states an account but has no bot_token");
}

#[test]
fn a_persona_without_telegram_is_healthy() {
    let r = Fx::new().run();
    assert_eq!(r.code, 0);
    r.has("telegram: ok")
        .has("persona 'phantom': 0 listener(s), not configured")
        .lacks("no bot_token");
}

#[test]
fn a_migrated_default_account_is_healthy_despite_its_legacy_statement() {
    let mut fx = Fx::new();
    fx.config.channels = json!({
        "telegram": account(), "telegramStated": true, "telegramPersonasStated": ["phantom"],
    });
    let r = fx.run();
    assert_eq!(r.code, 0);
    r.has("telegram: ok — 1 listener(s) across 1 persona(s)")
        .has("persona 'phantom': 1 listener(s), runnable");
}

#[test]
fn every_boot_persona_is_reported_and_an_incomplete_one_fails() {
    let mut fx = Fx::new();
    fs::create_dir_all(fx.dir("lena")).unwrap();
    fx.config.autostart_personas = Some(vec!["lena".into()]);
    fx.config.channels = json!({"telegram": account(), "telegramStated": true});
    let mut lena = fx.config.clone();
    lena.channels = json!({"telegramStated": true});
    fx.layers = vec![("lena".into(), lena)];
    let r = fx.run();
    assert_eq!(r.code, 1);
    r.has("persona 'phantom': 1 listener(s)")
        .has("persona 'lena': 0 listener(s), states an account but has no bot_token");
}

#[test]
fn a_complete_account_outside_the_roster_is_unplanned_not_tokenless() {
    let mut fx = Fx::new();
    fs::create_dir_all(fx.dir("lena")).unwrap();
    let mut lena = fx.config.clone();
    lena.channels = json!({"telegram": account(), "telegramStated": true});
    fx.layers = vec![("lena".into(), lena)];
    let r = fx.run();
    assert_eq!(r.code, 1);
    r.has("persona 'lena': 0 listener(s), account resolved but no listener is planned");
}

#[test]
fn a_bound_account_whose_persona_dir_is_gone_says_so() {
    let mut fx = Fx::new();
    fx.config.channels = json!({"telegramPersonas": {"ghost": account()}});
    let r = fx.run();
    assert_eq!(r.code, 1);
    r.has("persona 'ghost': 0 listener(s), account resolved but persona directory is missing");
}

// ── nightly, update ring ───────────────────────────────────────────────────

#[test]
fn a_long_idle_sweep_with_no_backlog_is_ok() {
    let fx = Fx::new();
    fx.sweep(json!({"last_run": ago(720.0), "last_status": "ok"}));
    let r = fx.run();
    assert_eq!(r.code, 0);
    r.has("nightly: ok").has(", 720h ago)");
}

#[test]
fn a_backlog_warns_and_points_at_the_next_sweep() {
    let fx = Fx::new();
    fx.daily("2026-05-01");
    let r = fx.run();
    assert_eq!(r.code, 0);
    r.has("nightly: WARN")
        .has("  → 1 date(s) pending; the next `phantombot nightly` sweep");
    for d in ["02", "03", "04", "05"] {
        fx.daily(&format!("2026-05-{d}"));
    }
    let r = fx.run();
    assert_eq!(r.code, 0);
    r.has("nightly: WARN").has("5 date(s) pending");
}

#[test]
fn a_backlog_nobody_swept_for_a_day_is_an_error() {
    let fx = Fx::new();
    fx.daily("2026-05-01");
    fx.sweep(json!({"last_run": ago(72.0), "last_status": "ok"}));
    let r = fx.run();
    assert_eq!(r.code, 1);
    r.has("nightly: ERR");
}

#[test]
fn a_sweep_in_flight_reads_running() {
    let fx = Fx::new();
    fx.daily("2026-05-01");
    fx.sweep(json!({"current": {
        "date": "2026-05-01", "index": 1, "total": 3, "pid": std::process::id(),
        "started_at": ago(0.0), "updated_at": ago(0.0),
    }}));
    let r = fx.run();
    assert_eq!(r.code, 0);
    r.has("nightly: RUNNING — 1/3 dates, on 2026-05-01");
}

#[test]
fn nightly_errors_are_surfaced_and_omitted_when_clean() {
    let fx = Fx::new();
    assert!(fx.run_with(|i| i.json = true).json()["nightly"]
        .get("errors")
        .is_none());
    fx.sweep(json!({"last_run": ago(0.0), "last_status": "error", "errors": ["stage one died"]}));
    let r = fx.run();
    assert_eq!(r.code, 1);
    r.has("    error: stage one died\n");
    let r = fx.run_with(|i| i.json = true);
    assert_eq!(r.json()["nightly"]["errors"], json!(["stage one died"]));
}

#[test]
fn the_release_ring_is_reported_and_never_a_fault() {
    let mut fx = Fx::new();
    fx.run()
        .has("stable channel")
        .has("installs only promoted releases");
    let j = fx.run_with(|i| i.json = true).json();
    assert_eq!(
        j["update"],
        json!({"channel": "stable", "version": version::VERSION})
    );
    fx.config.update_channel = Some("preview".into());
    let r = fx.run();
    assert_eq!(r.code, 0);
    r.has("preview channel — installs every Preview release (`update_channel` in config.toml)");
}

#[test]
fn json_prints_the_typescript_key_order_and_number_shapes() {
    let fx = Fx::new();
    fx.daily("2026-05-01");
    let r = fx.run_with(|i| i.json = true);
    let j = r.json();
    assert_eq!(j["persona"], "phantom");
    assert_eq!(j["nightly"]["health"], "warning");
    assert_eq!(j["nightly"]["backlog"], 1);
    assert_eq!(j["nightly"]["oldest_pending"], "2026-05-01");
    let top: Vec<&str> = r
        .out
        .lines()
        .filter(|l| l.starts_with("  \""))
        .map(|l| l.trim_start().split('"').nth(1).unwrap())
        .collect();
    assert_eq!(
        top,
        [
            "persona",
            "telegram",
            "phantomchat",
            "vault",
            "orphaned_tasks",
            "nightly",
            "memory_db",
            "capture",
            "embeddings",
            "update",
            "default_persona",
        ]
    );
    // `0`, never `0.0`, and no key at all for an undefined field.
    r.has("\"age_hours\": 0,")
        .lacks("systemd")
        .lacks("null,\n    \"mcp_error");
}

// ── systemd ────────────────────────────────────────────────────────────────

fn units(missing: &[&str], drifted: &[&str], inactive: &[&str], repaired: bool) -> SystemdReport {
    let own = |v: &[&str]| v.iter().map(|s| s.to_string()).collect();
    SystemdReport {
        missing_unit_files: own(missing),
        drifted_unit_files: own(drifted),
        inactive_timers: own(inactive),
        repaired,
    }
}

fn with_units(fx: &Fx, report: SystemdReport) -> Outcome {
    fx.run_with(|i| i.check_systemd = Check::With(Box::new(move |_| Some(report))))
}

#[test]
fn healthy_units_read_ok() {
    let fx = Fx::new();
    let r = with_units(&fx, units(&[], &[], &[], false));
    assert_eq!(r.code, 0);
    r.has("systemd: ok — all unit files present and current, all timers active\n");
    fx.run_with(|i| i.check_systemd = Check::Skip)
        .lacks("systemd:");
}

#[test]
fn unrepaired_unit_damage_fails_and_names_the_fix() {
    let fx = Fx::new();
    let t = "phantombot-tick.timer";
    let r = with_units(&fx, units(&[t], &[], &[t], false));
    assert_eq!(r.code, 1);
    r.has("systemd: WARN — missing: phantombot-tick.timer; inactive: phantombot-tick.timer\n")
        .has("run `phantombot install` to repair");
    let r = with_units(&fx, units(&[], &["phantombot-heartbeat.timer"], &[], false));
    assert_eq!(r.code, 1);
    r.has("drifted: phantombot-heartbeat.timer");
}

#[test]
fn repaired_unit_damage_passes() {
    let fx = Fx::new();
    for report in [
        units(&["phantombot-tick.timer"], &[], &[], true),
        units(&[], &["phantombot-heartbeat.timer"], &[], true),
    ] {
        let r = with_units(&fx, report);
        assert_eq!(r.code, 0);
        r.has("re-rendered units and re-armed timers");
    }
}

#[test]
fn json_carries_the_systemd_block() {
    let r = Fx::new().run_with(|i| {
        i.json = true;
        i.check_systemd = Check::With(Box::new(|_| {
            Some(units(&[], &[], &["phantombot-tick.timer"], false))
        }));
    });
    assert_eq!(
        r.json()["systemd"],
        json!({"missing_unit_files": [], "drifted_unit_files": [],
               "inactive_timers": ["phantombot-tick.timer"], "repaired": false})
    );
}

struct FakeSystemctl {
    active: Vec<String>,
    calls: Vec<String>,
}

impl SystemctlRunner for FakeSystemctl {
    fn run(&mut self, args: &[&str]) -> SystemctlResult {
        self.calls.push(args.join(" "));
        let unit = args.last().copied().unwrap_or_default().to_string();
        let ok = args.get(1) != Some(&"is-active") || self.active.contains(&unit);
        SystemctlResult {
            exit_code: if ok { 0 } else { 3 },
            stdout: if ok { "active\n" } else { "inactive\n" }.into(),
            stderr: String::new(),
            signal: None,
        }
    }
}

#[test]
fn the_unit_check_finds_and_repairs_missing_drifted_and_inactive_units() {
    let t = tempfile::tempdir().unwrap();
    let at = |name: &str| Some(t.path().join(name));
    let paths = PhantombotUnitPathOverrides {
        unit_path: at("phantombot.service"),
        heartbeat_service_path: at("phantombot-heartbeat@.service"),
        heartbeat_timer_path: at("phantombot-heartbeat@.timer"),
        tick_service_path: at("phantombot-tick.service"),
        tick_timer_path: at("phantombot-tick.timer"),
        nightly_service_path: at("phantombot-nightly.service"),
        nightly_timer_path: at("phantombot-nightly.timer"),
    };
    for target in phantombot_unit_targets("/opt/phantombot", &paths) {
        fs::write(&target.path, &target.content).unwrap();
    }
    fs::remove_file(t.path().join("phantombot-tick.timer")).unwrap();
    fs::write(t.path().join("phantombot-heartbeat@.timer"), "old").unwrap();
    let mut ctl = FakeSystemctl {
        active: vec!["phantombot-heartbeat@phantom.timer".into()],
        calls: Vec::new(),
    };
    let personas = ["phantom".to_string(), "kai".to_string()];
    let r = checks::check_units(&mut ctl, "/opt/phantombot", paths, false, &[], &personas);
    assert_eq!(r.missing_unit_files, ["phantombot-tick.timer"]);
    assert_eq!(r.drifted_unit_files, ["phantombot-heartbeat@.timer"]);
    assert_eq!(
        r.inactive_timers,
        ["phantombot-tick.timer", "phantombot-heartbeat@kai.timer"]
    );
    // Report-only: three questions, no writes.
    assert!(!r.repaired);
    assert!(
        ctl.calls.iter().all(|c| c.contains("is-active")),
        "{:?}",
        ctl.calls
    );
    assert!(!t.path().join("phantombot-tick.timer").exists());
}

// ── timers, maintenance ────────────────────────────────────────────────────

fn section(
    last_fired: Option<&str>,
    age: Option<f64>,
    stale: bool,
    threshold: f64,
) -> TimerSection {
    TimerSection {
        last_fired: last_fired.map(str::to_string),
        age_minutes: age,
        stale,
        threshold_minutes: threshold,
    }
}

const FIRED: &str = "2026-05-20T08:55:00.000Z";

fn fresh_tick() -> TimerSection {
    section(Some(FIRED), Some(0.0), false, 5.0)
}

fn fresh_heartbeat() -> TimerSection {
    section(Some(FIRED), Some(2.0), false, 75.0)
}

fn with_timers(fx: &Fx, heartbeat: TimerSection, tick: TimerSection, json: bool) -> Outcome {
    fx.run_with(|i| {
        i.json = json;
        i.check_timers = Check::With(Box::new(move || TimersReport { heartbeat, tick }));
    })
}

#[test]
fn timer_markers_drive_the_lines_and_the_exit_code() {
    let fx = Fx::new();
    let r = with_timers(&fx, fresh_heartbeat(), fresh_tick(), false);
    assert_eq!(r.code, 0);
    r.has("  heartbeat: ok — last fired 2026-05-20T08:55:00.000Z (2m ago, threshold 75m)\n")
        .has("  tick: ok — last fired 2026-05-20T08:55:00.000Z (0m ago, threshold 5m)\n");
    let r = with_timers(
        &fx,
        section(Some(FIRED), Some(240.0), true, 75.0),
        fresh_tick(),
        false,
    );
    assert_eq!(r.code, 1);
    r.has("heartbeat: WARN")
        .has("(240m ago, threshold 75m) — STALE");
    let r = with_timers(&fx, section(None, None, true, 75.0), fresh_tick(), false);
    assert_eq!(r.code, 1);
    r.has("heartbeat: WARN — never recorded");
    fx.run_with(|i| i.check_timers = Check::Skip)
        .lacks("heartbeat:")
        .lacks("tick:");
    let j = with_timers(&fx, fresh_heartbeat(), section(None, None, true, 5.0), true).json();
    assert_eq!(
        j["timers"],
        json!({"heartbeat": {"last_fired": FIRED, "age_minutes": 2, "stale": false, "threshold_minutes": 75},
               "tick": {"stale": true, "threshold_minutes": 5}})
    );
}

fn stale_units_for(
    timers: Option<(TimerSection, TimerSection)>,
    maintenance: Vec<MaintenanceEntry>,
) -> (Vec<String>, Outcome) {
    let seen = Rc::new(RefCell::new(Vec::new()));
    let sink = seen.clone();
    let r = Fx::new().run_with(move |i| {
        i.check_timers = match timers {
            Some((heartbeat, tick)) => {
                Check::With(Box::new(move || TimersReport { heartbeat, tick }))
            }
            None => Check::Skip,
        };
        i.check_maintenance = Check::With(Box::new(move || maintenance));
        i.check_systemd = Check::With(Box::new(move |stale| {
            *sink.borrow_mut() = stale.to_vec();
            Some(units(&[], &[], &[], !stale.is_empty()))
        }));
    });
    let stale = seen.borrow().clone();
    (stale, r)
}

#[test]
fn a_timer_that_stopped_firing_is_re_armed_but_a_never_fired_one_is_not() {
    let zombie = section(Some(FIRED), Some(11_520.0), true, 75.0);
    let (stale, r) = stale_units_for(Some((zombie, fresh_tick())), vec![]);
    assert_eq!(stale, ["phantombot-heartbeat@phantom.timer"]);
    // Still visible this run: the re-arm refreshes the marker for the next.
    assert_eq!(r.code, 1);
    r.has("(re-armed a stalled timer)");

    let never = (
        section(None, None, true, 75.0),
        section(None, None, true, 5.0),
    );
    assert!(stale_units_for(Some(never), vec![]).0.is_empty());

    let tick = section(Some(FIRED), Some(27.0), true, 5.0);
    assert_eq!(
        stale_units_for(Some((fresh_heartbeat(), tick)), vec![]).0,
        ["phantombot-tick.timer"]
    );
}

fn current(persona: &str) -> MaintenanceEntry {
    MaintenanceEntry {
        persona: persona.into(),
        last_heartbeat: Some(FIRED.into()),
        heartbeat_age_minutes: Some(4.0),
        ..Default::default()
    }
}

#[test]
fn a_stale_persona_re_arms_its_own_heartbeat_instance() {
    let mut kai = current("kai");
    kai.heartbeat_stale = true;
    kai.heartbeat_age_minutes = Some(11_520.0);
    let (stale, _) = stale_units_for(None, vec![current("phantom"), kai]);
    assert_eq!(stale, ["phantombot-heartbeat@kai.timer"]);
}

#[test]
fn maintenance_is_listed_per_persona_and_only_warns() {
    let behind = || MaintenanceEntry {
        persona: "kai".into(),
        heartbeat_stale: true,
        nightly_backlog: 3,
        nightly_oldest_pending: Some("2026-08-26".into()),
        ..Default::default()
    };
    let fx = Fx::new();
    let r = fx.run_with(|i| {
        i.check_maintenance = Check::With(Box::new(move || vec![current("phantom"), behind()]));
    });
    assert_eq!(r.code, 0);
    r.has(
        "  maintenance per persona:\n    phantom: ok — heartbeat 4m ago; nightly ledger current\n",
    )
    .has("kai: WARN — heartbeat never fired; nightly 3 date(s) pending (oldest 2026-08-26)")
    .has(&crate::services::platform::heartbeat_status_command(
        "<persona>",
        None,
    ));
    let r = fx.run_with(|i| {
        i.json = true;
        i.check_maintenance = Check::With(Box::new(move || vec![behind()]));
    });
    assert_eq!(
        r.json()["maintenance"],
        json!([{"persona": "kai", "heartbeat_stale": true, "nightly_backlog": 3,
                "nightly_oldest_pending": "2026-08-26"}])
    );
    fx.run_with(|i| i.check_maintenance = Check::Skip)
        .lacks("maintenance per persona:");
}

// ── embeddings, harnesses ──────────────────────────────────────────────────

#[test]
fn the_embeddings_line_is_neutral() {
    let mut fx = Fx::new();
    let r = fx.run();
    assert_eq!(r.code, 0);
    r.has("embeddings: semantic (vector) search off — OKF field-weighted BM25 + link-graph expansion active")
        .has("phantombot embedding")
        .lacks("embeddings: WARN");
    fx.config.embeddings = json!({"provider": "gemini", "gemini": {"apiKey": "", "dims": 1536}});
    fx.run().has("semantic (vector) search off");
    fx.config.embeddings = json!({"provider": "gemini", "gemini": {"apiKey": "k", "dims": 1536}});
    fx.run()
        .has("embeddings: semantic (vector) search ON — provider 'gemini'");
    assert_eq!(
        fx.run_with(|i| i.json = true).json()["embeddings"],
        json!({"provider": "gemini", "semantic_search": true})
    );
    let mut oai =
        json!({"provider": "openai-compatible", "openaiCompatible": {"baseUrl": "http://x"}});
    fx.config.embeddings = oai.clone();
    fx.run().has("search off");
    oai["openaiCompatible"]["model"] = json!("m");
    fx.config.embeddings = oai;
    fx.run().has("search ON — provider 'openai-compatible'");
}

fn harness(id: &str, resolved: Option<&str>, state_key: StateKey) -> HarnessAvailability {
    HarnessAvailability {
        id: id.into(),
        bin: id.into(),
        resolved: resolved.map(str::to_string),
        source: None,
        state_key,
    }
}

fn with_harnesses(fx: &Fx, json: bool, repair: bool, checks: Vec<HarnessAvailability>) -> Outcome {
    fx.run_with(|i| {
        i.json = json;
        i.repair = repair;
        i.check_harnesses = Check::With(Box::new(move || HarnessesReport {
            path: "/service/path".into(),
            checks,
        }));
    })
}

#[test]
fn a_missing_harness_binary_fails() {
    let fx = Fx::new();
    let r = with_harnesses(&fx, false, true, vec![harness("pi", None, StateKey::Id)]);
    assert_eq!(r.code, 1);
    r.has("harnesses: WARN — pi: 'pi' not found\n")
        .has("PHANTOMBOT_<HARNESS>_BIN");
    assert!(!fx.root.path().join("state.json").exists());
}

#[test]
fn json_carries_the_harness_checks_and_repair_saves_the_bins() {
    let fx = Fx::new();
    let found = || {
        vec![
            harness("claude", Some("/bin/claude"), StateKey::Id),
            harness("native", Some("/bin/self"), StateKey::Never),
            harness("pi-host", Some("/bin/pi"), StateKey::Key("pi".into())),
        ]
    };
    let r = with_harnesses(&fx, true, false, found());
    assert_eq!(r.code, 0);
    assert_eq!(
        r.json()["harnesses"],
        json!({"path": "/service/path", "checks": [
            {"id": "claude", "bin": "claude", "resolved": "/bin/claude"},
            {"id": "native", "bin": "native", "stateKey": null, "resolved": "/bin/self"},
            {"id": "pi-host", "bin": "pi-host", "stateKey": "pi", "resolved": "/bin/pi"}]})
    );
    let state = fx.root.path().join("state.json");
    assert!(!state.exists(), "--no-repair wrote state.json");
    with_harnesses(&fx, true, true, found());
    let saved: Value = serde_json::from_str(&fs::read_to_string(state).unwrap()).unwrap();
    assert_eq!(
        saved["harness_bins"],
        json!({"claude": "/bin/claude", "pi": "/bin/pi"})
    );
}

// ── pi extension ───────────────────────────────────────────────────────────

#[test]
fn the_pi_extension_line_follows_the_report() {
    let fx = Fx::new();
    // (should exist, present, drifted, repaired) → (exit code, line)
    for (state, code, line) in [
        (
            (true, false, true, false),
            1,
            "WARN — managed capability-routing extension missing at /x",
        ),
        (
            (true, false, true, true),
            0,
            "WARN — stamped managed capability-routing extension into /x",
        ),
        (
            (true, true, true, true),
            0,
            "ok — re-stamped drifted capability-routing extension at /x",
        ),
        (
            (true, true, true, false),
            1,
            "WARN — managed capability-routing extension drifted at /x",
        ),
        (
            (true, true, false, false),
            0,
            "ok — managed capability-routing extension present and current at /x",
        ),
        (
            (false, true, true, false),
            1,
            "WARN — stale capability-routing extension present at /x",
        ),
        (
            (false, true, true, true),
            0,
            "ok — removed stale capability-routing extension at /x",
        ),
        (
            (false, false, false, false),
            0,
            "ok — no routing capability configured",
        ),
    ] {
        let (should_exist, present, drifted, repaired) = state;
        let r = fx.run_with(|i| {
            i.check_pi_extension = Check::With(Box::new(move || PiExtensionReport {
                should_exist,
                present,
                drifted,
                dir: "/x".into(),
                repaired,
            }));
        });
        assert_eq!(r.code, code, "{state:?}");
        r.has(&format!("  pi extension: {line}"));
    }
}

fn routing(model: &str) -> Option<PiRouting> {
    Some(PiRouting {
        provider: Some("openrouter".into()),
        primary_model: Some(model.into()),
        image_model: Some(model.into()),
        coding_model: Some(model.into()),
        ..Default::default()
    })
}

/// phantom (the default) routes through instances only, kai and jake through
/// the top-level table: the 2026-09-15 rig whose doctor runs flipped the one
/// shared extension dir back and forth.
fn roster() -> (Fx, Config, Config) {
    let mut fx = Fx::new();
    for p in ["kai", "jake"] {
        fx.sweep_for(p, json!({"last_run": ago(0.0), "last_status": "ok"}));
    }
    fx.config.autostart_personas = Some(vec!["kai".into(), "jake".into()]);
    let plain = fx.config.clone();
    let top = |model: &str| {
        let mut c = plain.clone();
        c.harnesses.chain = vec!["native".into()];
        c.harnesses.pi.routing = routing(model);
        c
    };
    let (kai, jake) = (top("glm-kai"), top("gpt-jake"));
    fx.config.harnesses.chain = vec!["pi-primary".into()];
    fx.config.harnesses.instances = Some(BTreeMap::from([(
        "pi-primary".to_string(),
        HarnessInstance {
            kind: "native".into(),
            bin: String::new(),
            routing: routing("glm-default"),
            max_old_space_mb: None,
        },
    )]));
    (fx, kai, jake)
}

fn stamped(agent: &Path) -> Value {
    let file = agent.join("extensions/capability-routing/routing.json");
    serde_json::from_str(&fs::read_to_string(file).unwrap()).unwrap()
}

#[test]
fn every_personas_doctor_run_converges_on_the_default_routing() {
    let (mut fx, kai, jake) = roster();
    let agent = fx.root.path().join("agent");
    let phantom = fx.config.clone();
    let layers = |all: &[(&str, &Config)]| -> Vec<(String, Config)> {
        all.iter()
            .map(|(n, c)| (n.to_string(), (*c).clone()))
            .collect()
    };
    let want = json!({"primaryModel": "glm-default", "imageModel": "glm-default"});
    let everyone = [("phantom", &phantom), ("kai", &kai), ("jake", &jake)];
    for (persona, config, map, line) in [
        (
            "kai",
            &kai,
            layers(&everyone),
            "stamped managed capability-routing extension",
        ),
        (
            "phantom",
            &phantom,
            layers(&everyone[1..]),
            "present and current",
        ),
        ("jake", &jake, layers(&everyone), "present and current"),
    ] {
        fx.layers = map;
        let r = fx.run_loading(Some(config.clone()), &no_load, |i| {
            i.persona = Some(persona);
            i.pi_extension_agent_dir = Some(agent.clone());
        });
        assert_eq!(r.code, 0, "{persona}: {}", r.out);
        r.has(line);
        assert_eq!(stamped(&agent), want, "{persona}");
    }
}

#[test]
fn the_extension_dir_is_removed_when_nobody_routes_and_only_with_repair() {
    let mut fx = Fx::new();
    let agent = fx.root.path().join("agent");
    let dir = agent.join("extensions/capability-routing");
    let run = |fx: &Fx, repair: bool| {
        fx.run_with(|i| {
            i.repair = repair;
            i.pi_extension_agent_dir = Some(agent.clone());
        })
    };
    let plain = fx.config.clone();
    fx.config.harnesses.chain = vec!["native".into()];
    fx.config.harnesses.pi.routing = routing("old");
    assert_eq!(run(&fx, false).code, 1);
    assert!(!dir.exists());
    assert_eq!(run(&fx, true).code, 0);
    assert!(dir.exists());
    fx.config = plain;
    assert_eq!(run(&fx, false).code, 1);
    assert!(dir.exists());
    let r = run(&fx, true);
    assert_eq!(r.code, 0);
    r.has("removed stale");
    assert!(!dir.exists());
    let r = run(&fx, true);
    assert_eq!(r.code, 0);
    r.has("correctly absent");
}

/// Runs `f` with every warning of its thread's engine scope captured.
fn warnings(f: impl FnOnce()) -> Vec<String> {
    let lines: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink = lines.clone();
    let scope = crate::engine_scope::EngineScope {
        log_sink: Some(Arc::new(move |line: &str| {
            sink.lock().unwrap().push(line.to_string())
        })),
        ..Default::default()
    };
    crate::engine_scope::run_in_engine_scope(scope, f);
    let mut all = lines.lock().unwrap().clone();
    all.retain(|l| l.contains("\"level\":\"warn\""));
    all
}

#[test]
fn a_roster_without_the_default_layer_warns() {
    let (mut fx, kai, jake) = roster();
    let agent = fx.root.path().join("agent");
    fx.layers = vec![("kai".into(), kai.clone()), ("jake".into(), jake)];
    let lines = warnings(|| {
        let r = fx.run_loading(Some(kai), &no_load, |i| {
            i.persona = Some("kai");
            i.pi_extension_agent_dir = Some(agent.clone());
        });
        assert_eq!(r.code, 0, "{}", r.out);
    });
    assert!(lines
        .iter()
        .any(|l| l.contains("pi-extension roster has no layer for the default persona")));
    // Deterministic: the first capable layer of what is left.
    assert_eq!(stamped(&agent)["primaryModel"], "glm-kai");
}

#[test]
fn a_layer_that_does_not_load_warns_once_and_drops_out() {
    let (mut fx, _, jake) = roster();
    let agent = fx.root.path().join("agent");
    fx.config.harnesses.instances = None;
    let host = fx.config.clone();
    let load = |p: Option<&str>| match p {
        None => Ok(host.clone()),
        Some("jake") => Ok(jake.clone()),
        Some(p) => Err(format!("{p}/config.toml is not valid TOML")),
    };
    let lines = warnings(|| {
        let r = fx.run_loading(None, &load, |i| {
            i.pi_extension_agent_dir = Some(agent.clone());
        });
        assert_eq!(r.code, 0, "{}", r.out);
    });
    let failed: Vec<&String> = lines
        .iter()
        .filter(|l| l.contains("doctor: persona config load failed"))
        .collect();
    assert_eq!(failed.len(), 1);
    assert!(failed[0].contains("kai"));
    assert_eq!(stamped(&agent)["primaryModel"], "gpt-jake");
}

// ── editors ────────────────────────────────────────────────────────────────

fn editor(action: &'static str) -> EditorReport {
    EditorReport {
        editor: "zed".into(),
        action,
        settings_path: "/x/zed".into(),
        error: (action == "error").then(|| "not parseable as JSONC".into()),
        proposed_api: None,
        proposed_api_error: None,
    }
}

#[test]
fn editor_lines_and_exit_codes() {
    let fx = Fx::new();
    for (action, code, line) in [
        ("not-detected", 0, "ok — not installed on this machine"),
        ("current", 0, "ok — registered and current in /x/zed"),
        ("registered", 0, "ok — registered phantombot in /x/zed"),
        (
            "updated",
            0,
            "ok — updated phantombot registration (binary path changed) in /x/zed",
        ),
        (
            "stale",
            1,
            "WARN — registration missing or out of date in /x/zed",
        ),
        (
            "error",
            1,
            "WARN — could not register in /x/zed — not parseable as JSONC",
        ),
    ] {
        let r = fx.run_with(|i| {
            i.repair = false;
            i.check_editor_connectors = Check::With(Box::new(move |repair| {
                assert!(!repair, "report-only mode must reach the editors");
                vec![editor(action)]
            }));
        });
        assert_eq!(r.code, code, "{action}");
        r.has(&format!("  editor (zed): {line}"));
    }
}

#[test]
fn an_unlisted_proposed_api_fails_even_when_the_extension_is_current() {
    let fx = Fx::new();
    for (api, code, line) in [
        ("current", 0, None),
        ("enabled", 0, Some("proposed-api: allow-listed")),
        ("stale", 1, Some("proposed-api: NOT allow-listed")),
        (
            "error",
            1,
            Some("proposed-api: could not be allow-listed — denied"),
        ),
    ] {
        let r = fx.run_with(|i| {
            i.check_editor_connectors = Check::With(Box::new(move |_| {
                let mut e = editor("current");
                e.proposed_api = Some(api);
                e.proposed_api_error = (api == "error").then(|| "denied".into());
                vec![e]
            }));
        });
        assert_eq!(r.code, code, "{api}");
        match line {
            Some(line) => r.has(line),
            None => r.lacks("proposed-api"),
        };
    }
}

// ── memory database, logs ──────────────────────────────────────────────────

#[test]
fn a_corrupt_database_fails_with_the_recovery_command() {
    let fx = Fx::new();
    fs::write(&fx.config.memory_db_path, "not a database, just text").unwrap();
    let r = fx.run();
    assert_eq!(r.code, 1);
    r.has("memory db: WARN — integrity check FAILED")
        .has("no healthy restore point found");
    let backups = fx.root.path().join("backups");
    fs::create_dir_all(&backups).unwrap();
    let good = backups.join("memory.20260821T000000Z.sqlite");
    rusqlite::Connection::open(&good)
        .unwrap()
        .execute_batch("CREATE TABLE t (v TEXT)")
        .unwrap();
    // A newer but broken snapshot is walked past, never recommended.
    fs::write(backups.join("memory.20260822T000000Z.sqlite"), "broken").unwrap();
    let r = fx.run();
    assert_eq!(r.code, 1);
    r.has(&format!(
        "phantombot memory restore --from {} --yes",
        good.display()
    ));
}

#[test]
fn a_database_without_restore_points_is_ok() {
    let r = Fx::new().run();
    assert_eq!(r.code, 0);
    r.has("memory db: ok — 0 MB, 0 restore point(s)\n")
        .has("no restore points yet");
}

#[test]
fn a_database_older_than_the_schema_stamp_is_not_called_corrupt() {
    let fx = Fx::new();
    rusqlite::Connection::open(&fx.config.memory_db_path)
        .unwrap()
        .execute_batch("CREATE TABLE t (v TEXT)")
        .unwrap();
    let r = fx.run();
    assert_eq!(r.code, 0);
    r.has("memory db: ok");
}

#[test]
fn a_markdown_drawer_still_on_disk_is_surfaced() {
    let fx = Fx::new();
    fs::write(fx.dir("phantom").join("memory/norms.md"), "# Norms\n").unwrap();
    fx.run()
        .has("still on disk: memory/norms.md")
        .has("--retire");
}

#[test]
fn service_logs_report_size_and_the_live_log_over_the_cap() {
    let fx = Fx::new();
    let logs = fx.root.path().join("logs");
    fs::create_dir_all(&logs).unwrap();
    let run = |json: bool| {
        let dir = logs.clone();
        fx.run_with(move |i| {
            i.json = json;
            i.service_log_dir = Check::With(dir);
        })
    };
    fs::write(logs.join("tick.out.log"), "x").unwrap();
    let r = run(false);
    assert_eq!(r.code, 0);
    r.has("service logs: ok — 0 MB in ").lacks("over cap");
    let big = fs::File::create(logs.join("tick.out.log")).unwrap();
    big.set_len(configured_max_bytes() + 1).unwrap();
    fs::write(logs.join("tick.out.log.1"), "x").unwrap();
    let r = run(false);
    assert_eq!(r.code, 0, "an over-cap log is rotated, not a failure");
    r.has("service logs: WARN")
        .has("over cap: tick.out.log\n")
        .lacks("tick.out.log.1");
    let j = run(true).json();
    assert_eq!(
        j["service_logs"]["bytes"],
        json!(configured_max_bytes() + 2)
    );
    assert_eq!(j["service_logs"]["over_cap"], json!(["tick.out.log"]));
    fx.run().lacks("service logs:");
}

// ── default persona ────────────────────────────────────────────────────────

#[test]
fn the_default_persona_names_its_provenance() {
    let fx = Fx::new();
    let j = fx.run_with(|i| i.json = true).json();
    assert_eq!(
        j["default_persona"],
        json!({"resolved": "phantom", "provenance": "builtin", "exists": true, "served": true,
               "defect": null, "mcp_servers": 0, "mcp_elsewhere": [], "healthy": true,
               "detail": "usable; 0 MCP server(s); served"})
    );
    fs::write(
        fx.root.path().join("state.json"),
        json!({"default_persona": "phantom"}).to_string(),
    )
    .unwrap();
    let r = fx.run();
    assert_eq!(r.code, 0);
    r.has("default persona: ok — 'phantom' (from state.json)")
        .has("state.json OUTRANKS config.toml");
}

#[test]
fn an_empty_mcp_registry_beside_a_populated_one_only_warns() {
    let fx = Fx::new();
    fs::create_dir_all(fx.dir("kai")).unwrap();
    let servers =
        json!({"mcpServers": {"mail": {"transport": "http", "url": "http://127.0.0.1:2587"}}});
    fs::write(fx.dir("kai").join("mcp.json"), servers.to_string()).unwrap();
    let r = fx.run();
    assert_eq!(r.code, 0);
    r.has("default persona: WARN")
        .has("no MCP servers registered while kai has some");
    fs::write(fx.dir("phantom").join("mcp.json"), "{ nope").unwrap();
    let r = fx.run();
    assert_eq!(r.code, 1);
    r.has("mcp.json does not load: ");
}

#[test]
fn a_default_persona_whose_dir_is_gone_fails() {
    let mut fx = Fx::new();
    fx.config.default_persona = "ghost".into();
    let r = fx.run_with(|i| i.persona = Some("phantom"));
    assert_eq!(r.code, 1);
    r.has("NOT usable: no persona dir on disk");
}

// ── phantomchat ────────────────────────────────────────────────────────────

/// Mints an identity.json and returns its secret.
fn identify(fx: &Fx, persona: &str) -> [u8; 32] {
    fs::create_dir_all(fx.dir(persona)).unwrap();
    identity::get_or_create(&fx.dir(persona)).unwrap()
}

fn channel(fx: &Fx, persona: &str, body: Value) {
    fs::write(fx.dir(persona).join("phantomchat.json"), body.to_string()).unwrap();
}

/// A persona with a channel that `sender` may address.
fn paired(fx: &Fx, persona: &str) {
    identify(fx, persona);
    let sender = identity::encode_nsec(&identity::generate_secret());
    let npub = crate::channels::phantomchat::persona_store::identity_from_nsec(&sender)
        .unwrap()
        .npub;
    channel(
        fx,
        persona,
        json!({"relays": ["wss://a"], "allowed_npubs": [npub]}),
    );
}

#[test]
fn a_persona_without_phantomchat_is_not_a_finding() {
    let fx = Fx::new();
    let r = fx.run();
    assert_eq!(r.code, 0);
    r.has("phantomchat: ok — not configured on any persona");
    fx.run_with(|i| i.check_phantomchat = Check::Skip)
        .lacks("phantomchat:");
}

#[test]
fn a_runnable_phantomchat_persona_shows_its_npub_and_never_the_nsec() {
    let fx = Fx::new();
    paired(&fx, "phantom");
    let r = fx.run();
    assert_eq!(r.code, 0);
    r.has("phantomchat: ok — 1 listener(s) across 1 persona(s)")
        .has("runnable on 1 relay(s), 1 allowed sender(s) (npub1")
        .lacks("nsec1");
    let r = fx.run_with(|i| i.json = true);
    let entry = &r.json()["phantomchat"]["personas"][0];
    assert_eq!(
        (&entry["relays"], &entry["allowed"]),
        (&json!(1), &json!(1))
    );
    r.lacks("nsec1");
}

#[test]
fn each_way_a_channel_fails_to_load_is_named() {
    let fx = Fx::new();
    channel(&fx, "phantom", json!({"relays": ["wss://a"]}));
    let r = fx.run();
    assert_eq!(r.code, 1);
    r.has("phantomchat: WARN")
        .has("identity.json is missing — no usable key");

    let id = fx.dir("phantom").join("identity.json");
    fs::write(&id, json!({"nsec": "nsec1notactuallyakey"}).to_string()).unwrap();
    let r = fx.run();
    assert_eq!(r.code, 1);
    r.has("identity.json holds an invalid nsec")
        .lacks("phantomchat.json is unparseable");

    fs::remove_file(id).unwrap();
    identify(&fx, "phantom");
    fs::write(fx.dir("phantom").join("phantomchat.json"), "{ not json").unwrap();
    let r = fx.run();
    assert_eq!(r.code, 1);
    r.has("phantomchat.json is unparseable — identity.json itself is fine");
}

#[test]
fn the_autostart_roster_gates_phantomchat_listeners() {
    let mut fx = Fx::new();
    paired(&fx, "phantom");
    paired(&fx, "kai");
    // Absent: every configured identity starts.
    let r = fx.run();
    assert_eq!(r.code, 0);
    r.has("phantomchat: ok — 2 listener(s)");
    // Present, even empty: the default persona plus what it names.
    fx.config.autostart_personas = Some(vec![]);
    let r = fx.run();
    assert_eq!(r.code, 1);
    r.has("persona 'kai': configured but not in autostart_personas")
        .has("delete phantomchat.json")
        .has("persona 'phantom': runnable");
}

#[test]
fn an_unpaired_persona_is_surfaced_but_not_fatal() {
    let fx = Fx::new();
    identify(&fx, "phantom");
    channel(
        &fx,
        "phantom",
        json!({"relays": ["wss://a"], "allowed_npubs": []}),
    );
    let r = fx.run();
    assert_eq!(r.code, 0);
    r.has("nothing can reach it yet");
    channel(&fx, "phantom", json!({"relays": ["wss://a"], "tofu": true}));
    fx.run().has("runnable on 1 relay(s), 0 allowed sender(s)");
}

// ── vault ──────────────────────────────────────────────────────────────────

#[test]
fn a_persona_with_no_vault_is_healthy_and_stays_unprovisioned() {
    let fx = Fx::new();
    let r = fx.run();
    assert_eq!(r.code, 0);
    r.has("vault: ok — 1 persona(s) checked")
        .has("no vault yet");
    assert!(!fx.dir("phantom").join("identity.json").exists());
    assert!(!fx.dir("phantom").join("vault.sqlite").exists());
    fx.run_with(|i| i.check_vault = Check::Skip).lacks("vault:");
}

#[test]
fn readable_secrets_are_counted_and_never_printed() {
    let fx = Fx::new();
    let secret = identify(&fx, "phantom");
    let vault = Vault::open_or_create(&fx.dir("phantom"), &secret).unwrap();
    vault
        .set("OPENAI_API_KEY", "sk-super-secret-value")
        .unwrap();
    vault.set("GITHUB_TOKEN", "ghp_another_secret").unwrap();
    drop(vault);
    let r = fx.run();
    assert_eq!(r.code, 0);
    r.has("2 secret(s) readable");
    let j = fx.run_with(|i| i.json = true);
    assert_eq!(j.json()["vault"]["personas"][0]["secrets"], 2);
    for r in [r, j] {
        r.lacks("sk-super-secret-value").lacks("ghp_another_secret");
    }
}

#[test]
fn a_vault_that_cannot_be_read_fails_and_names_what_is_lost() {
    let fx = Fx::new();
    let secret = identify(&fx, "phantom");
    let vault = Vault::open_or_create(&fx.dir("phantom"), &secret).unwrap();
    vault
        .set("STALE_KEY", "written-under-the-old-identity")
        .unwrap();
    drop(vault);
    fs::remove_file(fx.dir("phantom").join("identity.json")).unwrap();
    let r = fx.run();
    assert_eq!(r.code, 1);
    r.has("vault: WARN").has("identity.json is missing");
    // A new identity: the file survives, its rows do not decrypt.
    identify(&fx, "phantom");
    let r = fx.run();
    assert_eq!(r.code, 1);
    r.has("0 secret(s) readable, 1 will NOT decrypt: STALE_KEY")
        .lacks("written-under-the-old-identity");
}

// ── native keys ────────────────────────────────────────────────────────────

#[test]
fn an_unresolvable_native_key_fails_and_a_repaired_one_passes() {
    let fx = Fx::new();
    let with = |resolved: bool, how: Option<&str>| {
        let key = NativeKey {
            persona: None,
            id: "pi-primary".into(),
            secret_name: "PHANTOMBOT_PI_API_KEY_PI_PRIMARY".into(),
            provider: Some("openrouter".into()),
            resolved,
            repaired_with: how.map(str::to_string),
        };
        fx.run_with(|i| {
            i.check_harness_config = Check::With(Box::new(move |_| {
                Some(HarnessConfigReport {
                    native_keys: vec![key],
                    ..Default::default()
                })
            }));
        })
    };
    let r = with(false, None);
    assert_eq!(r.code, 1);
    r.has(
        "native key (default chain, pi-primary): FAIL — no API key found for provider 'openrouter'",
    )
    .has("PHANTOMBOT_PI_API_KEY_PI_PRIMARY");
    let r = with(true, Some("copied from auth-store"));
    assert_eq!(r.code, 0);
    r.has("native key (default chain, pi-primary): OK — PHANTOMBOT_PI_API_KEY_PI_PRIMARY (copied from auth-store)");
}

/// alice serves one native slot, stated in both the host and her own config.
fn alice() -> (Fx, Config) {
    let mut fx = Fx::new();
    fs::create_dir_all(fx.dir("alice")).unwrap();
    fs::remove_dir_all(fx.dir("phantom")).unwrap();
    fx.config.default_persona = "alice".into();
    fx.config.harnesses.chain = vec!["pi-primary".into()];
    fx.config.harnesses.instances = Some(BTreeMap::from([(
        "pi-primary".to_string(),
        HarnessInstance {
            kind: "native".into(),
            bin: String::new(),
            routing: routing("openai/gpt-5"),
            max_old_space_mb: None,
        },
    )]));
    let config = fx.config.clone();
    (fx, config)
}

fn key_audit(
    fx: &Fx,
    config: &Config,
    repair: bool,
    ask: &mut dyn FnMut(&str) -> Option<String>,
) -> Option<HarnessConfigReport> {
    harness_config_report(HarnessConfigInput {
        host: config,
        config,
        persona: "alice",
        repair,
        path_env: "",
        load_config: &|_| Ok(config.clone()),
        auth_path: Some(&fx.root.path().join("no-auth.json")),
        ask_key: ask,
    })
    .unwrap()
}

#[test]
fn an_inspection_reports_missing_keys_without_minting_a_vault() {
    let (fx, config) = alice();
    let mut ask = |_: &str| -> Option<String> { panic!("asked without repair") };
    let keys = key_audit(&fx, &config, false, &mut ask)
        .unwrap()
        .native_keys;
    // Once for the host chain, once for the persona that serves it.
    let who: Vec<Option<&str>> = keys.iter().map(|k| k.persona.as_deref()).collect();
    assert_eq!(who, [None, Some("alice")]);
    assert!(keys.iter().all(|k| k.id == "pi-primary" && !k.resolved));
    assert!(!fx.dir("alice").join("identity.json").exists());
    assert!(!fx.dir("alice").join("vault.sqlite").exists());
}

#[test]
fn repair_asks_for_a_missing_key_and_saves_it_in_the_personas_vault() {
    let (fx, config) = alice();
    let mut questions = Vec::new();
    let mut ask = |q: &str| {
        questions.push(q.to_string());
        Some("  sk-pasted \n".to_string())
    };
    let report = key_audit(&fx, &config, true, &mut ask).unwrap_or_default();
    // One vault serves both entries: asked for the default chain first, the
    // persona's own audit had already run and is asked in turn.
    assert!(questions[0]
        .starts_with("No API key found for the default persona's chain (provider: openrouter)."));
    assert!(report.native_keys.iter().all(|k| k.resolved));
    let secret = identity::read_secret(&fx.dir("alice")).unwrap();
    let vault = Vault::open_existing(&fx.dir("alice"), &secret).unwrap();
    let saved = vault.get("PHANTOMBOT_PI_API_KEY_PI_PRIMARY").unwrap();
    assert_eq!(saved.unwrap().unwrap(), "sk-pasted");
    // Healthy now: nothing to say, and nobody is asked again.
    let mut ask = |_: &str| -> Option<String> { panic!("asked again") };
    assert!(key_audit(&fx, &config, true, &mut ask).is_none());
}

#[test]
fn a_declined_key_question_stays_a_failure() {
    let (fx, config) = alice();
    let report = key_audit(&fx, &config, true, &mut |_| Some("  ".into())).unwrap();
    assert!(report.native_keys.iter().all(|k| !k.resolved));
}

#[test]
fn harness_config_findings_are_printed_per_file() {
    let r = Fx::new().run_with(|i| {
        i.check_harness_config = Check::With(Box::new(|_| {
            let file = |persona: Option<&str>, written: bool, error: Option<&str>| ConfigFile {
                path: "/c.toml".into(),
                persona: persona.map(str::to_string),
                changes: vec![ConfigChange {
                    path: "harnesses.chain".into(),
                    from: "[\"pi\"]".into(),
                    to: "[\"native\"]".into(),
                    reason: "why".into(),
                }],
                written,
                backup_path: written.then(|| "/c.toml.bak".into()),
                error: error.map(str::to_string),
            };
            Some(HarnessConfigReport {
                files: vec![
                    file(None, true, None),
                    file(Some("kai"), false, None),
                    file(Some("lena"), false, Some("unreadable: denied")),
                ],
                warnings: vec!["'pi' has no binary".into()],
                native_keys: vec![],
            })
        }));
    });
    // A pending migration is a notice: startup already maps it in memory.
    assert_eq!(r.code, 0);
    r.has("  harness config (host config): migrated — /c.toml\n    harnesses.chain: [\"pi\"] → [\"native\"] (why)\n    backup: /c.toml.bak\n")
        .has("  harness config (persona 'kai'): pending — /c.toml")
        .has("run `phantombot doctor` without --no-repair to write it")
        .has("  harness config (persona 'lena'): WARN — /c.toml")
        .has("    → unreadable: denied\n")
        .has("  harness: WARN — 'pi' has no binary\n");
}

// ── decision model ─────────────────────────────────────────────────────────

fn deciding(judge: bool, router: bool) -> Fx {
    let mut fx = Fx::new();
    fx.config.jev = Some(DecisionModel {
        provider: "openrouter".into(),
        stated_provider: None,
        model: "typesafe/jev-1.13".into(),
        base_url: None,
        key_env: "PHANTOMBOT_JEV_API_KEY".into(),
        api_key: Some("sk-test".into()),
        judge: DecisionJudge {
            enabled: judge,
            timeout_ms: 1500,
            threshold: 70.0,
        },
        router: DecisionConsumer {
            enabled: router,
            timeout_ms: 800,
        },
    });
    fx
}

fn ledger(fx: &Fx, consumer: &str, calls: i64, fallbacks: i64, started: String, error: &str) {
    let body = json!({consumer: {
        "calls": calls, "fallbacks": fallbacks, "window_started_at": started,
        "last_fallback_at": started, "last_error": error, "consecutive_fallbacks": fallbacks,
    }});
    fs::write(fx.dir("phantom").join(".jev-health.json"), body.to_string()).unwrap();
}

#[test]
fn the_decision_model_section_follows_the_configuration() {
    Fx::new().run().lacks("decision model");
    let r = deciding(true, false).run();
    assert_eq!(r.code, 0);
    r.has("decision model: ok — openrouter 'typesafe/jev-1.13' · enabled; no calls recorded in this window yet\n");
    deciding(false, false)
        .run()
        .has("no consumer enabled — harness judge · keyword router deciding");
}

#[test]
fn decision_model_fallbacks_are_named_and_never_fatal() {
    let fx = deciding(true, false);
    ledger(&fx, "judge", 9, 4, ago(0.0), "401 Unauthorized");
    let r = fx.run();
    assert_eq!(r.code, 0);
    r.has("decision model: DEGRADED")
        .has("judge fell back 4/9 call(s) to the harness judge — last error: 401 Unauthorized")
        .has("falling back to the harness judge / keyword scorer on those calls (last 24h)");
    ledger(&fx, "judge", 9, 0, ago(0.0), "");
    fx.run().has("judge decided 9/9 call(s)");
    // The router is off, so yesterday's router outage is nobody's problem.
    ledger(&fx, "router", 5, 5, ago(0.0), "timeout");
    fx.run().has("decision model: ok").lacks("DEGRADED");
}

#[test]
fn an_unresolved_decision_key_is_degraded_before_the_first_call() {
    let mut fx = deciding(true, true);
    fx.config.jev.as_mut().unwrap().api_key = None;
    let r = fx.run();
    assert_eq!(r.code, 0);
    r.has("decision model: DEGRADED")
        .has("the key (PHANTOMBOT_JEV_API_KEY) is unresolved in vault/env — judge falling back to the harness judge on every call; router falling back to the keyword scorer on every call")
        .has("every call falls back");
    let j = fx.run_with(|i| i.json = true).json();
    assert_eq!(j["decision_model"]["key_missing"], true);
}

#[test]
fn an_expired_window_stops_reading_as_degraded() {
    let fx = deciding(true, false);
    ledger(&fx, "judge", 7, 7, ago(72.0), "401 Unauthorized");
    let r = fx.run();
    assert_eq!(r.code, 0);
    r.has("decision model: ok")
        .has("(last fallback ")
        .has("outside the current window)")
        .lacks("fell back 7/7");
}

// ── scheduled tasks ────────────────────────────────────────────────────────

fn add_task(fx: &Fx, persona: &str, description: &str, next_run_at: i64) -> i64 {
    drop(crate::memory::store::open(&fx.config.memory_db_path).unwrap());
    let store = task_store::open_write(&fx.config.memory_db_path).unwrap();
    store
        .add(&NewTask {
            persona,
            description,
            schedule: "0 * * * *",
            prompt: "x",
            now: next_run_at - 1,
            next_run_at,
            next_review_at: next_run_at,
            one_off: false,
            expires_at: None,
            max_runs: None,
            silent: false,
            created_by: "test",
            command: None,
            command_secrets: &[],
            trusted: false,
            deliver_to: None,
        })
        .unwrap()
}

#[test]
fn an_orphaned_task_fails_until_repair_deactivates_it() {
    let fx = Fx::new();
    let soon = js::now_ms() as i64 + 3_600_000;
    let id = add_task(&fx, "ghost", "poller for a deleted persona", soon);
    let kept = add_task(&fx, "phantom", "mine", soon);
    let store = task_store::open_write(&fx.config.memory_db_path).unwrap();
    let active = |id: i64| store.get(id).unwrap().unwrap().active;
    let r = fx.run_with(|i| i.repair = false);
    assert_eq!(r.code, 1);
    r.has("  tasks: WARN — 1 active task(s) whose persona dir is missing (run with repair to deactivate)\n")
        .has(&format!("    task {id} (ghost): poller for a deleted persona\n"));
    assert!(active(id));
    let r = fx.run();
    assert_eq!(r.code, 0);
    r.has("deactivated this run");
    assert!(!active(id));
    assert!(active(kept));
    let runs = store.runs(id).unwrap();
    assert_eq!(runs.len(), 1);
    assert!(runs[0].output_excerpt.contains("deactivated by doctor"));
    fx.run().lacks("tasks:");
}

#[test]
fn a_running_claim_is_judged_against_its_own_budget() {
    let fx = Fx::new();
    let now = js::now_ms() as i64;
    let claimed = now - 45 * 60_000;
    let long = add_task(&fx, "phantom", "long budget job", claimed);
    let legacy = add_task(&fx, "phantom", "legacy claim job", claimed);
    let dead = add_task(&fx, "phantom", "dead runner", claimed);
    let store = task_store::open_write(&fx.config.memory_db_path).unwrap();
    let me = crate::tasks::format::hostname().unwrap();
    let pid = std::process::id() as i32;
    for (id, pid) in [(long, pid), (legacy, pid), (dead, i32::MAX)] {
        store
            .claim_for_run(id, claimed, &me, pid, claimed)
            .unwrap()
            .unwrap();
    }
    store
        .adopt_claim_pid(long, pid, Some(120 * 60_000))
        .unwrap();
    let r = fx.run_with(|i| i.repair = false);
    assert_eq!(r.code, 0, "warn-only");
    r.has(&format!("  scheduled tasks: ok — task {long} \"long budget job\" (phantom) claimed 45m ago (budget 120m)"))
        .has(&format!("  scheduled tasks: WARN — task {legacy} \"legacy claim job\" (phantom) claimed 45m ago (budget 30m)"))
        .has(&format!("task {dead} \"dead runner\" (phantom) has a STALE claim"));
}

#[test]
fn a_starved_recurring_task_is_overdue() {
    let fx = Fx::new();
    let now = js::now_ms() as i64;
    let day = 86_400_000;
    let starved = add_task(&fx, "phantom", "starved", now - 60 * day);
    let late = add_task(&fx, "phantom", "merely late", now - day);
    fx.run()
        .has(&format!(
            "task {starved} \"starved\" (phantom) overdue 86400m past its schedule"
        ))
        .lacks(&format!("task {late} "));
}

// ── which persona's layer ──────────────────────────────────────────────────

#[test]
fn the_env_persona_picks_the_layer_that_is_diagnosed() {
    let mut fx = Fx::new();
    fx.sweep_for("leo", json!({"last_run": ago(0.0), "last_status": "ok"}));
    fx.config.embeddings = json!({"provider": "gemini", "gemini": {"apiKey": ""}});
    let host = fx.config.clone();
    let mut leo = host.clone();
    leo.persona_layer = Some("leo".into());
    leo.embeddings = json!({"provider": "openai-compatible",
                            "openaiCompatible": {"baseUrl": "http://x", "model": "m"}});
    let load = |p: Option<&str>| {
        Ok(match p {
            Some("leo") => leo.clone(),
            _ => host.clone(),
        })
    };
    let r = fx.run_loading(None, &load, |i| i.json = true);
    let j = r.json();
    assert_eq!(j["persona"], "phantom");
    assert_eq!(
        j["embeddings"],
        json!({"provider": "gemini", "semantic_search": false})
    );
    fx.env.insert("PHANTOMBOT_PERSONA".into(), "leo".into());
    let j = fx.run_loading(None, &load, |i| i.json = true).json();
    assert_eq!(j["persona"], "leo");
    assert_eq!(
        j["embeddings"],
        json!({"provider": "openai-compatible", "semantic_search": true})
    );
}

#[test]
fn repair_defaults_on_and_no_repair_turns_it_off() {
    let parse = |args: &[&str]| {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        cli::parse_args(&args, DOCTOR_ARGS).unwrap()
    };
    assert!(parse(&[]).truthy("repair"));
    assert!(!parse(&["--no-repair"]).truthy("repair"));
    // `--fix` is what the hints say; repair is already the default.
    assert!(parse(&["--fix"]).truthy("repair"));
    assert!(parse(&["--json"]).truthy("json"));
}

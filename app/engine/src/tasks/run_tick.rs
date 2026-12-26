//! `runTick` (src/cli/tick.ts), ported: the two-phase tick orchestrator.
//!
//! Phase A runs under the single-instance tick lock — the fire marker is
//! recorded first (even when the lock is held), then the stale-maintenance
//! self-heal (#510), then [`select_and_claim`] expires, sweeps, selects and
//! claims due tasks. The lock is RELEASED before Phase B: from there the
//! per-task claims, not the lock, are what stops a second tick double-firing.
//!
//! Phase B runs lock-free: command-backed tasks first, in-process and serial
//! (bounded by the persona's hard timeout, claim budget recorded as that
//! timeout, #668), then agent wakes dispatched as detached children through
//! [`spawn_wake_child`]. The parent exits after dispatch, for a scoped wake only
//! once the child has left the tick's control group (bounded); the child owns
//! the run.

use super::dispatch::{
    build_command_env, run_command_task, spawn_wake_child, wake_child_env, WakeChildOpts,
    WakeClaims, WakeErrSink, WakeSpawner,
};
use super::store::{Ms, Store, Task};
use super::tick::{select_and_claim, GroupGoneCheck, SelectOpts};
use crate::log;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// `ENV_TASK_CAPABILITY`: the poller's ask child borrows only this.
pub const ENV_TASK_CAPABILITY: &str = "PHANTOMBOT_TASK_CAPABILITY";

/// `createTaskCapability`'s handle: a loopback endpoint descriptor for the
/// command's env, closed when the fire ends.
pub trait TaskCapability {
    fn descriptor(&self) -> String;
    fn close(&mut self);
}

/// Builds the poller's task-capability endpoint for one fire. `Err` is a
/// bind/spawn failure: `createTaskCapability` throws in TypeScript and the
/// fire is recorded as an error without running the command.
pub type CapabilityFactory<'a> =
    &'a mut dyn FnMut(&Task, u64) -> Result<Box<dyn TaskCapability>, String>;

/// The claim surface the wake spawner needs, backed by the open store.
/// `Arc<Store>` so the spawner's `'static` exit callbacks can hold it (#671).
struct StoreClaims {
    store: Arc<Mutex<Store>>,
    open: Arc<AtomicBool>,
}

impl WakeClaims for StoreClaims {
    fn store_open(&self) -> bool {
        self.open.load(Ordering::SeqCst)
    }
    fn adopt(&self, task_id: i64, pid: i32) {
        if self.store_open() {
            if let Ok(s) = self.store.lock() {
                s.adopt_claim_pid(task_id, pid, None);
            }
        }
    }
    fn release(&self, task_id: i64) {
        if self.store_open() {
            if let Ok(s) = self.store.lock() {
                s.release_claim(task_id);
            }
        }
    }
}

pub struct RunTickInput<'a> {
    pub now: Ms,
    /// `hostname()` recorded on each claim.
    pub host: &'a str,
    /// Dispatcher pid recorded on each claim before the child adopts its own.
    pub pid: i32,
    pub lock_path: PathBuf,
    pub store: Arc<Mutex<Store>>,
    /// `config.personasDir`: where the persona dirs (and command task cwds) are.
    pub personas_dir: &'a Path,
    /// `[tick] max_concurrent_wakes`, floored at 1.
    pub max_concurrent_wakes: usize,
    pub turns_dir: Option<&'a Path>,
    pub group_gone: Option<GroupGoneCheck<'a>>,
    /// `healMaintenance`: the stale-maintenance self-heal (#510). `None` skips
    /// it; the caller supplies the installed-binary/interval gating.
    pub heal: Option<&'a mut dyn FnMut()>,
    /// `effectiveConfigFor(task.persona).harnessHardTimeoutMs`.
    pub command_timeout_ms: &'a dyn Fn(&Task) -> u64,
    /// `buildCommandEnv` inputs.
    pub ambient_env: &'a BTreeMap<String, String>,
    pub vault_tracked: &'a [String],
    pub vault_loaded_persona_dir: bool,
    /// `getPersonaSecretStrict(config, name, persona)`: the TASK persona's own
    /// vault value (existing vault only), keyed by (name, persona).
    pub secret_from_vault: &'a mut dyn FnMut(&str, &str) -> Option<String>,
    /// `createTaskCapability`; `None` leaves the env var unset.
    pub capability: Option<CapabilityFactory<'a>>,
    /// `recordTickFired` — called before the lock so a held tick still marks.
    pub record_fired: &'a dyn Fn(f64),
    /// The wake-child spawn seam.
    pub spawner: &'a mut dyn WakeSpawner,
    pub err: &'a Arc<dyn WakeErrSink>,
    pub out: &'a mut dyn FnMut(&str),
    /// `tickSelfCommand`: the binary and its leading args (`["tick"]`).
    pub self_cmd: (String, Vec<String>),
    pub user_bus: bool,
    pub systemd_booted: bool,
    pub in_unit: bool,
    /// The spawner's `now` seam (scope-exit dispatch window).
    pub clock: Arc<dyn Fn() -> i64 + Send + Sync>,
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `runTick`: 0 on success (including "previous tick still running"), 1 on
/// a store failure.
pub fn run_tick(input: &mut RunTickInput<'_>) -> i32 {
    let now = input.now;

    // Record that the tick timer fired — even if the body exits early
    // because the lock is held (doctor reads the marker's mtime).
    (input.record_fired)(now as f64);

    let mut lock = match crate::run_lock::acquire_run_lock(&input.lock_path) {
        Ok(h) => h,
        Err(conflict) => {
            log::info(
                "tick: previous tick still running, skipping",
                &[("holderPid", Value::from(conflict.pid))],
            );
            return 0;
        }
    };

    // Stale-maintenance self-heal (#510), gated by the caller.
    if let Some(heal) = input.heal.as_deref_mut() {
        let healed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(heal));
        if healed.is_err() {
            log::warn(
                "tick: maintenance self-heal threw unexpectedly",
                &[("error", Value::from("panic"))],
            );
        }
    }

    // ══ Phase A — selection + claiming, under the tick lock ══
    let selection = {
        let opts = SelectOpts {
            now,
            host: input.host,
            pid: input.pid,
            max_concurrent_wakes: input.max_concurrent_wakes,
            personas_dir: input.personas_dir,
            turns_dir: input.turns_dir,
            group_gone: input.group_gone,
        };
        let sel = match input.store.lock() {
            Ok(s) => select_and_claim(&s, &opts),
            Err(_) => None,
        };
        // The lock covers SELECTION ONLY (issue #631). From here on the
        // claims — not the lock — stop a second tick double-firing a task.
        lock.release();
        match sel {
            Some(s) => s,
            None => {
                log::error("tick: task store unavailable", &[]);
                return 1;
            }
        }
    };

    if selection.commands.is_empty() && selection.wakes.is_empty() {
        return 0;
    }

    // ══ Phase B — dispatch, lock-free ══
    // Command tasks first, in-process and serial.
    for task in &selection.commands {
        run_one_command(input, task, now);
    }

    // Agent wakes: detached children. On a no-linger host every due wake is
    // refused; only the FIRST refusal logs in full (#672 review).
    let open = Arc::new(AtomicBool::new(true));
    let claims: Arc<dyn WakeClaims> = Arc::new(StoreClaims {
        store: input.store.clone(),
        open: open.clone(),
    });
    let mut refusal_dedupe = false;
    for task in &selection.wakes {
        let env = wake_child_env(input.ambient_env, input.vault_tracked, &task.persona);
        let mut opts = WakeChildOpts {
            task,
            err: input.err,
            claims: &claims,
            spawner: input.spawner,
            env,
            self_cmd: input.self_cmd.clone(),
            user_bus: input.user_bus,
            systemd_booted: input.systemd_booted,
            in_unit: input.in_unit,
            refusal_dedupe: Some(&mut refusal_dedupe),
            now: input.clock.clone(),
        };
        spawn_wake_child(&mut opts);
    }
    open.store(false, Ordering::SeqCst);
    0
}

/// One claimed command-backed fire, run to completion in-process.
fn run_one_command(input: &mut RunTickInput<'_>, task: &Task, now: Ms) {
    let started_at = std::time::Instant::now();
    let timeout_ms = (input.command_timeout_ms)(task);
    let store = input.store.clone();

    // #668: record the command's timeout as the claim's budget, so its stale
    // TTL is 2× what it may legitimately run for.
    if let Ok(s) = store.lock() {
        s.adopt_claim_pid(task.id, input.pid, Some(timeout_ms as Ms));
    }

    let command = task.command.clone().unwrap_or_default();
    let cwd = input.personas_dir.join(&task.persona);
    // `createTaskCapability` throws before the command runs when the endpoint
    // cannot bind — the fire is recorded as an error, exit code 1.
    let mut capability: Option<Box<dyn TaskCapability>> = None;
    let mut run_error: Option<String> = None;
    let mut final_text = String::new();
    let mut exit_code = 0;
    match input.capability.as_mut().map(|make| make(task, timeout_ms)) {
        Some(Ok(cap)) => capability = Some(cap),
        Some(Err(e)) => {
            log::error(
                "tick: task threw",
                &[
                    ("id", Value::from(task.id)),
                    ("error", Value::from(crate::log::redact(&e))),
                ],
            );
            run_error = Some(e);
            exit_code = 1;
        }
        None => {}
    }
    let mut env = build_command_env(
        input.ambient_env,
        &task.persona,
        &task.command_env_names,
        input.vault_tracked,
        input.vault_loaded_persona_dir,
        &mut |name: &str| (input.secret_from_vault)(name, &task.persona),
    );
    if let Some(cap) = capability.as_deref() {
        env.insert(ENV_TASK_CAPABILITY.into(), cap.descriptor());
    }
    if run_error.is_none() {
        let result = run_command_task(&command, timeout_ms, &cwd, &env);
        final_text = result.output;
        exit_code = result.exit_code;
        if exit_code != 0 {
            run_error = Some(format!("command exited {exit_code}"));
        }
    }
    if let Some(cap) = capability.as_deref_mut() {
        cap.close();
    }

    let output_excerpt = match &run_error {
        Some(err) => {
            if final_text.is_empty() {
                format!("ERROR: {err}")
            } else {
                format!("ERROR: {err}\n{final_text}")
            }
        }
        None => final_text.clone(),
    };
    let status = if run_error.is_some() { "error" } else { "ok" };

    // Quiet-by-default: tick never auto-posts the reply; `delivered` stays
    // false for back-compat with the task_runs schema.
    if let Ok(s) = store.lock() {
        s.log_run(
            task.id,
            now,
            status,
            exit_code as i64,
            &output_excerpt,
            false,
        );
        s.record_run(task.id, now, crate::schedule::next_operator_fire);
        s.release_claim(task.id);
    }

    let duration_ms = started_at.elapsed().as_millis() as i64;
    if let Some(err) = &run_error {
        log::error(
            "tick: command task failed",
            &[
                ("taskId", Value::from(task.id)),
                ("description", Value::from(task.description.clone())),
                ("persona", Value::from(task.persona.clone())),
                ("durationMs", Value::from(duration_ms)),
                ("exitCode", Value::from(exit_code)),
                ("error", Value::from(crate::log::redact(err))),
            ],
        );
    } else {
        log::info(
            "tick: command task completed",
            &[
                ("taskId", Value::from(task.id)),
                ("description", Value::from(task.description.clone())),
                ("persona", Value::from(task.persona.clone())),
                ("durationMs", Value::from(duration_ms)),
                ("outputChars", Value::from(utf16_len(&final_text))),
            ],
        );
    }
    (input.out)(&format!(
        "tick: task {} done ({} chars, {status})\n",
        task.id,
        utf16_len(&final_text)
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::dispatch::StderrWakeSink;
    use crate::tasks::store::open_write;
    use std::sync::Mutex;

    const T0: i64 = 1_797_782_700_000;

    struct NoopSpawner {
        spawned: Vec<i64>,
    }
    impl WakeSpawner for NoopSpawner {
        fn spawn(
            &mut self,
            cmd: &str,
            args: &[String],
            _env: &BTreeMap<String, String>,
            _on_exit: Box<dyn FnOnce(Option<i32>) + Send>,
        ) -> Result<Option<u32>, String> {
            let _ = cmd;
            if let Some(id) = args.iter().rev().nth(0) {
                if let Ok(n) = id.parse::<i64>() {
                    self.spawned.push(n);
                }
            }
            Ok(Some(4242))
        }
        fn wait_detached(&mut self, _pid: u32) -> crate::tasks::dispatch::Detached {
            crate::tasks::dispatch::Detached::Moved
        }
    }

    fn setup(tag: &str) -> (std::path::PathBuf, Arc<Mutex<Store>>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "pbot-runtick-{tag}-{}-{}",
            std::process::id(),
            crate::memory::store::random_uuid()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("personas/omar")).unwrap();
        std::fs::create_dir_all(dir.join("turns")).unwrap();
        let db = dir.join("memory.sqlite");
        {
            let c = rusqlite::Connection::open(&db).unwrap();
            c.execute_batch("PRAGMA journal_mode = WAL").unwrap();
            c.execute_batch(crate::memory::store::SCHEMA_V1).unwrap();
        }
        let store = Arc::new(Mutex::new(open_write(&db).expect("open store")));
        (dir, store, db)
    }

    fn insert_task(db: &Path, persona: &str, command: Option<&str>, next_run: Ms) {
        let c = rusqlite::Connection::open(db).unwrap();
        let iso = crate::js::iso(next_run as f64);
        let review = crate::js::iso((next_run + 86_400_000) as f64);
        c.execute(
            "INSERT INTO tasks (persona, description, schedule, prompt, created_at, next_run_at, next_review_at, command) VALUES (?, 'd', '*/10 * * * *', 'p', ?, ?, ?, ?)",
            rusqlite::params![persona, iso, iso, review, command],
        )
        .unwrap();
    }

    static EMPTY_ENV: std::sync::LazyLock<BTreeMap<String, String>> =
        std::sync::LazyLock::new(BTreeMap::new);

    fn run(
        dir: &Path,
        store: Arc<Mutex<Store>>,
        spawner: &mut dyn WakeSpawner,
        lines: &mut dyn FnMut(&str),
    ) -> i32 {
        let fired = |_ms: f64| {};
        let err: Arc<dyn WakeErrSink> = Arc::new(StderrWakeSink);
        let clock: Arc<dyn Fn() -> i64 + Send + Sync> = Arc::new(move || T0);
        let personas = dir.join("personas");
        let turns = dir.join("turns");
        let mut input = RunTickInput {
            now: T0,
            host: "testhost",
            pid: 111,
            lock_path: dir.join("tick.lock"),
            store,
            personas_dir: &personas,
            max_concurrent_wakes: 1,
            turns_dir: Some(&turns),
            group_gone: None,
            heal: None,
            command_timeout_ms: &|_t| 5_000,
            ambient_env: &EMPTY_ENV,
            vault_tracked: &[],
            vault_loaded_persona_dir: false,
            secret_from_vault: &mut |_k, _p| None,
            capability: None,
            record_fired: &fired,
            spawner,
            err: &err,
            out: lines,
            self_cmd: ("phantombot".into(), vec!["tick".into()]),
            user_bus: true,
            systemd_booted: false,
            in_unit: false,
            clock,
        };
        run_tick(&mut input)
    }

    #[test]
    fn held_lock_records_fire_and_skips() {
        let (dir, store, _db) = setup("lock");
        let lock_path = dir.join("tick.lock");
        let _held = crate::run_lock::acquire_run_lock(&lock_path).unwrap();
        let fired = Mutex::new(Vec::<f64>::new());
        let rec = |ms: f64| fired.lock().unwrap().push(ms);
        let mut lines = |_s: &str| {};
        let mut spawner = NoopSpawner { spawned: vec![] };
        let err: Arc<dyn WakeErrSink> = Arc::new(StderrWakeSink);
        let clock: Arc<dyn Fn() -> i64 + Send + Sync> = Arc::new(move || T0);
        let personas = dir.join("personas");
        let turns = dir.join("turns");
        let mut input = RunTickInput {
            now: T0,
            host: "testhost",
            pid: 111,
            lock_path,
            store,
            personas_dir: &personas,
            max_concurrent_wakes: 1,
            turns_dir: Some(&turns),
            group_gone: None,
            heal: None,
            command_timeout_ms: &|_t| 5_000,
            ambient_env: &EMPTY_ENV,
            vault_tracked: &[],
            vault_loaded_persona_dir: false,
            secret_from_vault: &mut |_k, _p| None,
            capability: None,
            record_fired: &rec,
            spawner: &mut spawner,
            err: &err,
            out: &mut lines,
            self_cmd: ("phantombot".into(), vec!["tick".into()]),
            user_bus: true,
            systemd_booted: false,
            in_unit: false,
            clock,
        };
        assert_eq!(run_tick(&mut input), 0);
        assert_eq!(fired.lock().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn command_task_runs_logs_and_releases_claim() {
        let (dir, store, db) = setup("cmd");
        insert_task(&db, "omar", Some("echo hi"), T0 - 1000);
        let mut spawner = NoopSpawner { spawned: vec![] };
        let lines: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let mut out = |s: &str| lines.lock().unwrap().push(s.to_string());
        assert_eq!(run(&dir, store.clone(), &mut spawner, &mut out), 0);
        let t = store.lock().unwrap().get(1).unwrap().unwrap();
        assert!(t.claim.is_none());
        assert_eq!(t.run_count, 1);
        let runs = store.lock().unwrap().runs(1).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, "ok");
        let lines = lines.lock().unwrap();
        assert!(
            lines[0].starts_with("tick: task 1 done (3 chars, ok)\n"),
            "{:?}",
            lines
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wake_task_dispatches_and_adopts_child_pid() {
        let (dir, store, db) = setup("wake");
        insert_task(&db, "omar", None, T0 - 1000);
        let mut spawner = NoopSpawner { spawned: vec![] };
        let mut out = |_s: &str| {};
        assert_eq!(run(&dir, store.clone(), &mut spawner, &mut out), 0);
        assert_eq!(spawner.spawned, vec![1]);
        let t = store.lock().unwrap().get(1).unwrap().unwrap();
        let claim = t.claim.expect("claim held by child");
        assert_eq!(claim.pid, 4242);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

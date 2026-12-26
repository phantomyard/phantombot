//! When the nightly sweep gets triggered (src/lib/nightlyTrigger.ts).
//!
//! There is no 02:00 timer any more. Two event-driven triggers replace it:
//! `startup` (`phantombot run` fires a detached sweep) and `rollover` (the
//! 30-min heartbeat notices the calendar day changed and fires one). Both are
//! safe to fire redundantly: the sweep is ledger-driven and idempotent.
//!
//! HOW the sweep is launched matters as much as when: on systemd the rollover
//! trigger runs inside a `Type=oneshot` unit whose cgroup is torn down the
//! instant the heartbeat exits, which killed the detached child seconds after
//! it started. [`build_nightly_launch`] wraps the bare invocation in
//! `systemd-run --user` so the sweep owns its cgroup; elsewhere it stays a
//! bare detached child.

use std::process::{Command, Stdio};

use serde_json::json;

use crate::js;
use crate::log;
use crate::services::systemd::PHANTOMBOT_SERVICE_PATH;

/// Why a sweep was fired. Logged, and useful in tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NightlyTriggerReason {
    Startup,
    Rollover,
    Manual,
}

impl NightlyTriggerReason {
    pub fn as_str(self) -> &'static str {
        match self {
            NightlyTriggerReason::Startup => "startup",
            NightlyTriggerReason::Rollover => "rollover",
            NightlyTriggerReason::Manual => "manual",
        }
    }
}

/// The calendar day used for daily-file NAMING, so rollover detection and the
/// files it is detecting rollover FOR agree on where the boundary is (UTC).
pub fn daily_file_date(at_ms: f64) -> String {
    js::iso(at_ms).chars().take(10).collect()
}

/// Has the calendar day rolled over between the previous heartbeat fire and
/// now? No marker (`None` / empty / unparseable) is deliberately NOT a
/// rollover: startup already fired a sweep. A clock stepped backwards yields a
/// previous date in the future, which is not a rollover either.
pub fn day_rolled_over(prev_iso: Option<&str>, now_ms: f64) -> bool {
    let Some(prev) = prev_iso.filter(|s| !s.is_empty()) else {
        return false;
    };
    let Some(prev_ms) = js::parse_iso(prev) else {
        return false;
    };
    daily_file_date(prev_ms) < daily_file_date(now_ms)
}

/// Resolved facts about the host that decide HOW the sweep is launched.
/// Injectable so the decision is testable without a systemd box.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NightlyHostEnv {
    /// `process.platform`.
    pub platform: String,
    /// Absolute path to `systemd-run`, or `None` when it is not installed.
    pub systemd_run_path: Option<String>,
    /// Is this host booted under systemd (`/run/systemd/system` exists)?
    pub systemd_booted: bool,
    /// Is there a systemd --user session to own a transient unit?
    pub user_session_runtime_dir: Option<String>,
    /// Home directory, used to resolve the env files the unit sources.
    pub home: String,
}

const SYSTEMD_RUN_PATHS: [&str; 2] = ["/usr/bin/systemd-run", "/bin/systemd-run"];

fn platform_name() -> &'static str {
    if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "windows") {
        "win32"
    } else {
        std::env::consts::OS
    }
}

/// Probe the real host.
pub fn detect_nightly_host_env() -> NightlyHostEnv {
    NightlyHostEnv {
        platform: platform_name().to_string(),
        systemd_run_path: SYSTEMD_RUN_PATHS
            .iter()
            .find(|p| std::path::Path::new(p).exists())
            .map(|p| (*p).to_string()),
        systemd_booted: std::path::Path::new("/run/systemd/system").exists(),
        user_session_runtime_dir: std::env::var("XDG_RUNTIME_DIR").ok(),
        home: crate::paths::home().to_string_lossy().into_owned(),
    }
}

/// `persona.replace(/[^A-Za-z0-9:_.-]/g, "-")` then `.slice(0, max_units)`.
/// JavaScript runs the regex per UTF-16 code unit, so an astral character
/// becomes two `-` characters; the cap counts UTF-16 units too.
fn safe_unit_part(persona: &str, max_units: usize) -> String {
    let mut out = String::new();
    let mut used = 0usize;
    for ch in persona.chars() {
        if used >= max_units {
            break;
        }
        let units = ch.len_utf16();
        // TS replaces first, then slices: a pair straddling the cap keeps the
        // dashes that fit, so take `min(units, max_units - used)` units.
        let take = units.min(max_units - used);
        if ch.is_ascii_alphanumeric() || matches!(ch, ':' | '_' | '.' | '-') {
            out.push(ch);
            used += 1;
        } else {
            for _ in 0..take {
                out.push('-');
            }
            used += take;
        }
    }
    out
}

/// A transient unit name for one sweep. systemd unit names accept only
/// `[A-Za-z0-9:_.\-]`, and a persona name is user-supplied, so everything else
/// is folded to `-`. The timestamp+pid suffix keeps two concurrent launches
/// from colliding on a name (`--collect` reaps each one once it finishes).
pub fn nightly_unit_name(persona: &str, at_ms: f64, pid: u32) -> String {
    let safe = safe_unit_part(persona, 48);
    let stamp: String = js::iso(at_ms)
        .chars()
        .filter(|c| *c != '-' && *c != ':')
        .take(15)
        .collect();
    format!("phantombot-nightly-{safe}-{stamp}-{pid}")
}

/// What to actually execute, and whether it is the transient-unit path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NightlyLaunch {
    pub command: String,
    pub args: Vec<String>,
    /// True when this launches a transient systemd unit rather than a bare child.
    pub transient: bool,
}

/// The bare `phantombot nightly` argv for this build (dev script vs binary).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BareCommand {
    pub command: String,
    pub args: Vec<String>,
}

/// `bareNightlyCommand(persona)` from `process.argv[1]` / `process.execPath`.
pub fn bare_nightly_command(persona: &str, entry: Option<&str>, exec_path: &str) -> BareCommand {
    let entry = entry.unwrap_or("");
    let dev = entry.ends_with(".ts") || entry.ends_with(".js");
    let args = if dev {
        vec![
            entry.to_string(),
            "nightly".to_string(),
            "--persona".to_string(),
            persona.to_string(),
        ]
    } else {
        vec![
            "nightly".to_string(),
            "--persona".to_string(),
            persona.to_string(),
        ]
    };
    BareCommand {
        command: exec_path.to_string(),
        args,
    }
}

/// The same PATH the installed units pin, with `%h` resolved here: unit-file
/// specifiers are expanded by the unit-file parser, and transient properties
/// go over D-Bus where they are not. Derived from
/// [`PHANTOMBOT_SERVICE_PATH`] rather than restated.
fn nightly_unit_path(home: &str) -> String {
    PHANTOMBOT_SERVICE_PATH.replace("%h", home)
}

/// Wrap the bare `phantombot nightly` invocation in `systemd-run --user` when
/// the host is systemd, and leave it bare otherwise. `unit_name` defaults to
/// [`nightly_unit_name`] at the current time and pid.
pub fn build_nightly_launch(
    bare: &BareCommand,
    persona: &str,
    env: &NightlyHostEnv,
    unit_name: Option<&str>,
) -> NightlyLaunch {
    let usable = env.platform == "linux"
        && env.systemd_booted
        && env
            .systemd_run_path
            .as_deref()
            .is_some_and(|p| !p.is_empty())
        && env
            .user_session_runtime_dir
            .as_deref()
            .is_some_and(|d| !d.is_empty());
    if !usable {
        return NightlyLaunch {
            command: bare.command.clone(),
            args: bare.args.clone(),
            transient: false,
        };
    }
    let name = match unit_name {
        Some(n) => n.to_string(),
        None => nightly_unit_name(persona, js::now_ms(), std::process::id()),
    };
    let systemd_run = env.systemd_run_path.clone().unwrap_or_default();
    let mut args = vec![
        "--user".to_string(),
        "--quiet".to_string(),
        "--collect".to_string(),
        format!("--unit={name}"),
        format!("--description=Phantombot nightly sweep ({persona})"),
        format!(
            "--property=Environment=PATH={}",
            nightly_unit_path(&env.home)
        ),
        "--".to_string(),
        bare.command.clone(),
    ];
    args.extend(bare.args.iter().cloned());
    NightlyLaunch {
        command: systemd_run,
        args,
        transient: true,
    }
}

/// The process operations [`spawn_nightly_sweep_with`] needs, so tests never
/// launch anything.
pub trait NightlySpawner {
    /// `spawnSync(command, args, { stdio: "ignore" })`: the exit status when
    /// the process ran, or the error text when it could not start.
    fn run_sync(&self, command: &str, args: &[String]) -> Result<i32, String>;
    /// Detached, unref'd child (`spawn(..., { detached: true, stdio: "ignore" })`).
    fn spawn_detached(&self, command: &str, args: &[String]) -> Result<(), String>;
}

/// The real spawner.
pub struct SystemSpawner;

impl NightlySpawner for SystemSpawner {
    fn run_sync(&self, command: &str, args: &[String]) -> Result<i32, String> {
        Command::new(command)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.code().unwrap_or(-1))
            .map_err(|e| e.to_string())
    }

    fn spawn_detached(&self, command: &str, args: &[String]) -> Result<(), String> {
        let mut cmd = Command::new(command);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // SAFETY: setsid is async-signal-safe and touches no Rust state.
            unsafe {
                cmd.pre_exec(|| {
                    if libc::setsid() == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // Node's `detached: true`: DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP.
            cmd.creation_flags(0x0000_0008 | 0x0000_0200);
            crate::detached_stdio::keep_own_stdio_from_children();
        }
        let mut child = cmd.spawn().map_err(|e| e.to_string())?;
        // Node's `child.unref()` lets the child outlive us, but libuv still
        // reaps it on SIGCHLD; Rust only reaps in `wait()`. Reap on a helper
        // thread (the `ProcessWakeSpawner` pattern) so a long-lived daemon
        // does not collect one zombie per sweep.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }
}

/// How the sweep was launched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpawnedVia {
    SystemdRun,
    Detached,
    Failed,
}

/// The outcome of [`spawn_nightly_sweep_with`] (the TS logs and returns void).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpawnOutcome {
    pub via: SpawnedVia,
    pub systemd_error: Option<String>,
}

/// Fire a `phantombot nightly` for the given persona so that it OUTLIVES its
/// caller. On systemd hosts the sweep is launched as a transient `--user`
/// unit (synchronously, so the unit is registered before a heartbeat caller
/// exits); a failing `systemd-run` falls back to the bare detached child.
pub fn spawn_nightly_sweep_with(
    persona: &str,
    reason: NightlyTriggerReason,
    env: &NightlyHostEnv,
    bare: &BareCommand,
    spawner: &dyn NightlySpawner,
) -> SpawnOutcome {
    let launch = build_nightly_launch(bare, persona, env, None);
    let mut systemd_error = None;

    if launch.transient {
        match spawner.run_sync(&launch.command, &launch.args) {
            Ok(0) => {
                log::info(
                    "nightly: spawned sweep",
                    &[
                        ("persona", json!(persona)),
                        ("reason", json!(reason.as_str())),
                        ("via", json!("systemd-run")),
                    ],
                );
                return SpawnOutcome {
                    via: SpawnedVia::SystemdRun,
                    systemd_error: None,
                };
            }
            Ok(status) => {
                log::warn(
                    "nightly: systemd-run failed, falling back to detached child",
                    &[
                        ("persona", json!(persona)),
                        ("reason", json!(reason.as_str())),
                        ("status", json!(status)),
                        ("error", json!(null)),
                    ],
                );
                systemd_error = Some(format!("systemd-run exited with status {status}"));
            }
            Err(error) => {
                log::warn(
                    "nightly: systemd-run threw, falling back to detached child",
                    &[
                        ("persona", json!(persona)),
                        ("reason", json!(reason.as_str())),
                        ("error", json!(error)),
                    ],
                );
                systemd_error = Some(error);
            }
        }
    }

    match spawner.spawn_detached(&bare.command, &bare.args) {
        Ok(()) => {
            log::info(
                "nightly: spawned sweep",
                &[
                    ("persona", json!(persona)),
                    ("reason", json!(reason.as_str())),
                    ("via", json!("detached")),
                ],
            );
            SpawnOutcome {
                via: SpawnedVia::Detached,
                systemd_error,
            }
        }
        Err(error) => {
            log::warn(
                "nightly: could not spawn sweep",
                &[
                    ("persona", json!(persona)),
                    ("reason", json!(reason.as_str())),
                    ("error", json!(error)),
                ],
            );
            SpawnOutcome {
                via: SpawnedVia::Failed,
                systemd_error: systemd_error.or(Some(error)),
            }
        }
    }
}

/// Whether a `phantombot nightly` sweep should be fired (TS returns void).
pub fn spawn_nightly_sweep(
    persona: &str,
    reason: NightlyTriggerReason,
    env: &NightlyHostEnv,
) -> SpawnOutcome {
    let entry = std::env::args().nth(1);
    let exec_path = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let bare = bare_nightly_command(persona, entry.as_deref(), &exec_path);
    spawn_nightly_sweep_with(persona, reason, env, &bare, &SystemSpawner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn ms(iso: &str) -> f64 {
        js::parse_iso(iso).expect("valid iso")
    }

    #[test]
    fn daily_file_date_uses_the_utc_basis_the_daily_writer_uses() {
        assert_eq!(daily_file_date(ms("2026-06-01T23:30:00Z")), "2026-06-01");
        assert_eq!(daily_file_date(ms("2026-06-02T00:00:00Z")), "2026-06-02");
    }

    #[test]
    fn day_rolled_over_is_true_when_the_previous_fire_was_an_earlier_day() {
        assert!(day_rolled_over(
            Some("2026-06-01T23:45:00Z"),
            ms("2026-06-02T00:15:00Z")
        ));
    }

    #[test]
    fn day_rolled_over_is_false_within_the_same_day_even_23_hours_apart() {
        assert!(!day_rolled_over(
            Some("2026-06-01T00:30:00Z"),
            ms("2026-06-01T23:30:00Z")
        ));
    }

    #[test]
    fn day_rolled_over_is_false_with_no_marker() {
        assert!(!day_rolled_over(None, ms("2026-06-02T00:15:00Z")));
        assert!(!day_rolled_over(Some(""), ms("2026-06-02T00:15:00Z")));
    }

    #[test]
    fn day_rolled_over_is_false_on_an_unparseable_marker() {
        assert!(!day_rolled_over(
            Some("not-a-date"),
            ms("2026-06-02T00:15:00Z")
        ));
    }

    #[test]
    fn day_rolled_over_is_false_when_the_clock_stepped_backwards() {
        assert!(!day_rolled_over(
            Some("2026-06-03T10:00:00Z"),
            ms("2026-06-02T09:00:00Z")
        ));
    }

    #[test]
    fn day_rolled_over_is_true_across_a_multi_day_gap() {
        assert!(day_rolled_over(
            Some("2026-05-26T09:00:00Z"),
            ms("2026-06-02T09:00:00Z")
        ));
    }

    fn bare() -> BareCommand {
        BareCommand {
            command: "/usr/local/bin/phantombot".into(),
            args: vec!["nightly".into(), "--persona".into(), "robbie".into()],
        }
    }

    fn systemd_env() -> NightlyHostEnv {
        NightlyHostEnv {
            platform: "linux".into(),
            systemd_run_path: Some("/usr/bin/systemd-run".into()),
            systemd_booted: true,
            user_session_runtime_dir: Some("/run/user/1000".into()),
            home: "/home/robbie".into(),
        }
    }

    #[test]
    fn systemd_hosts_launch_a_transient_unit_not_a_bare_child() {
        let l = build_nightly_launch(
            &bare(),
            "robbie",
            &systemd_env(),
            Some("phantombot-nightly-robbie-x"),
        );
        assert!(l.transient);
        assert_eq!(l.command, "/usr/bin/systemd-run");
        assert!(l.args.contains(&"--user".to_string()));
        assert!(l.args.contains(&"--collect".to_string()));
        assert!(l
            .args
            .contains(&"--unit=phantombot-nightly-robbie-x".to_string()));
        let sep = l.args.iter().position(|a| a == "--").expect("-- separator");
        assert!(sep > 0);
        let mut expected = vec![bare().command];
        expected.extend(bare().args);
        assert_eq!(&l.args[sep + 1..], &expected[..]);
    }

    #[test]
    fn the_transient_unit_pins_path_and_sources_no_plaintext_env_file() {
        let l = build_nightly_launch(&bare(), "robbie", &systemd_env(), None);
        assert!(l.transient);
        assert!(!l.args.iter().any(|a| a.contains("EnvironmentFile=")));
        let path = l
            .args
            .iter()
            .find(|a| a.starts_with("--property=Environment=PATH="))
            .expect("PATH property");
        assert!(!path.contains("%h"));
        assert!(path.contains("/home/robbie/.local/bin"));
    }

    #[test]
    fn the_pinned_path_stays_in_lockstep_with_the_installed_units() {
        let l = build_nightly_launch(&bare(), "robbie", &systemd_env(), None);
        let path = l
            .args
            .iter()
            .find(|a| a.starts_with("--property=Environment=PATH="))
            .expect("PATH property");
        assert_eq!(
            path,
            &format!(
                "--property=Environment=PATH={}",
                PHANTOMBOT_SERVICE_PATH.replace("%h", "/home/robbie")
            )
        );
    }

    #[test]
    fn no_secrets_are_passed_on_the_command_line() {
        let l = build_nightly_launch(&bare(), "robbie", &systemd_env(), None);
        assert!(!l.args.iter().any(|a| a.starts_with("--setenv")));
    }

    #[test]
    fn macos_stays_a_bare_detached_child() {
        let l = build_nightly_launch(
            &bare(),
            "robbie",
            &NightlyHostEnv {
                platform: "darwin".into(),
                systemd_run_path: None,
                systemd_booted: false,
                user_session_runtime_dir: None,
                home: "/Users/matt".into(),
            },
            None,
        );
        assert!(!l.transient);
        assert_eq!(l.command, bare().command);
        assert_eq!(l.args, bare().args);
    }

    #[test]
    fn windows_stays_a_bare_detached_child() {
        let l = build_nightly_launch(
            &bare(),
            "megan",
            &NightlyHostEnv {
                platform: "win32".into(),
                systemd_run_path: None,
                systemd_booted: false,
                user_session_runtime_dir: None,
                home: "C:\\Users\\megan".into(),
            },
            None,
        );
        assert!(!l.transient);
    }

    #[test]
    fn linux_without_systemd_run_falls_back() {
        let mut env = systemd_env();
        env.systemd_run_path = None;
        assert!(!build_nightly_launch(&bare(), "robbie", &env, None).transient);
    }

    #[test]
    fn linux_with_no_user_session_falls_back() {
        let mut env = systemd_env();
        env.user_session_runtime_dir = None;
        assert!(!build_nightly_launch(&bare(), "robbie", &env, None).transient);
        env.user_session_runtime_dir = Some(String::new());
        assert!(!build_nightly_launch(&bare(), "robbie", &env, None).transient);
    }

    #[test]
    fn a_container_with_systemd_run_but_not_systemd_booted_falls_back() {
        let mut env = systemd_env();
        env.systemd_booted = false;
        assert!(!build_nightly_launch(&bare(), "robbie", &env, None).transient);
    }

    #[test]
    fn nightly_unit_name_folds_characters_systemd_rejects() {
        let name = nightly_unit_name("dev/persona name!", ms("2026-08-21T00:00:40Z"), 42);
        assert!(name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '_' | '.' | '-')));
        assert!(name.contains("dev-persona-name-"));
        assert_eq!(
            name,
            "phantombot-nightly-dev-persona-name--20260821T000040-42"
        );
    }

    #[test]
    fn nightly_unit_name_does_not_collide_between_pids_in_one_second() {
        let at = ms("2026-08-21T00:00:40Z");
        assert_ne!(
            nightly_unit_name("robbie", at, 10),
            nightly_unit_name("robbie", at, 11)
        );
    }

    #[test]
    fn nightly_unit_name_fits_inside_systemds_name_limit() {
        let name = nightly_unit_name(&"x".repeat(300), js::now_ms(), 4242);
        assert!(name.chars().count() < 120);
        assert!(name.contains(&format!("phantombot-nightly-{}-", "x".repeat(48))));
    }

    #[test]
    fn an_astral_character_folds_to_two_dashes_like_utf16_replace() {
        // "😀" is two UTF-16 code units; JS replaces each with `-`.
        assert_eq!(safe_unit_part("a😀b", 48), "a--b");
    }

    #[test]
    fn the_safe_part_caps_at_48_utf16_units() {
        assert_eq!(safe_unit_part(&"y".repeat(60), 48), "y".repeat(48));
    }

    #[test]
    fn an_astral_character_straddling_the_cap_keeps_one_dash() {
        // TS replaces first (two dashes), then slices to 48 units: 47 x + one
        // dash, then the name's own `-` separator.
        let persona = format!("{}😀tail", "x".repeat(47));
        let name = nightly_unit_name(&persona, ms("2026-08-21T00:00:40Z"), 42);
        assert_eq!(
            name,
            format!("phantombot-nightly-{}--20260821T000040-42", "x".repeat(47))
        );
    }

    #[test]
    fn a_detached_child_is_reaped_and_not_left_a_zombie() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let script = format!("echo $$ > '{}'; exit 0", pidfile.display());
        SystemSpawner
            .spawn_detached("/bin/sh", &["-c".to_string(), script])
            .expect("spawn detached");
        let mut pid = None;
        for _ in 0..500 {
            if let Ok(s) = std::fs::read_to_string(&pidfile) {
                if let Ok(p) = s.trim().parse::<u32>() {
                    pid = Some(p);
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let pid = pid.expect("child wrote its pid");
        // The reap thread calls wait(), which clears the zombie: its /proc
        // entry disappears. An unreaped child would stay as state Z.
        if std::path::Path::new("/proc").exists() {
            let mut reaped = false;
            for _ in 0..500 {
                if !std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    reaped = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert!(reaped, "detached child {pid} was not reaped");
        }
    }

    #[test]
    fn bare_nightly_command_keeps_the_dev_script_then_switches_to_the_binary() {
        let dev = bare_nightly_command("robbie", Some("/app/src/cli/index.ts"), "/usr/bin/bun");
        assert_eq!(dev.command, "/usr/bin/bun");
        assert_eq!(
            dev.args,
            vec!["/app/src/cli/index.ts", "nightly", "--persona", "robbie"]
        );
        let js_dev = bare_nightly_command("robbie", Some("/app/dist/index.js"), "node");
        assert_eq!(js_dev.args.len(), 4);

        let binary = bare_nightly_command(
            "robbie",
            Some("/usr/local/bin/phantombot"),
            "/usr/local/bin/phantombot",
        );
        assert_eq!(binary.command, "/usr/local/bin/phantombot");
        assert_eq!(binary.args, vec!["nightly", "--persona", "robbie"]);
        let no_entry = bare_nightly_command("robbie", None, "/usr/local/bin/phantombot");
        assert_eq!(no_entry.args, vec!["nightly", "--persona", "robbie"]);
    }

    struct FakeSpawner {
        sync_result: RefCell<Result<i32, String>>,
        detached_result: RefCell<Result<(), String>>,
        calls: RefCell<Vec<String>>,
    }

    impl FakeSpawner {
        fn new(sync_result: Result<i32, String>, detached_result: Result<(), String>) -> Self {
            FakeSpawner {
                sync_result: RefCell::new(sync_result),
                detached_result: RefCell::new(detached_result),
                calls: RefCell::new(Vec::new()),
            }
        }
        fn calls(&self) -> Vec<String> {
            self.calls.borrow().clone()
        }
    }

    impl NightlySpawner for FakeSpawner {
        fn run_sync(&self, command: &str, args: &[String]) -> Result<i32, String> {
            self.calls
                .borrow_mut()
                .push(format!("sync {command} {}", args.join(" ")));
            self.sync_result.borrow().clone()
        }
        fn spawn_detached(&self, command: &str, args: &[String]) -> Result<(), String> {
            self.calls
                .borrow_mut()
                .push(format!("detached {command} {}", args.join(" ")));
            self.detached_result.borrow().clone()
        }
    }

    #[test]
    fn spawn_uses_systemd_run_and_never_a_detached_child_on_success() {
        let spawner = FakeSpawner::new(Ok(0), Ok(()));
        let out = spawn_nightly_sweep_with(
            "robbie",
            NightlyTriggerReason::Rollover,
            &systemd_env(),
            &bare(),
            &spawner,
        );
        assert_eq!(out.via, SpawnedVia::SystemdRun);
        assert_eq!(out.systemd_error, None);
        let calls = spawner.calls();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].starts_with("sync /usr/bin/systemd-run --user --quiet --collect"));
        assert!(calls[0].ends_with("/usr/local/bin/phantombot nightly --persona robbie"));
    }

    #[test]
    fn a_non_zero_systemd_run_status_falls_back_to_a_detached_child() {
        let spawner = FakeSpawner::new(Ok(1), Ok(()));
        let out = spawn_nightly_sweep_with(
            "robbie",
            NightlyTriggerReason::Startup,
            &systemd_env(),
            &bare(),
            &spawner,
        );
        assert_eq!(out.via, SpawnedVia::Detached);
        assert_eq!(
            out.systemd_error.as_deref(),
            Some("systemd-run exited with status 1")
        );
        let calls = spawner.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[1],
            "detached /usr/local/bin/phantombot nightly --persona robbie"
        );
    }

    #[test]
    fn a_systemd_run_spawn_error_falls_back_to_a_detached_child() {
        let spawner = FakeSpawner::new(Err("ENOENT: no such file".into()), Ok(()));
        let out = spawn_nightly_sweep_with(
            "robbie",
            NightlyTriggerReason::Manual,
            &systemd_env(),
            &bare(),
            &spawner,
        );
        assert_eq!(out.via, SpawnedVia::Detached);
        assert_eq!(out.systemd_error.as_deref(), Some("ENOENT: no such file"));
    }

    #[test]
    fn a_non_systemd_host_skips_systemd_run_entirely() {
        let spawner = FakeSpawner::new(Ok(0), Ok(()));
        let env = NightlyHostEnv {
            platform: "darwin".into(),
            systemd_run_path: None,
            systemd_booted: false,
            user_session_runtime_dir: None,
            home: "/Users/matt".into(),
        };
        let out = spawn_nightly_sweep_with(
            "megan",
            NightlyTriggerReason::Startup,
            &env,
            &bare(),
            &spawner,
        );
        assert_eq!(out.via, SpawnedVia::Detached);
        assert_eq!(
            spawner.calls(),
            vec!["detached /usr/local/bin/phantombot nightly --persona robbie".to_string()]
        );
    }

    #[test]
    fn a_failed_detached_spawn_is_reported_as_failed() {
        let spawner = FakeSpawner::new(Ok(0), Err("EPERM".into()));
        let env = NightlyHostEnv {
            platform: "darwin".into(),
            systemd_run_path: None,
            systemd_booted: false,
            user_session_runtime_dir: None,
            home: "/Users/matt".into(),
        };
        let out = spawn_nightly_sweep_with(
            "robbie",
            NightlyTriggerReason::Startup,
            &env,
            &bare(),
            &spawner,
        );
        assert_eq!(out.via, SpawnedVia::Failed);
        assert_eq!(out.systemd_error.as_deref(), Some("EPERM"));
    }

    #[test]
    fn detect_nightly_host_env_reports_the_real_platform() {
        let env = detect_nightly_host_env();
        assert!(matches!(
            env.platform.as_str(),
            "linux" | "darwin" | "win32"
        ));
        assert!(!env.home.is_empty());
    }
}

//! The engine against the real operating system: its sandbox (`sandbox.rs`) and
//! the browser a turn drives (`browser.rs`), on Linux, macOS and Windows.
//!
//! `harness = false`: the engine starts its sandbox launcher and browser worker
//! by running its own executable with a `__` command, and here that executable
//! is this test. So `main` answers those like the shipped program does, and
//! otherwise runs the cases one after another. A name on the command line
//! filters them.

mod browser;
mod sandbox;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use phantomyard_engine::sandbox::mcp_server::{invoke_session, SessionInvokeResponse};
use phantomyard_engine::sandbox::session::{
    create_security_session, SecuritySession, SecuritySessionOptions, SessionHost, TaskCancellation,
};
use phantomyard_engine::sandbox::windows::{
    delete_windows_profile, set_windows_app_container_usable_for_tests, strip_verbatim_prefix,
};
use serde_json::{json, Value};

/// The shipped command line, built for this test.
const NATIVE: &str = env!("CARGO_BIN_EXE_phantomyard-native");
const WIN: bool = cfg!(windows);

type Case = (&'static str, fn());

/// `cases![a, b]`: the functions with their names.
macro_rules! cases {
    ($($name:ident),* $(,)?) => { vec![$((stringify!($name), $name as fn())),*] };
}
pub(crate) use cases;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a.starts_with("__")) {
        std::process::exit(phantomyard_engine::run_cli(&args));
    }
    // Nothing here may reach the real home. Set before any thread starts.
    let home = tempfile::tempdir().unwrap();
    std::env::set_var("HOME", home.path());
    std::env::set_var("PHANTOMBOT_TEST_ISOLATION_ROOT", home.path());
    std::env::set_var("GITHUB_TOKEN", "host-token");
    // Exercise the AppContainer even where NUL is closed to it (Server 2022).
    set_windows_app_container_usable_for_tests(WIN.then_some(true));

    let filters: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
    let mut failed = Vec::new();
    let mut ran = 0;
    for (name, case) in sandbox::cases().into_iter().chain(browser::cases()) {
        if !filters.is_empty() && !filters.iter().any(|f| name.contains(f.as_str())) {
            continue;
        }
        ran += 1;
        let started = Instant::now();
        let ok = std::panic::catch_unwind(case).is_ok();
        let secs = started.elapsed().as_secs_f32();
        println!(
            "test {name} ... {} ({secs:.1}s)",
            if ok { "ok" } else { "FAILED" }
        );
        if !ok {
            failed.push(name);
        }
    }
    println!("live: {ran} run, {} failed", failed.len());
    if !failed.is_empty() {
        eprintln!("failed: {}", failed.join(", "));
        std::process::exit(101);
    }
}

/// A temp folder that also drops its AppContainer profile.
struct Dir(tempfile::TempDir);

impl Dir {
    fn new() -> Self {
        Dir(tempfile::Builder::new()
            .prefix("pb-security-")
            .tempdir()
            .unwrap())
    }
    fn path(&self) -> &Path {
        self.0.path()
    }
    /// The path without links (`realpathSync`).
    fn real(&self) -> String {
        real(self.path())
    }
    fn file(&self, name: &str, body: &str) -> PathBuf {
        let path = self.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, body).unwrap();
        path
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        delete_windows_profile(&self.real());
    }
}

fn real(path: &Path) -> String {
    let full = std::fs::canonicalize(path).unwrap();
    strip_verbatim_prefix(&full.to_string_lossy())
}

/// A host without a vault, tools or browser.
struct NoHost;

impl SessionHost for NoHost {
    fn run_self(&self, _args: &[String]) -> (i32, String) {
        (1, String::new())
    }
}

fn session(dir: &Dir, task: Option<TaskCancellation>) -> SecuritySession {
    session_on(dir, task, Arc::new(NoHost))
}

fn session_on(
    dir: &Dir,
    task: Option<TaskCancellation>,
    host: Arc<dyn SessionHost>,
) -> SecuritySession {
    create_security_session(SecuritySessionOptions {
        persona_dir: dir.path().to_path_buf(),
        policy: json!({ "version": 1, "enabled": true, "grants": [] }),
        signal: None,
        audit: None,
        persona: Some("kai".into()),
        task_cancellation: task,
        conversation: None,
        turn_id: None,
        workspace: None,
        host_paths: None,
        host,
    })
    .unwrap()
}

fn sandboxed(session: &SecuritySession, command: &str) -> (i64, String) {
    let body = json!({ "kind": "sandbox", "command": command });
    let SessionInvokeResponse { text, ok } =
        invoke_session(session.descriptor(), &body, None).unwrap();
    assert!(ok, "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    (
        v["exitCode"].as_i64().unwrap(),
        v["output"].as_str().unwrap().to_string(),
    )
}

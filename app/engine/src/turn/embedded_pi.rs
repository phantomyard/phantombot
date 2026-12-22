//! The pi engine EMBEDDED in the phantombot binary
//! (`src/lib/embeddedPi.ts`).
//!
//! Why embed: phantombot should always have a working brain out of the box. A
//! fresh host with no claude, codex or pi installed still gets a harness; it
//! only needs a provider key. The routing schema phantombot writes
//! (`[harnesses.pi.routing]`) is tied to the pi version we ship and test, so
//! native mode ALWAYS uses this engine, even when the host has its own pi. The
//! host's pi is a separate harness (`pi-host`) configured by its owner.
//!
//! What this module owns (and what the TypeScript owns):
//!   - the self-exec argv prefix (`<phantombot> __pi <pi args>`) and the
//!     `PHANTOMBOT_PI_COMMAND` child-env var a delegate reads;
//!   - the inline extension roster (attribution, security, body guard, pbot
//!     tools, bash description) and the attribution headers;
//!   - pi's asset files under `PI_PACKAGE_DIR` (package.json + the two theme
//!     files): hash, extraction dir, drift check, idempotent extract;
//!   - the model-catalog refresh: the Settings-screen fire-and-forget
//!     (`sync_pi_models`) and the heartbeat's awaited, throttled refresh
//!     (`refresh_pi_models_if_stale`) with their attempt marker.
//!
//! The TypeScript becomes pi's CLI in-process by importing pi's JS module
//! graph (`runEmbeddedPi` / `piDistModule`). Rust has no JS engine, so that
//! one step is a HOST seam: the native harness spawns pi as a child (see
//! `turn::pi`), and the pieces this module owns for that spawn — command,
//! child env, assets, extension roster — are all here.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use crate::js;
use crate::turn::env::with_persona_env;
use crate::turn::native_agent_dir::{native_agent_dir, resolve_native_data_home, ENV_PI_AGENT_DIR};
use crate::turn::pi::ENV_PHANTOMBOT_PI_COMMAND;

/// Hidden argv[2] that turns the phantombot binary into the pi CLI.
pub const EMBEDDED_PI_SUBCOMMAND: &str = "__pi";

/// Native-mode attribution (decided 2026-09-13).
pub const PHANTOMBOT_APP_URL: &str = "https://phantombot.bot";
pub const PHANTOMBOT_APP_TITLE: &str = "Phantomyard's Phantombot";

/// Escape hatch that suppresses the settings-entry catalog refresh, so a
/// rendered Settings screen never spawns a network child in tests/CI.
pub const ENV_PI_MODELS_SYNC_OFF: &str = "PHANTOMBOT_PI_MODELS_SYNC_OFF";

/// How stale a persona's model catalog may get before the heartbeat refreshes
/// it. Matches pi's own interactive-mode refresh interval (4 h).
pub const PI_MODELS_REFRESH_INTERVAL_MS: u64 = 4 * 60 * 60 * 1000;

/// After a FAILED refresh (non-zero exit, killed, timed out, never launched)
/// the next attempt is due this soon instead of a full interval.
pub const PI_MODELS_REFRESH_RETRY_MS: u64 = 60 * 60 * 1000;

/// Upper bound the heartbeat waits for one refresh before killing it.
pub const PI_MODELS_REFRESH_TIMEOUT_MS: u64 = 120_000;

/// Attempt marker in the agent dir. Its mtime records when the next refresh
/// becomes due, minus one interval: set to "now" when an attempt starts (so a
/// concurrent heartbeat doesn't stack a second child) and pulled back on
/// failure so the retry comes after [`PI_MODELS_REFRESH_RETRY_MS`].
pub const PI_MODELS_REFRESH_MARKER: &str = ".phantombot-models-refresh";

/// The inline extensions the embedded pi runs with, in registration order.
/// Kept as a function so tests pin the roster (`embeddedPiExtensionFactories`
/// returns the live factories in the TypeScript; Rust has no factory to hand
/// to pi, so the host maps these names to the extension sources).
pub const EMBEDDED_PI_EXTENSION_FACTORIES: [&str; 5] = [
    // Attribution: stamp phantombot's own headers on every provider call.
    "attribution",
    // The sandbox/security extension.
    "security",
    // Always on, every turn (#718): refuses a `gh` call that would publish a
    // literal `@/path` body. See lib/bodyPathGuard.ts.
    "body-guard",
    // #820: the typed pbot_* tools + registered MCP servers, in-process.
    // Inert unless the harness set PHANTOMBOT_PBOT_TOOLS=1 for this spawn.
    "pbot-tools",
    // pi's bash with an optional `description` field, so the activity bubble
    // shows the model's own step line on pi/native too. Off when sandboxed.
    "bash-description",
];

/// The inline extensions the embedded pi runs with.
pub fn embedded_pi_extension_factories() -> Vec<&'static str> {
    EMBEDDED_PI_EXTENSION_FACTORIES.to_vec()
}

/// Headers OpenRouter (and other OpenAI-compatible aggregators) read for app
/// attribution. `X-OpenRouter-Title` is OpenRouter's current name for the
/// title header; `X-Title` is the older one it still honours.
pub fn attribution_headers() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("HTTP-Referer".to_string(), PHANTOMBOT_APP_URL.to_string()),
        (
            "X-OpenRouter-Title".to_string(),
            PHANTOMBOT_APP_TITLE.to_string(),
        ),
        ("X-Title".to_string(), PHANTOMBOT_APP_TITLE.to_string()),
    ])
}

/// Are we running as a single-file bundled binary? Same test pi itself uses:
/// compiled module URLs live under `$bunfs` (POSIX) or `~BUN` (Windows).
pub fn is_compiled_binary(module_url: &str) -> bool {
    module_url.contains("$bunfs") || module_url.contains("~BUN") || module_url.contains("%7EBUN")
}

/// The argv prefix that starts the embedded pi. Compiled: the binary itself.
/// From source: the runtime re-running this checkout's entry point (so the
/// dev loop and the tests exercise the same self-exec path).
///
/// `entry` is the checkout entry (`src/index.ts`) and is ignored when
/// `compiled`.
pub fn embedded_pi_command(exec_path: &str, compiled: bool, entry: &str) -> Vec<String> {
    if compiled {
        return vec![exec_path.to_string(), EMBEDDED_PI_SUBCOMMAND.to_string()];
    }
    vec![
        exec_path.to_string(),
        entry.to_string(),
        EMBEDDED_PI_SUBCOMMAND.to_string(),
    ]
}

/// The argv prefix that re-enters THIS phantombot (no subcommand): the binary
/// itself when compiled, `<runtime> <entry>` from source.
pub fn phantombot_self_command(exec_path: &str, compiled: bool, entry: &str) -> Vec<String> {
    let mut cmd = embedded_pi_command(exec_path, compiled, entry);
    cmd.pop();
    cmd
}

/// The files a compiled pi needs under `PI_PACKAGE_DIR`, relative path →
/// content. The TypeScript reads them from pi's package (bundled `require`
/// literals when compiled, pi's real package root from source) and serialises
/// them the same way on both paths (`JSON.stringify(x, null, 2) + "\n"`), so
/// the content — and the hash in the extraction dir name — is identical
/// wherever it was read from. The Rust build hands over the same three
/// serialised contents.
pub type EmbeddedPiAssetFiles = BTreeMap<String, String>;

/// Short content hash of the asset set — part of the extraction dir name.
pub fn embedded_pi_assets_hash(files: &EmbeddedPiAssetFiles) -> String {
    let mut entries: Vec<(&String, &String)> = files.iter().collect();
    entries.sort_by_key(|(a, _)| *a);
    let mut h = Sha256::new();
    for (rel, content) in entries {
        h.update(rel.as_bytes());
        h.update(b"\0");
        h.update(content.as_bytes());
        h.update(b"\0");
    }
    let digest = h.finalize();
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    hex[..12].to_string()
}

/// Where this binary's pi assets live. Version + hash in the name means an
/// upgrade extracts next to (never over) the files a still-running older
/// daemon's children are reading.
pub fn embedded_pi_package_dir(data_home: &Path, version: &str, assets_hash: &str) -> PathBuf {
    data_home
        .join("phantombot")
        .join("embedded-pi")
        .join(format!("{version}-{assets_hash}"))
}

/// What [`embedded_pi_assets_status`] found on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddedPiAssetsStatus {
    pub dir: PathBuf,
    /// Relative paths that are absent or differ from the embedded content.
    pub drifted: Vec<String>,
}

/// Non-writing check (doctor).
pub fn embedded_pi_assets_status(
    dir: &Path,
    files: &EmbeddedPiAssetFiles,
) -> EmbeddedPiAssetsStatus {
    let mut drifted = Vec::new();
    for (rel, content) in files {
        let full = dir.join(rel);
        let current = fs::read_to_string(&full).ok();
        if current.as_deref() != Some(content.as_str()) {
            drifted.push(rel.clone());
        }
    }
    EmbeddedPiAssetsStatus {
        dir: dir.to_path_buf(),
        drifted,
    }
}

/// What [`ensure_embedded_pi_assets`] wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnsureEmbeddedPiAssets {
    pub dir: PathBuf,
    /// Relative paths it wrote.
    pub wrote: Vec<String>,
}

/// Extract (or repair) the assets. Idempotent: only missing/different files are
/// written, each via temp file + rename so a concurrent reader never sees a
/// half-written theme. Synchronous so the `__pi` entry can call it before pi's
/// module graph loads.
pub fn ensure_embedded_pi_assets(
    dir: &Path,
    files: &EmbeddedPiAssetFiles,
) -> io::Result<EnsureEmbeddedPiAssets> {
    let drifted = embedded_pi_assets_status(dir, files).drifted;
    for rel in &drifted {
        let full = dir.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = PathBuf::from(format!("{}.{}.tmp", full.display(), std::process::id()));
        fs::write(&tmp, files.get(rel).map(String::as_str).unwrap_or(""))?;
        fs::rename(&tmp, &full)?;
    }
    Ok(EnsureEmbeddedPiAssets {
        dir: dir.to_path_buf(),
        wrote: drifted,
    })
}

/// The module-level facts the TypeScript reads from its own build: this
/// binary's argv prefix, the embedded pi version and pi's asset files.
#[derive(Debug, Clone)]
pub struct EmbeddedPiRuntime {
    /// `process.execPath` — this phantombot binary.
    pub exec_path: String,
    /// The checkout entry (`src/index.ts`) when running from source.
    pub entry: String,
    /// True when this is the bundled single-file binary.
    pub compiled: bool,
    /// The pi version compiled into this binary (pinned exactly).
    pub version: String,
    /// pi's asset files (`package.json`, `theme/dark.json`, `theme/light.json`).
    pub assets: EmbeddedPiAssetFiles,
}

impl EmbeddedPiRuntime {
    /// The argv prefix that starts the embedded pi.
    pub fn command(&self) -> Vec<String> {
        embedded_pi_command(&self.exec_path, self.compiled, &self.entry)
    }

    /// The argv prefix that re-enters this phantombot (no subcommand).
    pub fn self_command(&self) -> Vec<String> {
        phantombot_self_command(&self.exec_path, self.compiled, &self.entry)
    }

    /// Where this binary's pi assets live.
    pub fn package_dir(&self, data_home: &Path) -> PathBuf {
        embedded_pi_package_dir(
            data_home,
            &self.version,
            &embedded_pi_assets_hash(&self.assets),
        )
    }

    /// Child env for a native pi spawn: the package dir (compiled only) and
    /// the self-exec command for delegates. `data_home` is injected so this
    /// module never imports the config loader (the `__pi` fast path must stay
    /// light).
    pub fn child_env(&self, data_home: &Path) -> io::Result<BTreeMap<String, String>> {
        let mut env = BTreeMap::new();
        env.insert(
            ENV_PHANTOMBOT_PI_COMMAND.to_string(),
            serde_json::to_string(&self.command()).unwrap_or_else(|_| "[]".into()),
        );
        if self.compiled {
            let dir = self.package_dir(data_home);
            let ensured = ensure_embedded_pi_assets(&dir, &self.assets)?;
            env.insert(
                "PI_PACKAGE_DIR".to_string(),
                ensured.dir.to_string_lossy().into_owned(),
            );
        }
        Ok(env)
    }
}

/// Personas whose catalog refresh has been started in THIS process, keyed
/// `<resolved dataHome>\0persona`. Settings is mount/unmount, not a modal:
/// without this the operator paging in and out of the screen stacks concurrent
/// network children for the same persona.
///
/// PERMANENT for the lifetime of the process — one spawn per persona per
/// process, full stop. A refresh that RUNS and fails (non-zero exit, hung
/// registry, dropped network) is NOT retried until the process restarts: do
/// not expire the mark on a timer, and do not clear it from an exit listener.
/// The only clear is a LAUNCH failure (the child never started), handled in
/// [`sync_pi_models`].
fn pi_models_sync_in_flight() -> &'static Mutex<HashSet<String>> {
    static LATCH: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    LATCH.get_or_init(|| Mutex::new(HashSet::new()))
}

/// `on(v)`: a non-empty value that is not `0|false|no|off` (case-insensitive).
fn env_on(v: Option<&String>) -> bool {
    let Some(v) = v else { return false };
    if v.is_empty() {
        return false;
    }
    let t = js::trim(v).to_ascii_lowercase();
    !matches!(t.as_str(), "0" | "false" | "no" | "off")
}

/// The only part of a spawned refresh child these helpers touch.
pub trait RefreshChild {
    /// Wait for the child to exit, killing it after `timeout_ms`. Returns true
    /// when it exited 0 inside the budget; false on a non-zero exit, a kill, a
    /// launch failure or a timeout.
    fn wait(&mut self, timeout_ms: u64) -> bool;
}

/// Spawns `__pi update --models`. Injectable so tests drive the throttle and
/// the latch without a real child.
pub trait ModelsRefreshSpawner {
    /// Spawn `<cmd[0]> <cmd[1..]> update --models` with `env`. `detached` is
    /// the Settings-screen mode (fire and forget from a long-lived TUI); the
    /// heartbeat passes `false` and AWAITS the child instead: it runs as a
    /// systemd oneshot with the default KillMode=control-group, so a detached
    /// child left behind is killed the moment the heartbeat exits.
    ///
    /// Returns Err when the child could not be STARTED (ENOENT/EACCES) — the
    /// launch failure that clears the in-flight latch.
    fn spawn(
        &mut self,
        cmd: &[String],
        env: &BTreeMap<String, String>,
        detached: bool,
    ) -> Result<Box<dyn RefreshChild>, String>;
}

/// The real spawner: `std::process::Command` with stdio ignored and a hidden
/// console window on Windows.
///
/// A `detached` child is started in its OWN session (`setsid` on unix, a new
/// process group on Windows — Node's `spawn(..., { detached: true })`), so a
/// Ctrl-C or group signal aimed at the TUI does not reach it. Node reaps the
/// detached child through SIGCHLD; Rust has no child reaper, so the `Child` is
/// handed to a thread that `wait()`s on it — dropping it would leave a zombie
/// for the lifetime of the process.
pub struct ProcessModelsRefreshSpawner;

struct ProcessRefreshChild(std::process::Child);

/// Handle for a detached child: the reaper thread owns the `Child` and sends
/// its success once it exits.
struct ReapedRefreshChild {
    exit: Option<std::sync::mpsc::Receiver<bool>>,
}

impl RefreshChild for ReapedRefreshChild {
    fn wait(&mut self, timeout_ms: u64) -> bool {
        match self.exit.take() {
            Some(rx) => rx
                .recv_timeout(Duration::from_millis(timeout_ms))
                .unwrap_or(false),
            None => false,
        }
    }
}

impl RefreshChild for ProcessRefreshChild {
    fn wait(&mut self, timeout_ms: u64) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            match self.0.try_wait() {
                Ok(Some(status)) => return status.success(),
                Ok(None) => {
                    if std::time::Instant::now() >= deadline {
                        let _ = self.0.kill();
                        let _ = self.0.wait();
                        return false;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => return false,
            }
        }
    }
}

impl ModelsRefreshSpawner for ProcessModelsRefreshSpawner {
    fn spawn(
        &mut self,
        cmd: &[String],
        env: &BTreeMap<String, String>,
        detached: bool,
    ) -> Result<Box<dyn RefreshChild>, String> {
        let Some(first) = cmd.first() else {
            return Err("empty command".into());
        };
        let mut c = Command::new(first);
        c.args(&cmd[1..]);
        c.args(["update", "--models"]);
        c.env_clear();
        for (k, v) in env {
            c.env(k, v);
        }
        c.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(unix)]
        if detached {
            use std::os::unix::process::CommandExt;
            // SAFETY: setsid is async-signal-safe and touches no Rust state.
            unsafe {
                c.pre_exec(|| {
                    if libc::setsid() == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            let flags = if detached {
                CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP
            } else {
                CREATE_NO_WINDOW
            };
            c.creation_flags(flags);
        }
        let mut child = c.spawn().map_err(|e| e.to_string())?;
        if detached {
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let ok = child.wait().map(|status| status.success()).unwrap_or(false);
                let _ = tx.send(ok);
            });
            return Ok(Box::new(ReapedRefreshChild { exit: Some(rx) }));
        }
        Ok(Box::new(ProcessRefreshChild(child)))
    }
}

/// Spawn `__pi update --models` scoped to `agentDir`.
///
/// Start from the ambient env (PATH/HOME must survive) and ADD the scope —
/// through the shared helper, not a raw copy, so the child resolves the same
/// roots as its parent (see [`sync_pi_models`]).
fn spawn_models_refresh(
    rt: &EmbeddedPiRuntime,
    agent_dir: &Path,
    data_home: &Path,
    env: &BTreeMap<String, String>,
    persona: Option<&str>,
    spawner: &mut dyn ModelsRefreshSpawner,
    detached: bool,
) -> Result<Box<dyn RefreshChild>, String> {
    // The same base env a native turn gets (embeddedPiChildEnv), under the
    // ambient env. PI_PACKAGE_DIR is load-bearing here: a compiled pi reads its
    // package.json at MODULE LOAD, before runEmbeddedPi could set the dir, so
    // without it the child reports VERSION 0.0.0 — and pi.dev answers 404 "no
    // compatible model catalog" to 0.0.0, which pi treats as "nothing newer".
    // The refresh then only re-filters the bundled catalog and a new OpenRouter
    // model never appears (PR #840).
    let mut child_env = rt.child_env(data_home).map_err(|e| e.to_string())?;
    for (k, v) in env {
        child_env.insert(k.clone(), v.clone());
    }
    let mut scoped = with_persona_env(&child_env, persona, None, None, None, false);
    scoped.insert(
        ENV_PI_AGENT_DIR.to_string(),
        agent_dir.to_string_lossy().into_owned(),
    );
    let cmd = rt.command();
    spawner.spawn(&cmd, &scoped, detached)
}

/// Best-effort `__pi update --models` for the persona whose Settings screen is
/// open, so a model the engine learned about since launch is visible without
/// restarting phantombot. Not run at startup: the background refresh is the
/// heartbeat's throttled [`refresh_pi_models_if_stale`], which is what keeps a
/// headless daemon (no one ever opens Settings) off the frozen built-in
/// catalog.
///
/// Scoped to that persona's OWN agent dir — pi keeps the catalog per agent dir
/// and phantombot keeps one per persona, so an unscoped child would refresh
/// whatever persona the ambient environment happens to name.
///
/// Never fatal: a launch failure or a failed write is swallowed. Fires for the
/// NEXT read, not this one: the spawn is detached and nothing waits on it, so
/// a model list already being fetched by the screen this visit opened can
/// still be the pre-refresh catalog.
///
/// Returns true when a refresh was spawned.
pub fn sync_pi_models(
    rt: &EmbeddedPiRuntime,
    persona: Option<&str>,
    data_home: Option<&Path>,
    env: &BTreeMap<String, String>,
    spawner: &mut dyn ModelsRefreshSpawner,
) -> bool {
    // Opted out by the caller/test, or pi is told to stay offline: a refresh
    // could only queue a request destined to fail.
    if env_on(env.get(ENV_PI_MODELS_SYNC_OFF)) || env_on(env.get("PI_OFFLINE")) {
        return false;
    }
    let data_home = resolve_native_data_home(data_home);
    let key = format!("{}\0{}", data_home.display(), persona.unwrap_or(""));
    if pi_models_sync_in_flight()
        .lock()
        .map(|s| s.contains(&key))
        .unwrap_or(false)
    {
        return false;
    }

    let agent_dir = native_agent_dir(&data_home, persona);
    // Creating this dir is what makes a persona's first turn SKIP the legacy
    // absorb (absorbFileInto ignores existing targets), so on an upgraded host
    // a refresh-before-first-turn would silently strand the legacy catalog.
    // Let that persona's first real turn run ensureNativeAgentDir in its
    // intended order; a later Settings visit refreshes.
    if persona.is_some() && !agent_dir.exists() && native_agent_dir(&data_home, None).exists() {
        return false;
    }
    if let Err(_e) = create_dir_0700(&agent_dir) {
        return false;
    }
    match spawn_models_refresh(rt, &agent_dir, &data_home, env, persona, spawner, true) {
        Ok(_child) => {
            // The detached child is not awaited here; the spawner reaps it. A
            // launch failure is the Err arm above, so the mark is only ever
            // set for a child that started — the ONE clear the latch allows.
            if let Ok(mut latch) = pi_models_sync_in_flight().lock() {
                latch.insert(key);
            }
            true
        }
        Err(_) => false,
    }
}

fn create_dir_0700(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// What one [`refresh_pi_models_if_stale`] call did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PiModelsRefreshOutcome {
    Skipped,
    Refreshed,
    Failed,
}

fn mtime_ms(path: &Path) -> u64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn set_mtime_ms(path: &Path, ms: u64) -> io::Result<()> {
    let t = UNIX_EPOCH + Duration::from_millis(ms);
    let f = fs::OpenOptions::new().write(true).open(path)?;
    f.set_times(fs::FileTimes::new().set_modified(t))
}

/// Options for [`refresh_pi_models_if_stale`].
#[derive(Debug, Clone, Default)]
pub struct RefreshPiModelsOpts {
    pub persona: Option<String>,
    pub data_home: Option<PathBuf>,
    /// Injected clock (ms since the epoch).
    pub now: Option<u64>,
    pub interval_ms: Option<u64>,
    pub retry_ms: Option<u64>,
    pub timeout_ms: Option<u64>,
}

/// Heartbeat-driven catalog refresh (the headless counterpart of
/// [`sync_pi_models`]).
///
/// Why it exists: phantombot runs pi as `--print --mode json --offline`, and pi
/// only refreshes its catalog in interactive/RPC mode or on an explicit
/// `update --models`. Without this, a daemon-only host (nobody ever opens the
/// TUI Settings screen) never writes `models-store.json`, so pi resolves models
/// from the catalog BUNDLED into this binary — a model OpenRouter added after
/// the release is invisible until the next phantombot update. `--offline` does
/// not stop pi READING a stored catalog, so one successful refresh is enough.
///
/// Lifetime: the child is AWAITED, bounded by `timeoutMs` (killed on expiry).
/// Not detached — the heartbeat is a systemd oneshot (KillMode=control-group),
/// so a child outliving it is killed mid-download (PR #840 review).
///
/// Throttle: the heartbeat fires every 30 min, but a refresh starts only when
/// the attempt marker is older than `intervalMs` (before the first attempt,
/// when there is no marker yet, `models-store.json`'s mtime stands in). The
/// store never overrides an existing marker: a partially successful refresh
/// still writes it. The marker is set to now BEFORE the spawn; on success it
/// stays (next refresh one interval out), on any failure it is pulled back so
/// the retry is due after `retryMs` — an unreachable registry costs one
/// bounded attempt per `retryMs`, never one per heartbeat and never a silent
/// 4 h gap. `update --models` itself is unthrottled (it always forces a
/// download).
///
/// Skips, never creates: a persona with no agent dir has never run pi, and
/// creating it would make its first turn skip the legacy absorb (see
/// [`sync_pi_models`]). Opt-outs are the same as [`sync_pi_models`]:
/// `PHANTOMBOT_PI_MODELS_SYNC_OFF` and `PI_OFFLINE`. Never fails loudly.
pub fn refresh_pi_models_if_stale(
    rt: &EmbeddedPiRuntime,
    opts: &RefreshPiModelsOpts,
    env: &BTreeMap<String, String>,
    spawner: &mut dyn ModelsRefreshSpawner,
) -> PiModelsRefreshOutcome {
    if env_on(env.get(ENV_PI_MODELS_SYNC_OFF)) || env_on(env.get("PI_OFFLINE")) {
        return PiModelsRefreshOutcome::Skipped;
    }
    let persona = opts.persona.as_deref().filter(|p| !p.is_empty());
    let data_home = resolve_native_data_home(opts.data_home.as_deref());
    let agent_dir = native_agent_dir(&data_home, persona);
    if !agent_dir.exists() {
        return PiModelsRefreshOutcome::Skipped;
    }
    let now = opts.now.unwrap_or_else(|| js::now_ms() as u64);
    let interval = opts.interval_ms.unwrap_or(PI_MODELS_REFRESH_INTERVAL_MS);
    let marker = agent_dir.join(PI_MODELS_REFRESH_MARKER);
    // The marker, once it exists, is the ONLY clock. pi persists each provider
    // that succeeds even when another fails (pi-ai publishProviderModels), so a
    // failed attempt can still bump models-store.json; gating on max(store,
    // marker) would let that partial write override the backdated retry
    // marker and push the failed provider's retry out a full interval (PR #840
    // review). The store's mtime only counts before the first attempt here
    // (e.g. a store a TUI Settings sync wrote).
    let last = if marker.exists() {
        mtime_ms(&marker)
    } else {
        mtime_ms(&agent_dir.join("models-store.json"))
    };
    if now.saturating_sub(last) < interval {
        return PiModelsRefreshOutcome::Skipped;
    }
    // Touch the marker FIRST: if this write fails, don't spawn, or every
    // heartbeat would start another child.
    if !marker.exists() && create_marker(&marker).is_err() {
        return PiModelsRefreshOutcome::Skipped;
    }
    if set_mtime_ms(&marker, now).is_err() {
        return PiModelsRefreshOutcome::Skipped;
    }
    let mut child =
        match spawn_models_refresh(rt, &agent_dir, &data_home, env, persona, spawner, false) {
            Ok(c) => c,
            Err(_) => {
                // Nothing ran: back the marker off like any other failure.
                backdate_marker(&marker, now, interval, opts.retry_ms);
                return PiModelsRefreshOutcome::Failed;
            }
        };
    let timeout_ms = opts.timeout_ms.unwrap_or(PI_MODELS_REFRESH_TIMEOUT_MS);
    if child.wait(timeout_ms) {
        return PiModelsRefreshOutcome::Refreshed;
    }
    // Failed: make the next attempt due after retryMs, not a full interval.
    backdate_marker(&marker, now, interval, opts.retry_ms);
    PiModelsRefreshOutcome::Failed
}

fn create_marker(marker: &Path) -> io::Result<()> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(marker).map(|_| ())
}

fn backdate_marker(marker: &Path, now: u64, interval: u64, retry_ms: Option<u64>) {
    let retry = retry_ms.unwrap_or(PI_MODELS_REFRESH_RETRY_MS);
    let due = now.saturating_sub(interval).saturating_add(retry);
    let _ = set_mtime_ms(marker, due);
}

/// Re-run `__pi <args>` as a child with `PI_PACKAGE_DIR` set before pi's
/// module graph loads, and return its exit code (128+signal if it was killed).
/// stdio is inherited, so pi's TUI owns the terminal exactly as before. The
/// parent ignores SIGINT (the TTY delivers it to the child too, which decides
/// what Ctrl-C means) and forwards SIGTERM/SIGHUP.
pub fn reexec_embedded_pi(rt: &EmbeddedPiRuntime, args: &[String], package_dir: &Path) -> i32 {
    let cmd = rt.command();
    let Some((program, pre)) = cmd.split_first() else {
        return 1;
    };
    let mut c = Command::new(program);
    c.args(pre);
    c.args(args);
    c.env("PI_PACKAGE_DIR", package_dir);
    let child = match c.spawn() {
        Ok(child) => child,
        Err(e) => {
            eprintln!("phantombot __pi: re-exec failed: {e}");
            return 1;
        }
    };
    #[cfg(unix)]
    let _signals = UnixSignals::install(child.id() as i32);
    let mut child = child;
    match child.wait() {
        Ok(status) => exit_code_from_status(status),
        Err(_) => 1,
    }
}

#[cfg(unix)]
fn exit_code_from_status(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    if let Some(code) = status.code() {
        return code;
    }
    match status.signal() {
        Some(sig) => 128 + sig,
        None => 1,
    }
}

#[cfg(not(unix))]
fn exit_code_from_status(status: std::process::ExitStatus) -> i32 {
    status.code().unwrap_or(1)
}

/// SIGINT ignored, SIGTERM/SIGHUP forwarded to the child, restored on drop.
#[cfg(unix)]
struct UnixSignals {
    prev_int: libc::sighandler_t,
    prev_term: libc::sighandler_t,
    prev_hup: libc::sighandler_t,
}

#[cfg(unix)]
mod sig {
    use std::sync::atomic::{AtomicI32, Ordering};

    static CHILD_PID: AtomicI32 = AtomicI32::new(0);

    pub fn set_child_pid(pid: i32) {
        CHILD_PID.store(pid, Ordering::SeqCst);
    }

    pub extern "C" fn forward(sig: libc::c_int) {
        let pid = CHILD_PID.load(Ordering::SeqCst);
        if pid > 0 {
            unsafe {
                libc::kill(pid, sig);
            }
        }
    }
}

#[cfg(unix)]
impl UnixSignals {
    fn install(pid: i32) -> Self {
        sig::set_child_pid(pid);
        unsafe {
            let prev_int = libc::signal(libc::SIGINT, libc::SIG_IGN);
            let prev_term = libc::signal(
                libc::SIGTERM,
                sig::forward as *const () as libc::sighandler_t,
            );
            let prev_hup = libc::signal(
                libc::SIGHUP,
                sig::forward as *const () as libc::sighandler_t,
            );
            UnixSignals {
                prev_int,
                prev_term,
                prev_hup,
            }
        }
    }
}

#[cfg(unix)]
impl Drop for UnixSignals {
    fn drop(&mut self) {
        sig::set_child_pid(0);
        unsafe {
            libc::signal(libc::SIGINT, self.prev_int);
            libc::signal(libc::SIGTERM, self.prev_term);
            libc::signal(libc::SIGHUP, self.prev_hup);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn assets() -> EmbeddedPiAssetFiles {
        BTreeMap::from([
            (
                "package.json".to_string(),
                "{\n  \"name\": \"pi\"\n}\n".to_string(),
            ),
            (
                "theme/dark.json".to_string(),
                "{\n  \"bg\": 1\n}\n".to_string(),
            ),
            (
                "theme/light.json".to_string(),
                "{\n  \"bg\": 2\n}\n".to_string(),
            ),
        ])
    }

    fn runtime(compiled: bool) -> EmbeddedPiRuntime {
        EmbeddedPiRuntime {
            exec_path: "/opt/phantombot/bin/phantombot".to_string(),
            entry: "/src/index.ts".to_string(),
            compiled,
            version: "0.85.1".to_string(),
            assets: assets(),
        }
    }

    struct FakeChild {
        ok: bool,
        waited: Option<u64>,
    }

    impl RefreshChild for FakeChild {
        fn wait(&mut self, timeout_ms: u64) -> bool {
            self.waited = Some(timeout_ms);
            self.ok
        }
    }

    #[derive(Default)]
    struct FakeSpawner {
        calls: Vec<(Vec<String>, BTreeMap<String, String>, bool)>,
        fail: bool,
        child_ok: bool,
    }

    impl ModelsRefreshSpawner for FakeSpawner {
        fn spawn(
            &mut self,
            cmd: &[String],
            env: &BTreeMap<String, String>,
            detached: bool,
        ) -> Result<Box<dyn RefreshChild>, String> {
            self.calls.push((cmd.to_vec(), env.clone(), detached));
            if self.fail {
                return Err("spawn failed".into());
            }
            Ok(Box::new(FakeChild {
                ok: self.child_ok,
                waited: None,
            }))
        }
    }

    fn unique_persona(tag: &str) -> String {
        format!("test-{tag}-{}", std::process::id())
    }

    #[test]
    fn attribution_headers_match_the_three_provider_headers() {
        let h = attribution_headers();
        assert_eq!(h.len(), 3);
        assert_eq!(
            h.get("HTTP-Referer").map(String::as_str),
            Some(PHANTOMBOT_APP_URL)
        );
        assert_eq!(
            h.get("X-OpenRouter-Title").map(String::as_str),
            Some(PHANTOMBOT_APP_TITLE)
        );
        assert_eq!(
            h.get("X-Title").map(String::as_str),
            Some(PHANTOMBOT_APP_TITLE)
        );
    }

    #[test]
    fn is_compiled_binary_detects_bundled_module_urls() {
        assert!(is_compiled_binary("/$bunfs/root/phantombot"));
        assert!(is_compiled_binary("file:///C:/~BUN/root/entry.js"));
        assert!(is_compiled_binary("file:///C:/%7EBUN/root/entry.js"));
        assert!(!is_compiled_binary(
            "file:///home/x/Projects/phantombot/src/index.ts"
        ));
    }

    #[test]
    fn embedded_pi_command_is_the_binary_then_the_hidden_subcommand() {
        assert_eq!(
            embedded_pi_command("/bin/phantombot", true, "/ignored"),
            vec!["/bin/phantombot".to_string(), "__pi".to_string()]
        );
        assert_eq!(
            embedded_pi_command("/bin/bun", false, "/src/index.ts"),
            vec![
                "/bin/bun".to_string(),
                "/src/index.ts".to_string(),
                "__pi".to_string()
            ]
        );
    }

    #[test]
    fn phantombot_self_command_drops_the_pi_subcommand() {
        assert_eq!(
            phantombot_self_command("/bin/phantombot", true, "/ignored"),
            vec!["/bin/phantombot".to_string()]
        );
        assert_eq!(
            phantombot_self_command("/bin/bun", false, "/src/index.ts"),
            vec!["/bin/bun".to_string(), "/src/index.ts".to_string()]
        );
    }

    #[test]
    fn embedded_pi_extension_factories_keep_their_registration_order() {
        assert_eq!(
            embedded_pi_extension_factories(),
            vec![
                "attribution",
                "security",
                "body-guard",
                "pbot-tools",
                "bash-description"
            ]
        );
    }

    #[test]
    fn assets_hash_is_twelve_hex_chars_and_order_independent() {
        let h = embedded_pi_assets_hash(&assets());
        assert_eq!(h.len(), 12);
        assert!(h.chars().all(|c| c.is_ascii_hexdigit()));

        let reversed: EmbeddedPiAssetFiles = assets().into_iter().rev().collect();
        assert_eq!(embedded_pi_assets_hash(&reversed), h);

        let mut changed = assets();
        changed.insert("theme/dark.json".into(), "{\n  \"bg\": 3\n}\n".into());
        assert_ne!(embedded_pi_assets_hash(&changed), h);
    }

    #[test]
    fn package_dir_is_versioned_and_hashed_under_the_data_home() {
        let home = Path::new("/data");
        let dir = embedded_pi_package_dir(home, "0.85.1", "abcdef012345");
        assert_eq!(
            dir,
            PathBuf::from("/data/phantombot/embedded-pi/0.85.1-abcdef012345")
        );
        let rt = runtime(true);
        assert_eq!(rt.package_dir(home), {
            let hash = embedded_pi_assets_hash(&assets());
            embedded_pi_package_dir(home, "0.85.1", &hash)
        });
    }

    #[test]
    fn assets_status_lists_missing_and_differing_files() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("pkg");
        let files = assets();

        let status = embedded_pi_assets_status(&dir, &files);
        assert_eq!(status.drifted.len(), 3);
        assert_eq!(status.dir, dir);

        fs::create_dir_all(dir.join("theme")).unwrap();
        fs::write(dir.join("package.json"), &files["package.json"]).unwrap();
        fs::write(dir.join("theme/dark.json"), "stale").unwrap();
        let status = embedded_pi_assets_status(&dir, &files);
        assert_eq!(status.drifted, vec!["theme/dark.json", "theme/light.json"]);
    }

    #[test]
    fn ensure_extracts_only_drifted_files_and_is_idempotent() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("pkg");
        let files = assets();

        let first = ensure_embedded_pi_assets(&dir, &files).unwrap();
        assert_eq!(first.wrote.len(), 3);
        for (rel, content) in &files {
            assert_eq!(&fs::read_to_string(dir.join(rel)).unwrap(), content);
        }

        let second = ensure_embedded_pi_assets(&dir, &files).unwrap();
        assert!(second.wrote.is_empty());

        fs::write(dir.join("theme/light.json"), "corrupt").unwrap();
        let repair = ensure_embedded_pi_assets(&dir, &files).unwrap();
        assert_eq!(repair.wrote, vec!["theme/light.json"]);
        assert_eq!(
            fs::read_to_string(dir.join("theme/light.json")).unwrap(),
            files["theme/light.json"]
        );
        // No temp files left behind.
        let leftovers: Vec<_> = fs::read_dir(dir.join("theme"))
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "leftovers: {leftovers:?}");
    }

    #[test]
    fn child_env_carries_the_self_exec_command_and_package_dir_only_when_compiled() {
        let tmp = TempDir::new().unwrap();
        let rt = runtime(false);
        let env = rt.child_env(tmp.path()).unwrap();
        assert_eq!(env.len(), 1);
        assert_eq!(
            env[ENV_PHANTOMBOT_PI_COMMAND],
            "[\"/opt/phantombot/bin/phantombot\",\"/src/index.ts\",\"__pi\"]"
        );

        let rt = runtime(true);
        let env = rt.child_env(tmp.path()).unwrap();
        assert_eq!(
            env[ENV_PHANTOMBOT_PI_COMMAND],
            "[\"/opt/phantombot/bin/phantombot\",\"__pi\"]"
        );
        let dir = PathBuf::from(&env["PI_PACKAGE_DIR"]);
        assert_eq!(dir, rt.package_dir(tmp.path()));
        assert_eq!(
            fs::read_to_string(dir.join("theme/dark.json")).unwrap(),
            rt.assets["theme/dark.json"]
        );
    }

    #[test]
    fn sync_pi_models_honours_the_off_switches() {
        let tmp = TempDir::new().unwrap();
        let rt = runtime(true);
        for var in [ENV_PI_MODELS_SYNC_OFF, "PI_OFFLINE"] {
            for val in ["1", "true", "yes", "on"] {
                let mut spawner = FakeSpawner {
                    child_ok: true,
                    ..Default::default()
                };
                let env = BTreeMap::from([(var.to_string(), val.to_string())]);
                let persona = unique_persona(&format!("off-{var}-{val}"));
                assert!(
                    !sync_pi_models(&rt, Some(&persona), Some(tmp.path()), &env, &mut spawner),
                    "{var}={val} must opt out"
                );
                assert!(spawner.calls.is_empty());
            }
            for val in ["0", "false", "no", "off", " FALSE "] {
                let mut spawner = FakeSpawner {
                    child_ok: true,
                    ..Default::default()
                };
                let env = BTreeMap::from([(var.to_string(), val.to_string())]);
                let persona = unique_persona(&format!("on-{var}-{val}"));
                assert!(
                    sync_pi_models(&rt, Some(&persona), Some(tmp.path()), &env, &mut spawner),
                    "{var}={val:?} is not an opt-out"
                );
                assert_eq!(spawner.calls.len(), 1);
            }
        }
    }

    #[test]
    fn sync_pi_models_skips_a_persona_with_no_agent_dir_when_the_legacy_dir_exists() {
        let tmp = TempDir::new().unwrap();
        let rt = runtime(true);
        fs::create_dir_all(native_agent_dir(tmp.path(), None)).unwrap();
        let persona = unique_persona("legacy");
        let mut spawner = FakeSpawner {
            child_ok: true,
            ..Default::default()
        };
        assert!(!sync_pi_models(
            &rt,
            Some(&persona),
            Some(tmp.path()),
            &BTreeMap::new(),
            &mut spawner
        ));
        assert!(spawner.calls.is_empty());
        assert!(!native_agent_dir(tmp.path(), Some(&persona)).exists());
    }

    #[test]
    fn sync_pi_models_creates_the_agent_dir_spawns_detached_and_latches_once() {
        let tmp = TempDir::new().unwrap();
        let rt = runtime(true);
        let persona = unique_persona("spawn");
        let mut spawner = FakeSpawner {
            child_ok: true,
            ..Default::default()
        };
        assert!(sync_pi_models(
            &rt,
            Some(&persona),
            Some(tmp.path()),
            &BTreeMap::new(),
            &mut spawner
        ));
        assert_eq!(spawner.calls.len(), 1);
        let (cmd, env, detached) = &spawner.calls[0];
        assert_eq!(
            cmd,
            &vec![
                "/opt/phantombot/bin/phantombot".to_string(),
                "__pi".to_string()
            ]
        );
        assert!(*detached, "the Settings-screen refresh is detached");
        let agent_dir = native_agent_dir(tmp.path(), Some(&persona));
        assert_eq!(
            env.get(ENV_PI_AGENT_DIR).map(String::as_str),
            Some(agent_dir.to_string_lossy().as_ref())
        );
        assert_eq!(env.get("CI").map(String::as_str), Some("true"));
        assert_eq!(
            env.get("PHANTOMBOT_PERSONA").map(String::as_str),
            Some(persona.as_str())
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&agent_dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }

        // Second call in the same process: latched.
        assert!(!sync_pi_models(
            &rt,
            Some(&persona),
            Some(tmp.path()),
            &BTreeMap::new(),
            &mut spawner
        ));
        assert_eq!(spawner.calls.len(), 1);
    }

    #[test]
    fn sync_pi_models_does_not_latch_a_launch_failure() {
        let tmp = TempDir::new().unwrap();
        let rt = runtime(true);
        let persona = unique_persona("launchfail");
        let mut failing = FakeSpawner {
            fail: true,
            ..Default::default()
        };
        assert!(!sync_pi_models(
            &rt,
            Some(&persona),
            Some(tmp.path()),
            &BTreeMap::new(),
            &mut failing
        ));
        let mut ok = FakeSpawner {
            child_ok: true,
            ..Default::default()
        };
        assert!(
            sync_pi_models(
                &rt,
                Some(&persona),
                Some(tmp.path()),
                &BTreeMap::new(),
                &mut ok
            ),
            "a launch failure must not latch"
        );
    }

    #[test]
    fn refresh_skips_when_the_agent_dir_does_not_exist() {
        let tmp = TempDir::new().unwrap();
        let rt = runtime(true);
        let persona = unique_persona("nodir");
        let mut spawner = FakeSpawner {
            child_ok: true,
            ..Default::default()
        };
        let opts = RefreshPiModelsOpts {
            persona: Some(persona),
            data_home: Some(tmp.path().to_path_buf()),
            now: Some(10_000_000),
            ..Default::default()
        };
        assert_eq!(
            refresh_pi_models_if_stale(&rt, &opts, &BTreeMap::new(), &mut spawner),
            PiModelsRefreshOutcome::Skipped
        );
        assert!(spawner.calls.is_empty());
        assert!(!native_agent_dir(tmp.path(), opts.persona.as_deref()).exists());
    }

    #[test]
    fn refresh_skips_within_the_interval_and_runs_when_due() {
        let tmp = TempDir::new().unwrap();
        let rt = runtime(true);
        let persona = unique_persona("throttle");
        let agent_dir = native_agent_dir(tmp.path(), Some(&persona));
        fs::create_dir_all(&agent_dir).unwrap();
        let store = agent_dir.join("models-store.json");
        fs::write(&store, "{}").unwrap();
        let base = 1_700_000_000_000u64;
        set_mtime_ms(&store, base).unwrap();

        let mut spawner = FakeSpawner {
            child_ok: true,
            ..Default::default()
        };
        let mut opts = RefreshPiModelsOpts {
            persona: Some(persona.clone()),
            data_home: Some(tmp.path().to_path_buf()),
            now: Some(base + 60_000),
            ..Default::default()
        };
        assert_eq!(
            refresh_pi_models_if_stale(&rt, &opts, &BTreeMap::new(), &mut spawner),
            PiModelsRefreshOutcome::Skipped,
            "store mtime stands in before the first attempt"
        );

        opts.now = Some(base + PI_MODELS_REFRESH_INTERVAL_MS + 1);
        assert_eq!(
            refresh_pi_models_if_stale(&rt, &opts, &BTreeMap::new(), &mut spawner),
            PiModelsRefreshOutcome::Refreshed
        );
        assert_eq!(spawner.calls.len(), 1);
        let (_, env, detached) = &spawner.calls[0];
        assert!(!*detached, "the heartbeat awaits its child");
        assert_eq!(
            env.get(ENV_PI_AGENT_DIR).map(String::as_str),
            Some(agent_dir.to_string_lossy().as_ref())
        );
        let marker = agent_dir.join(PI_MODELS_REFRESH_MARKER);
        assert_eq!(mtime_ms(&marker), opts.now.unwrap());

        // The marker is the only clock from now on: the store stays stale-free.
        set_mtime_ms(&store, opts.now.unwrap()).unwrap();
        opts.now = Some(opts.now.unwrap() + 60_000);
        assert_eq!(
            refresh_pi_models_if_stale(&rt, &opts, &BTreeMap::new(), &mut spawner),
            PiModelsRefreshOutcome::Skipped
        );
        assert_eq!(spawner.calls.len(), 1);
    }

    #[test]
    fn refresh_backdates_the_marker_on_failure_so_the_retry_is_due_after_retry_ms() {
        let tmp = TempDir::new().unwrap();
        let rt = runtime(true);
        let persona = unique_persona("fail");
        let agent_dir = native_agent_dir(tmp.path(), Some(&persona));
        fs::create_dir_all(&agent_dir).unwrap();
        let now = 1_700_000_000_000u64;
        let mut spawner = FakeSpawner {
            child_ok: false,
            ..Default::default()
        };
        let opts = RefreshPiModelsOpts {
            persona: Some(persona),
            data_home: Some(tmp.path().to_path_buf()),
            now: Some(now),
            ..Default::default()
        };
        assert_eq!(
            refresh_pi_models_if_stale(&rt, &opts, &BTreeMap::new(), &mut spawner),
            PiModelsRefreshOutcome::Failed
        );
        let marker = agent_dir.join(PI_MODELS_REFRESH_MARKER);
        let due = now - PI_MODELS_REFRESH_INTERVAL_MS + PI_MODELS_REFRESH_RETRY_MS;
        assert_eq!(mtime_ms(&marker), due);
        // The backdated marker makes the retry due after retryMs (not a full
        // interval): due when now - marker >= interval.
        let opts = RefreshPiModelsOpts {
            now: Some(due + PI_MODELS_REFRESH_INTERVAL_MS - 1),
            ..opts
        };
        let mut spawner = FakeSpawner {
            child_ok: true,
            ..Default::default()
        };
        assert_eq!(
            refresh_pi_models_if_stale(&rt, &opts, &BTreeMap::new(), &mut spawner),
            PiModelsRefreshOutcome::Skipped
        );
        let opts = RefreshPiModelsOpts {
            now: Some(due + PI_MODELS_REFRESH_INTERVAL_MS),
            ..opts
        };
        assert_eq!(
            refresh_pi_models_if_stale(&rt, &opts, &BTreeMap::new(), &mut spawner),
            PiModelsRefreshOutcome::Refreshed
        );
        assert_eq!(opts.now, Some(now + PI_MODELS_REFRESH_RETRY_MS));
    }

    #[test]
    fn refresh_counts_a_launch_failure_as_failed_and_still_backdates() {
        let tmp = TempDir::new().unwrap();
        let rt = runtime(true);
        let persona = unique_persona("launch");
        let agent_dir = native_agent_dir(tmp.path(), Some(&persona));
        fs::create_dir_all(&agent_dir).unwrap();
        let now = 1_700_000_000_000u64;
        let mut spawner = FakeSpawner {
            fail: true,
            ..Default::default()
        };
        let opts = RefreshPiModelsOpts {
            persona: Some(persona),
            data_home: Some(tmp.path().to_path_buf()),
            now: Some(now),
            ..Default::default()
        };
        assert_eq!(
            refresh_pi_models_if_stale(&rt, &opts, &BTreeMap::new(), &mut spawner),
            PiModelsRefreshOutcome::Failed
        );
        let marker = agent_dir.join(PI_MODELS_REFRESH_MARKER);
        assert_eq!(
            mtime_ms(&marker),
            now - PI_MODELS_REFRESH_INTERVAL_MS + PI_MODELS_REFRESH_RETRY_MS
        );
    }

    #[test]
    fn refresh_honours_the_off_switches() {
        let tmp = TempDir::new().unwrap();
        let rt = runtime(true);
        let _ = &tmp;
        let persona = unique_persona("refreshoff");
        let agent_dir = native_agent_dir(tmp.path(), Some(&persona));
        fs::create_dir_all(&agent_dir).unwrap();
        let mut spawner = FakeSpawner {
            child_ok: true,
            ..Default::default()
        };
        let opts = RefreshPiModelsOpts {
            persona: Some(persona),
            data_home: Some(tmp.path().to_path_buf()),
            now: Some(1_700_000_000_000),
            ..Default::default()
        };
        let env = BTreeMap::from([(ENV_PI_MODELS_SYNC_OFF.to_string(), "1".to_string())]);
        assert_eq!(
            refresh_pi_models_if_stale(&rt, &opts, &env, &mut spawner),
            PiModelsRefreshOutcome::Skipped
        );
        assert!(spawner.calls.is_empty());
        assert!(!agent_dir.join(PI_MODELS_REFRESH_MARKER).exists());
    }

    #[test]
    fn process_spawner_reports_a_launch_failure_and_runs_a_real_child() {
        let mut spawner = ProcessModelsRefreshSpawner;
        let missing = vec!["/definitely/not/here/phantombot".to_string()];
        assert!(spawner.spawn(&missing, &BTreeMap::new(), true).is_err());

        #[cfg(unix)]
        {
            let cmd = vec!["/bin/true".to_string()];
            let mut child = spawner.spawn(&cmd, &BTreeMap::new(), false).unwrap();
            assert!(child.wait(5_000));

            let cmd = vec!["/bin/false".to_string()];
            let mut child = spawner.spawn(&cmd, &BTreeMap::new(), false).unwrap();
            assert!(!child.wait(5_000));
        }
    }

    #[cfg(unix)]
    #[test]
    fn process_spawner_detaches_into_a_new_session_and_reaps_the_child() {
        let tmp = TempDir::new().unwrap();
        let pidfile = tmp.path().join("pid");
        let script = format!(
            "[ \"$(ps -o pgid= -p $$ | tr -d ' ')\" = \"$$\" ] && echo $$ > \"{}\"",
            pidfile.display()
        );
        let mut spawner = ProcessModelsRefreshSpawner;
        let cmd = vec!["/bin/sh".to_string(), "-c".to_string(), script];
        let child = spawner.spawn(&cmd, &BTreeMap::new(), true).unwrap();
        // The detached child is reaped by the spawner's thread, never awaited.
        drop(child);

        let pid: i32 = {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                if let Ok(text) = fs::read_to_string(&pidfile) {
                    if let Ok(pid) = text.trim().parse() {
                        break pid;
                    }
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "detached child never led its own session/group (pgid != pid)"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        // A dropped, un-reaped Child would linger as a zombie: kill(pid, 0)
        // keeps succeeding until the OS reaps it. The reaper thread wait()s,
        // so the pid disappears once the child exits.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while unsafe { libc::kill(pid, 0) } == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "detached child was never reaped (zombie)"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[cfg(unix)]
    #[test]
    fn reexec_embedded_pi_returns_the_child_exit_code() {
        let mut rt = runtime(true);
        rt.exec_path = "/bin/true".to_string();
        assert_eq!(reexec_embedded_pi(&rt, &[], Path::new("/tmp")), 0);
        rt.exec_path = "/bin/false".to_string();
        assert_ne!(reexec_embedded_pi(&rt, &[], Path::new("/tmp")), 0);
    }
}

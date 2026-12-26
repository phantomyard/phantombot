//! Browser worker daemon protocol and call path (`src/browser/daemon.ts`), R6.
//!
//! Every persona's browser runs in ONE dedicated worker process (Bun's Chrome
//! profile is process-wide). This module ports the parts of `daemon.ts` that
//! are not Bun-specific:
//!
//!   - [`Endpoint`] validation ([`parse_endpoint`], [`read_endpoint`],
//!     [`write_endpoint`]) and the two-UUID worker token
//!     ([`token_from_uuids`]);
//!   - the worker call protocol: [`browser_call`] validates the request,
//!     reuses a healthy worker or launches one (choosing the executable first
//!     because Bun launches Chrome once per process), POSTs to `/call` or
//!     `/shutdown` with no retry, waits out a `/shutdown` with
//!     [`worker_gone`], and drops the cached executable on a
//!     `Chrome failed to start` error;
//!   - the worker server's routing state machine ([`DaemonState`] +
//!     [`Route`]) — origin/auth gate, `/health`, `/shutdown`, the single
//!     in-flight `/call` slot, busy 409, stop/chrome-gone closing rules and
//!     the idle exit — with [`route_response`] / [`call_response`] giving the
//!     exact HTTP replies.
//!
//! `Bun.serve`, `spawn`, `resolveBrowserExecutable`, `browserChildEnv`,
//! `forgetDetected`, `validateRequest`, `acquireRunLock` and `BrowserSessions`
//! are host seams ([`BrowserDaemonHost`], [`DaemonHttp`]). The real HTTP
//! client ([`ReqwestHttp`]) is the engine's reqwest stack on a
//! current-thread runtime: loopback only, redirects refused (`redirect:
//! "error"` in TS), no proxy.
//!
//! Parity notes:
//!   - `signal?.throwIfAborted()` throws the abort reason; the engine's
//!     convention is the error string `"aborted"` (as in the sandbox broker
//!     and decision model).
//!   - `CHROME_START_FAILED` is the same prefix `session.ts` exports; it is
//!     repeated here because the session port is not on `rust` yet.
//!   - The HTTP server itself (`Bun.serve` handler wiring, SIGTERM/SIGINT and
//!     the idle interval) stays with the worker host; [`DaemonState`] is the
//!     logic that handler drives, in the same order as the TS `fetch`.

use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::turn::harness::AbortSignal;

/// Internal subcommand that runs the browser worker.
pub const BROWSER_SUBCOMMAND: &str = "__browser";
/// Worker idle exit window.
pub const BROWSER_IDLE_MS: u64 = 5 * 60_000;
/// `/shutdown` replies before the worker is gone; wait this long for it.
pub const WORKER_EXIT_WAIT_MS: u64 = 10_000;
/// How long a cold worker launch may take to publish a healthy endpoint.
pub const START_DEADLINE_MS: u64 = 10_000;
/// Poll interval while waiting for a cold worker.
pub const START_POLL_MS: u64 = 100;
/// Poll interval while waiting out a `/shutdown`.
pub const WORKER_GONE_POLL_MS: u64 = 25;
/// Per-call request timeout.
pub const CALL_TIMEOUT_MS: u64 = 35_000;
/// `/health` probe timeout.
pub const HEALTH_TIMEOUT_MS: u64 = 500;
/// The worker calls `finish()` this long after a stop/shutdown reply.
pub const SHUTDOWN_DELAY_MS: u64 = 25;
/// Idle timer tick cap.
pub const IDLE_TICK_MAX_MS: u64 = 1_000;
/// Largest `/call` body the worker accepts.
pub const MAX_REQUEST_BODY_SIZE: usize = 64 * 1024;
/// 409 body when a call arrives while another operation is in flight.
pub const BUSY_MESSAGE: &str = "Browser is busy; retry when the current operation finishes";
/// `/health` response body.
pub const HEALTH_BODY: &str = "phantombot-browser";
/// Error prefix for a browser that never launched (`session.ts`).
pub const CHROME_START_FAILED: &str = "Chrome failed to start";

pub const HEALTH_PATH: &str = "/health";
pub const SHUTDOWN_PATH: &str = "/shutdown";
pub const CALL_PATH: &str = "/call";
pub const FORBIDDEN_BODY: &str = "Forbidden";
pub const NOT_FOUND_BODY: &str = "Not found";

/// The worker endpoint published at `<root>/endpoint.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub port: u16,
    pub token: String,
}

/// `Number.isInteger(port) && port > 0 && port <= 65535` matches a 1..=65535
/// integer (including JSON `8080.0` / `1e3`, which JS sees as integers), and
/// `/^[a-f0-9]{64}$/` matches exactly 64 lowercase hex characters.
pub fn parse_endpoint(value: &Value) -> Option<Endpoint> {
    let obj = value.as_object()?;
    let port = obj.get("port")?.as_f64()?;
    if !port.is_finite() || port.fract() != 0.0 || port <= 0.0 || port > 65535.0 {
        return None;
    }
    let token = obj.get("token")?.as_str()?;
    if !valid_endpoint_token(token) {
        return None;
    }
    Some(Endpoint {
        port: port as u16,
        token: token.to_string(),
    })
}

pub fn valid_endpoint_token(token: &str) -> bool {
    token.len() == 64
        && token
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn endpoint_path(root: &Path) -> PathBuf {
    root.join("endpoint.json")
}

pub fn endpoint_tmp_path(root: &Path, pid: u32) -> PathBuf {
    root.join(format!("endpoint-{pid}.tmp"))
}

/// `crypto.randomUUID().replaceAll("-","")` twice, concatenated.
pub fn token_from_uuids(first: &str, second: &str) -> String {
    format!("{}{}", first.replace('-', ""), second.replace('-', ""))
}

/// Read and validate `<root>/endpoint.json`; absent, unparseable or invalid
/// all mean `undefined` in TS.
pub fn read_endpoint(root: &Path) -> Option<Endpoint> {
    let text = fs::read_to_string(endpoint_path(root)).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    parse_endpoint(&value)
}

/// Write `{port, token}` (mode 0600) to `endpoint-<pid>.tmp`, then rename it
/// onto `endpoint.json` so a reader never sees a half-written endpoint.
pub fn write_endpoint(root: &Path, pid: u32, port: u16, token: &str) -> io::Result<()> {
    let body = endpoint_json(port, token);
    let tmp = endpoint_tmp_path(root, pid);
    write_private_file(&tmp, body.as_bytes())?;
    fs::rename(&tmp, endpoint_path(root))
}

pub fn endpoint_json(port: u16, token: &str) -> String {
    json!({ "port": port, "token": token }).to_string()
}

fn write_private_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.flush()
}

fn ensure_private_dir(path: &Path) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

/// `Date.now()`-based idle tick: `setInterval(..., Math.min(1000, idleMs))`.
pub fn idle_tick_ms(idle_ms: u64) -> u64 {
    idle_ms.min(IDLE_TICK_MAX_MS)
}

/// A reply from the worker's HTTP server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpReply {
    /// `response.ok` (2xx).
    pub ok: bool,
    pub status: u16,
    pub text: String,
}

/// The loopback HTTP leg of the daemon protocol. Tests inject a fake;
/// production uses [`ReqwestHttp`].
pub trait DaemonHttp {
    /// `GET /health` with `Authorization: Bearer <token>`, 500 ms timeout,
    /// redirects refused: true only for 2xx `phantombot-browser`.
    fn health(&self, endpoint: &Endpoint) -> bool;
    /// `POST <path>` with `Authorization: Bearer <token>`,
    /// `Content-Type: application/json`, the JSON body and a timeout. `Err`
    /// is a transport failure (`fetch` throwing: the operation is NEVER
    /// retried).
    fn request(
        &self,
        endpoint: &Endpoint,
        path: &str,
        body: &str,
        timeout_ms: u64,
    ) -> Result<HttpReply, String>;
}

/// The real client: reqwest on a current-thread runtime, the same TLS stack
/// the rest of the engine uses. Loopback HTTP, no redirects, no proxy.
pub struct ReqwestHttp;

fn install_crypto_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
}

fn client(timeout_ms: u64) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(Duration::from_millis(timeout_ms))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .map_err(|e| e.to_string())
}

impl DaemonHttp for ReqwestHttp {
    fn health(&self, endpoint: &Endpoint) -> bool {
        install_crypto_provider();
        let url = format!("http://127.0.0.1:{}{}", endpoint.port, HEALTH_PATH);
        let token = endpoint.token.clone();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        let Ok(rt) = runtime else { return false };
        rt.block_on(async move {
            let Ok(client) = client(HEALTH_TIMEOUT_MS) else {
                return false;
            };
            let response = client
                .get(&url)
                .header("Authorization", format!("Bearer {token}"))
                .send()
                .await;
            match response {
                Ok(res) => {
                    res.status().is_success()
                        && matches!(res.text().await, Ok(text) if text == HEALTH_BODY)
                }
                Err(_) => false,
            }
        })
    }

    fn request(
        &self,
        endpoint: &Endpoint,
        path: &str,
        body: &str,
        timeout_ms: u64,
    ) -> Result<HttpReply, String> {
        install_crypto_provider();
        let url = format!("http://127.0.0.1:{}{}", endpoint.port, path);
        let token = endpoint.token.clone();
        let body = body.to_string();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        rt.block_on(async move {
            let client = client(timeout_ms)?;
            let res = client
                .post(&url)
                .header("Authorization", format!("Bearer {token}"))
                .header("Content-Type", "application/json")
                .body(body)
                .send()
                .await
                .map_err(|e| e.to_string())?;
            let status = res.status().as_u16();
            let ok = res.status().is_success();
            let text = res.text().await.map_err(|e| e.to_string())?;
            Ok(HttpReply { ok, status, text })
        })
    }
}

/// Everything [`browser_call`] and [`worker_gone`] reach outside themselves.
pub trait BrowserDaemonHost {
    /// `resolveBrowserExecutable(settings, root, options)` → `executable.path`
    /// (`None` when the probe found no launchable browser).
    fn resolve_executable(&self, settings: &Path, root: &Path) -> Result<Option<String>, String>;
    /// `browserChildEnv(process.env)` — the OS-only child environment.
    fn browser_child_env(&self) -> Vec<(String, String)>;
    /// `isCompiledBinary()` — under the compiled binary `process.execPath`
    /// already is phantombot, so no index script is passed.
    fn is_compiled_binary(&self) -> bool;
    /// `resolve(import.meta.dir, "..", "index.ts")`.
    fn index_script(&self) -> PathBuf;
    /// `spawn(process.execPath, args, { detached: true, stdio: ["ignore",
    /// "ignore", worker.log 0600], env, windowsHide: true })` + `unref()`.
    /// The first argument is `args` WITHOUT `process.execPath`; the host
    /// prepends its own executable. A spawn error (`child.on("error")`) is
    /// the `Err`. The host must close the log fd right after spawning.
    fn spawn_worker(
        &self,
        args: &[String],
        env: &[(String, String)],
        log_path: &Path,
    ) -> Result<(), String>;
    /// `forgetDetected(settings)` — drop the cached detection: the pick
    /// stopped launching.
    fn forget_detected(&self, settings: &Path) -> Result<(), String>;
    /// `acquireRunLock(path)` taken and released at once: true when the worker
    /// lock is free (the old worker released it).
    fn probe_lock(&self, path: &Path) -> bool;
    fn now_ms(&self) -> u64;
    fn sleep_ms(&self, ms: u64);
    /// `validateRequest(value)` from `session.ts`.
    fn validate_request(&self, request: &Value) -> Result<(), String>;
}

/// `BrowserCallOptions`: where the persona's browser choice and detection
/// cache live (`<persona-dir>/browser`), defaulting to `root`.
#[derive(Debug, Clone, Default)]
pub struct BrowserCallOptions {
    pub settings: Option<PathBuf>,
}

fn aborted(signal: Option<&AbortSignal>) -> Result<(), String> {
    if signal.is_some_and(|s| s.is_aborted()) {
        Err("aborted".into())
    } else {
        Ok(())
    }
}

/// `if (executable.path) env.BUN_CHROME_PATH = executable.path; else delete
/// env.BUN_CHROME_PATH;` — exact key on the plain copied env object.
fn set_chrome_path(env: &mut Vec<(String, String)>, executable: Option<&str>) {
    let value = executable.filter(|p| !p.is_empty());
    match value {
        Some(path) => {
            let mut replaced = false;
            for entry in env.iter_mut() {
                if entry.0 == "BUN_CHROME_PATH" {
                    entry.1 = path.to_string();
                    replaced = true;
                }
            }
            if !replaced {
                env.push(("BUN_CHROME_PATH".to_string(), path.to_string()));
            }
        }
        None => env.retain(|entry| entry.0 != "BUN_CHROME_PATH"),
    }
}

/// `browserCall(root, request, signal, options)`.
///
/// Returns the worker's `result` (`Value::Null` when the reply omits it), or
/// the same error the TS function throws.
pub fn browser_call<H: BrowserDaemonHost + ?Sized, C: DaemonHttp + ?Sized>(
    host: &H,
    http: &C,
    root: &Path,
    request: &Value,
    signal: Option<&AbortSignal>,
    options: &BrowserCallOptions,
) -> Result<Value, String> {
    aborted(signal)?;
    host.validate_request(request)?;
    let action = request
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let settings = options
        .settings
        .clone()
        .unwrap_or_else(|| root.to_path_buf());

    let mut endpoint = match read_endpoint(root) {
        Some(candidate) if http.health(&candidate) => Some(candidate),
        _ => None,
    };

    if endpoint.is_none() {
        // Nothing to stop if no worker is running.
        if action == "stop" || action == "close" {
            return Ok(json!({ "closed": true, "running": false }));
        }
        ensure_private_dir(root).map_err(|e| e.to_string())?;
        // Bun launches Chrome once per process and cannot fall back after a
        // failed launch, so the executable is chosen (and launch-tested) here.
        let executable = host.resolve_executable(&settings, root)?;
        aborted(signal)?;
        let mut env = host.browser_child_env();
        set_chrome_path(&mut env, executable.as_deref());
        let mut args: Vec<String> = if host.is_compiled_binary() {
            Vec::new()
        } else {
            vec![host.index_script().to_string_lossy().into_owned()]
        };
        args.push(BROWSER_SUBCOMMAND.to_string());
        args.push(root.to_string_lossy().into_owned());
        let log_path = root.join("worker.log");
        let mut spawn_error = host.spawn_worker(&args, &env, &log_path).err();
        let deadline = host.now_ms().saturating_add(START_DEADLINE_MS);
        endpoint = None;
        while host.now_ms() < deadline {
            aborted(signal)?;
            if let Some(error) = spawn_error.take() {
                return Err(error);
            }
            if let Some(candidate) = read_endpoint(root) {
                if http.health(&candidate) {
                    endpoint = Some(candidate);
                    break;
                }
            }
            host.sleep_ms(START_POLL_MS);
        }
        if endpoint.is_none() {
            return Err(format!(
                "Browser worker did not start; see {} (requires a Chrome-family browser)",
                log_path.display()
            ));
        }
    }
    let endpoint = endpoint.expect("endpoint set above");

    // Never retry an operation: a disconnected reply can follow a successful
    // click.
    let path = if action == "stop" {
        SHUTDOWN_PATH
    } else {
        CALL_PATH
    };
    let reply = http.request(&endpoint, path, &request.to_string(), CALL_TIMEOUT_MS)?;
    let body: Value = serde_json::from_str(&reply.text).map_err(|e| e.to_string())?;
    if action == "stop" && reply.ok {
        worker_gone(host, http, root, &endpoint)?;
    }
    if !reply.ok {
        let error = body
            .get("error")
            .and_then(Value::as_str)
            .map(str::to_string);
        if let Some(err) = &error {
            // The cached pick stopped launching (uninstalled, broken update):
            // detect again on the next open. A persona's explicit choice is
            // never dropped.
            if err.starts_with(CHROME_START_FAILED) {
                let _ = host.forget_detected(&settings);
            }
        }
        return Err(error.unwrap_or_else(|| format!("Browser worker returned {}", reply.status)));
    }
    Ok(body.get("result").cloned().unwrap_or(Value::Null))
}

/// `/shutdown` replies BEFORE the worker has stopped serving, removed its
/// endpoint and released `worker.lock`; an immediate next call could hit the
/// closing worker ("busy") or a fresh worker could lose the lock race. Return
/// only once the old worker is fully gone (or after a bounded wait).
pub fn worker_gone<H: BrowserDaemonHost + ?Sized, C: DaemonHttp + ?Sized>(
    host: &H,
    http: &C,
    root: &Path,
    old: &Endpoint,
) -> Result<(), String> {
    let deadline = host.now_ms().saturating_add(WORKER_EXIT_WAIT_MS);
    while host.now_ms() < deadline {
        let current = read_endpoint(root);
        let replaced = current.as_ref().map(|e| &e.token) != Some(&old.token);
        if replaced && !http.health(old) && host.probe_lock(&root.join("worker.lock")) {
            return Ok(());
        }
        host.sleep_ms(WORKER_GONE_POLL_MS);
    }
    Err(format!(
        "Browser worker did not exit within {}s; see {}",
        WORKER_EXIT_WAIT_MS / 1000,
        root.join("worker.log").display()
    ))
}

/// The server `fetch` handler's decision for one request, before any session
/// work runs. `Route::Call` means the caller owns the single in-flight slot:
/// it validates and executes the JSON body through `BrowserSessions`, then
/// reports the outcome to [`DaemonState::finish_call`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    Forbidden,
    Health,
    /// `/shutdown`: caller awaits `close_all()` when `close_all` is true,
    /// otherwise `shutdown()`, replies [`route_response`] and calls
    /// `finish` after [`SHUTDOWN_DELAY_MS`].
    Shutdown {
        close_all: bool,
    },
    NotFound,
    Busy,
    Call,
}

/// The daemon's request routing state: pending call count, closing flag and
/// last-use clock, exactly the mutable variables the TS `fetch` closes over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonState {
    pub pending: u32,
    pub closing: bool,
    pub last_use_ms: u64,
    pub idle_ms: u64,
    pub token: String,
}

impl DaemonState {
    pub fn new(token: impl Into<String>, idle_ms: u64, now_ms: u64) -> Self {
        DaemonState {
            pending: 0,
            closing: false,
            last_use_ms: now_ms,
            idle_ms,
            token: token.into(),
        }
    }

    /// `if (req.headers.has("origin") || req.headers.get("authorization") !==
    /// `Bearer ${token}`) return 403` — checked before the path, for every
    /// request.
    pub fn route(
        &mut self,
        method: &str,
        path: &str,
        has_origin: bool,
        authorization: Option<&str>,
        now_ms: u64,
    ) -> Route {
        let expected = format!("Bearer {}", self.token);
        if has_origin || authorization != Some(expected.as_str()) {
            return Route::Forbidden;
        }
        if path == HEALTH_PATH && method == "GET" {
            return Route::Health;
        }
        if path == SHUTDOWN_PATH && method == "POST" {
            self.closing = true;
            return Route::Shutdown {
                close_all: self.pending > 0,
            };
        }
        if path != CALL_PATH || method != "POST" {
            return Route::NotFound;
        }
        // Do not queue browser mutations: callers retry after a clear busy
        // result, never after an ambiguous timeout waiting behind another
        // operation.
        if self.pending > 0 || self.closing {
            return Route::Busy;
        }
        self.pending += 1;
        self.last_use_ms = now_ms;
        Route::Call
    }

    /// The `try`/`catch`/`finally` outcome of a `/call`, after the caller
    /// executed or rejected the request. Returns the reply plus whether the
    /// host should call `finish` after [`SHUTDOWN_DELAY_MS`].
    pub fn finish_call(&mut self, outcome: CallOutcome, now_ms: u64) -> (CallReply, bool) {
        let schedule_finish = match &outcome {
            CallOutcome::Ok { request_stop, .. } => *request_stop,
            CallOutcome::Err { chrome_gone, .. } => *chrome_gone,
        };
        if schedule_finish {
            self.closing = true;
        }
        self.pending = self.pending.saturating_sub(1);
        self.last_use_ms = now_ms;
        let reply = match outcome {
            CallOutcome::Ok { result, .. } => CallReply::Ok(result),
            CallOutcome::Err { error, .. } => CallReply::Error(error),
        };
        (reply, schedule_finish)
    }

    /// `if (!pending && Date.now() - lastUse > idleMs) end();`
    pub fn idle_expired(&self, now_ms: u64) -> bool {
        self.pending == 0 && now_ms.saturating_sub(self.last_use_ms) > self.idle_ms
    }
}

pub enum CallOutcome {
    Ok {
        result: Option<Value>,
        /// `request.action === "stop"` — a successful stop closes the worker.
        request_stop: bool,
    },
    Err {
        error: String,
        /// `sessions.chromeGone` — Bun never relaunches Chrome inside a
        /// process whose Chrome died, so the worker exits and the next call
        /// starts a fresh one.
        chrome_gone: bool,
    },
}

pub enum CallReply {
    /// `Response.json({ result })`; `None` serialises as `{}` like JS
    /// `{ result: undefined }`.
    Ok(Option<Value>),
    /// `Response.json({ error }, { status: 400 })`.
    Error(String),
}

/// One HTTP reply the worker server sends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub body: String,
}

/// The pre-call replies: `None` for `Route::Call` (the caller executes first).
pub fn route_response(route: &Route) -> Option<HttpResponse> {
    match route {
        Route::Forbidden => Some(HttpResponse {
            status: 403,
            body: FORBIDDEN_BODY.to_string(),
        }),
        Route::Health => Some(HttpResponse {
            status: 200,
            body: HEALTH_BODY.to_string(),
        }),
        Route::Shutdown { .. } => {
            let mut map = Map::new();
            map.insert("result".into(), json!({ "stopped": true }));
            Some(HttpResponse {
                status: 200,
                body: Value::Object(map).to_string(),
            })
        }
        Route::NotFound => Some(HttpResponse {
            status: 404,
            body: NOT_FOUND_BODY.to_string(),
        }),
        Route::Busy => Some(HttpResponse {
            status: 409,
            body: json!({ "error": BUSY_MESSAGE }).to_string(),
        }),
        Route::Call => None,
    }
}

pub fn call_response(reply: &CallReply) -> HttpResponse {
    match reply {
        CallReply::Ok(result) => {
            let mut map = Map::new();
            if let Some(value) = result {
                map.insert("result".into(), value.clone());
            }
            HttpResponse {
                status: 200,
                body: Value::Object(map).to_string(),
            }
        }
        CallReply::Error(error) => HttpResponse {
            status: 400,
            body: json!({ "error": error }).to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    const TOKEN_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const TOKEN_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    type SleepHook = Box<dyn Fn(&FakeHost)>;
    type SpawnHook = Box<dyn Fn(&FakeHost, &Path)>;
    type SpawnRecord = (Vec<String>, Vec<(String, String)>, PathBuf);
    type RequestHook = Box<dyn Fn(&FakeHttp, &Endpoint, &str)>;

    struct FakeHost {
        now: Cell<u64>,
        sleeps: RefCell<Vec<u64>>,
        on_sleep: Option<SleepHook>,
        executable: Option<String>,
        compiled: bool,
        index: PathBuf,
        base_env: Vec<(String, String)>,
        validate_error: Option<String>,
        validate_calls: Cell<u32>,
        resolve_calls: Cell<u32>,
        resolve_settings: RefCell<Vec<PathBuf>>,
        forget_calls: RefCell<Vec<PathBuf>>,
        spawn_error: Option<String>,
        spawned: RefCell<Vec<SpawnRecord>>,
        on_spawn: Option<SpawnHook>,
        lock_free: Cell<bool>,
        lock_calls: Cell<u32>,
    }

    impl FakeHost {
        fn new() -> Self {
            FakeHost {
                now: Cell::new(1_000),
                sleeps: RefCell::new(Vec::new()),
                on_sleep: None,
                executable: None,
                compiled: false,
                index: PathBuf::from("/app/index.ts"),
                base_env: vec![("PATH".into(), "/bin".into())],
                validate_error: None,
                validate_calls: Cell::new(0),
                resolve_calls: Cell::new(0),
                resolve_settings: RefCell::new(Vec::new()),
                forget_calls: RefCell::new(Vec::new()),
                spawn_error: None,
                spawned: RefCell::new(Vec::new()),
                on_spawn: None,
                lock_free: Cell::new(true),
                lock_calls: Cell::new(0),
            }
        }
    }

    impl BrowserDaemonHost for FakeHost {
        fn resolve_executable(
            &self,
            settings: &Path,
            _root: &Path,
        ) -> Result<Option<String>, String> {
            self.resolve_calls.set(self.resolve_calls.get() + 1);
            self.resolve_settings
                .borrow_mut()
                .push(settings.to_path_buf());
            Ok(self.executable.clone())
        }
        fn browser_child_env(&self) -> Vec<(String, String)> {
            self.base_env.clone()
        }
        fn is_compiled_binary(&self) -> bool {
            self.compiled
        }
        fn index_script(&self) -> PathBuf {
            self.index.clone()
        }
        fn spawn_worker(
            &self,
            args: &[String],
            env: &[(String, String)],
            log_path: &Path,
        ) -> Result<(), String> {
            self.spawned
                .borrow_mut()
                .push((args.to_vec(), env.to_vec(), log_path.to_path_buf()));
            if let Some(error) = &self.spawn_error {
                return Err(error.clone());
            }
            if let Some(hook) = &self.on_spawn {
                hook(self, log_path);
            }
            Ok(())
        }
        fn forget_detected(&self, settings: &Path) -> Result<(), String> {
            self.forget_calls.borrow_mut().push(settings.to_path_buf());
            Ok(())
        }
        fn probe_lock(&self, _path: &Path) -> bool {
            self.lock_calls.set(self.lock_calls.get() + 1);
            self.lock_free.get()
        }
        fn now_ms(&self) -> u64 {
            self.now.get()
        }
        fn sleep_ms(&self, ms: u64) {
            self.sleeps.borrow_mut().push(ms);
            self.now.set(self.now.get() + ms);
            if let Some(hook) = &self.on_sleep {
                hook(self);
            }
        }
        fn validate_request(&self, request: &Value) -> Result<(), String> {
            self.validate_calls.set(self.validate_calls.get() + 1);
            match &self.validate_error {
                Some(error) => Err(error.clone()),
                None if request.get("action").and_then(Value::as_str).is_none() => {
                    Err("invalid browser request".into())
                }
                None => Ok(()),
            }
        }
    }

    struct FakeHttp {
        healthy: RefCell<Vec<Endpoint>>,
        replies: RefCell<Vec<Result<HttpReply, String>>>,
        requests: RefCell<Vec<(Endpoint, String, String, u64)>>,
        health_calls: Cell<u32>,
        on_request: Option<RequestHook>,
    }

    impl FakeHttp {
        fn new() -> Self {
            FakeHttp {
                healthy: RefCell::new(Vec::new()),
                replies: RefCell::new(Vec::new()),
                requests: RefCell::new(Vec::new()),
                health_calls: Cell::new(0),
                on_request: None,
            }
        }
        fn push_reply(&self, reply: Result<HttpReply, String>) {
            self.replies.borrow_mut().push(reply);
        }
    }

    impl DaemonHttp for FakeHttp {
        fn health(&self, endpoint: &Endpoint) -> bool {
            self.health_calls.set(self.health_calls.get() + 1);
            self.healthy.borrow().iter().any(|e| e == endpoint)
        }
        fn request(
            &self,
            endpoint: &Endpoint,
            path: &str,
            body: &str,
            timeout_ms: u64,
        ) -> Result<HttpReply, String> {
            self.requests.borrow_mut().push((
                endpoint.clone(),
                path.to_string(),
                body.to_string(),
                timeout_ms,
            ));
            if let Some(hook) = &self.on_request {
                hook(self, endpoint, path);
            }
            self.replies
                .borrow_mut()
                .drain(..1)
                .next()
                .unwrap_or_else(|| Err("no scripted reply".into()))
        }
    }

    fn ok_json(value: Value) -> Result<HttpReply, String> {
        Ok(HttpReply {
            ok: true,
            status: 200,
            text: value.to_string(),
        })
    }

    fn err_json(status: u16, error: &str) -> Result<HttpReply, String> {
        Ok(HttpReply {
            ok: false,
            status,
            text: json!({ "error": error }).to_string(),
        })
    }

    fn endpoint() -> Endpoint {
        Endpoint {
            port: 41234,
            token: TOKEN_A.to_string(),
        }
    }

    fn request(action: &str) -> Value {
        json!({ "action": action, "session": "default" })
    }

    #[test]
    fn valid_endpoint_token_is_64_lowercase_hex() {
        assert!(valid_endpoint_token(TOKEN_A));
        assert!(valid_endpoint_token(
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        ));
        assert!(!valid_endpoint_token(""));
        assert!(!valid_endpoint_token(&TOKEN_A[..63]));
        assert!(!valid_endpoint_token(&format!("{TOKEN_A}0")));
        assert!(!valid_endpoint_token(&TOKEN_A.to_uppercase()));
        assert!(!valid_endpoint_token(
            "gggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggg"
        ));
    }

    #[test]
    fn parse_endpoint_requires_integer_port_in_range_and_hex_token() {
        assert_eq!(
            parse_endpoint(&json!({ "port": 1234, "token": TOKEN_A })),
            Some(Endpoint {
                port: 1234,
                token: TOKEN_A.to_string()
            })
        );
        assert!(parse_endpoint(&json!({ "port": 0, "token": TOKEN_A })).is_none());
        assert!(parse_endpoint(&json!({ "port": 65536, "token": TOKEN_A })).is_none());
        assert!(parse_endpoint(&json!({ "port": -1, "token": TOKEN_A })).is_none());
        assert!(parse_endpoint(&json!({ "port": 1.5, "token": TOKEN_A })).is_none());
        assert!(parse_endpoint(&json!({ "port": "1234", "token": TOKEN_A })).is_none());
        assert!(parse_endpoint(&json!({ "port": 1234 })).is_none());
        assert!(parse_endpoint(&json!({ "port": 1234, "token": "nope" })).is_none());
        assert!(parse_endpoint(&json!({ "token": TOKEN_A })).is_none());
        assert!(parse_endpoint(&json!(null)).is_none());
    }

    #[test]
    fn parse_endpoint_accepts_whole_floats_js_calls_integers() {
        let raw = format!(r#"{{"port":8080.0,"token":"{TOKEN_A}"}}"#);
        let value: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parse_endpoint(&value).map(|e| e.port), Some(8080));
        let raw = format!(r#"{{"port":1e3,"token":"{TOKEN_A}"}}"#);
        let value: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parse_endpoint(&value).map(|e| e.port), Some(1000));
        assert_eq!(
            parse_endpoint(&json!({ "port": 65535, "token": TOKEN_A })).map(|e| e.port),
            Some(65535)
        );
    }

    #[test]
    fn write_endpoint_is_atomic_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_endpoint(dir.path()).is_none());
        write_endpoint(dir.path(), 4242, 5000, TOKEN_A).unwrap();
        assert_eq!(
            read_endpoint(dir.path()),
            Some(Endpoint {
                port: 5000,
                token: TOKEN_A.to_string()
            })
        );
        assert!(!endpoint_tmp_path(dir.path(), 4242).exists());
        let text = fs::read_to_string(endpoint_path(dir.path())).unwrap();
        assert_eq!(text, endpoint_json(5000, TOKEN_A));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(endpoint_path(dir.path()))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn write_endpoint_leaves_temp_file_0600_before_rename() {
        let dir = tempfile::tempdir().unwrap();
        let tmp = endpoint_tmp_path(dir.path(), 9);
        write_private_file(&tmp, b"{}").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&tmp).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn read_endpoint_ignores_corrupt_or_invalid_files() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(endpoint_path(dir.path()), "not json").unwrap();
        assert!(read_endpoint(dir.path()).is_none());
        fs::write(
            endpoint_path(dir.path()),
            json!({ "port": 0, "token": TOKEN_A }).to_string(),
        )
        .unwrap();
        assert!(read_endpoint(dir.path()).is_none());
    }

    #[test]
    fn token_from_two_uuids_is_64_hex() {
        let token = token_from_uuids(
            "3f2a1b4c-5d6e-4f70-8a9b-0c1d2e3f4a5b",
            "a0b1c2d3-e4f5-4670-8912-3456789abcde",
        );
        assert_eq!(token.len(), 64);
        assert!(valid_endpoint_token(&token));
        assert_eq!(
            token,
            "3f2a1b4c5d6e4f708a9b0c1d2e3f4a5ba0b1c2d3e4f5467089123456789abcde"
        );
    }

    #[test]
    fn browser_call_validates_before_reading_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let host = FakeHost::new();
        let http = FakeHttp::new();
        let err = browser_call(
            &host,
            &http,
            dir.path(),
            &json!({}),
            None,
            &BrowserCallOptions::default(),
        )
        .unwrap_err();
        assert_eq!(err, "invalid browser request");
        assert_eq!(http.health_calls.get(), 0);
        assert_eq!(host.resolve_calls.get(), 0);
    }

    #[test]
    fn browser_call_aborted_before_start_does_not_run() {
        let dir = tempfile::tempdir().unwrap();
        let host = FakeHost::new();
        let http = FakeHttp::new();
        let signal = AbortSignal::new();
        signal.abort();
        let err = browser_call(
            &host,
            &http,
            dir.path(),
            &request("open"),
            Some(&signal),
            &BrowserCallOptions::default(),
        )
        .unwrap_err();
        assert_eq!(err, "aborted");
        assert_eq!(host.validate_calls.get(), 0);
        assert!(host.spawned.borrow().is_empty());
    }

    #[test]
    fn browser_call_stop_or_close_on_dead_worker_returns_closed_without_spawning() {
        for action in ["stop", "close"] {
            let dir = tempfile::tempdir().unwrap();
            let host = FakeHost::new();
            let http = FakeHttp::new();
            let result = browser_call(
                &host,
                &http,
                dir.path(),
                &request(action),
                None,
                &BrowserCallOptions::default(),
            )
            .unwrap();
            assert_eq!(result, json!({ "closed": true, "running": false }));
            assert_eq!(host.resolve_calls.get(), 0);
            assert!(host.spawned.borrow().is_empty());
            assert!(http.requests.borrow().is_empty());
        }
    }

    #[test]
    fn browser_call_reuses_a_healthy_worker() {
        let dir = tempfile::tempdir().unwrap();
        write_endpoint(dir.path(), 1, 41234, TOKEN_A).unwrap();
        let host = FakeHost::new();
        let http = FakeHttp::new();
        http.healthy.borrow_mut().push(endpoint());
        http.push_reply(ok_json(json!({ "result": { "ok": true } })));
        let req = request("open");
        let result = browser_call(
            &host,
            &http,
            dir.path(),
            &req,
            None,
            &BrowserCallOptions::default(),
        )
        .unwrap();
        assert_eq!(result, json!({ "ok": true }));
        assert_eq!(host.resolve_calls.get(), 0);
        assert!(host.spawned.borrow().is_empty());
        let requests = http.requests.borrow();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0, endpoint());
        assert_eq!(requests[0].1, CALL_PATH);
        assert_eq!(requests[0].2, req.to_string());
        assert_eq!(requests[0].3, CALL_TIMEOUT_MS);
    }

    #[test]
    fn browser_call_launches_worker_with_index_script_and_env() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut host = FakeHost::new();
        host.executable = Some("/usr/bin/chrome".into());
        let spawn_root = root.clone();
        host.on_spawn = Some(Box::new(move |_host, _log| {
            write_endpoint(&spawn_root, 77, 41234, TOKEN_A).unwrap();
        }));
        let http = FakeHttp::new();
        http.healthy.borrow_mut().push(endpoint());
        http.push_reply(ok_json(json!({ "result": "opened" })));
        let result = browser_call(
            &host,
            &http,
            &root,
            &request("open"),
            None,
            &BrowserCallOptions::default(),
        )
        .unwrap();
        assert_eq!(result, json!("opened"));
        let spawned = host.spawned.borrow();
        assert_eq!(spawned.len(), 1);
        assert_eq!(
            spawned[0].0,
            vec![
                "/app/index.ts".to_string(),
                BROWSER_SUBCOMMAND.to_string(),
                root.to_string_lossy().into_owned()
            ]
        );
        assert!(spawned[0]
            .1
            .contains(&("BUN_CHROME_PATH".to_string(), "/usr/bin/chrome".to_string())));
        assert_eq!(spawned[0].2, root.join("worker.log"));
        // The endpoint was already healthy on the first poll: no sleep.
        assert!(host.sleeps.borrow().is_empty());
    }

    #[test]
    fn browser_call_polls_until_the_endpoint_is_healthy() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut host = FakeHost::new();
        let polls = Cell::new(0u32);
        let publish_root = root.clone();
        host.on_sleep = Some(Box::new(move |_host| {
            polls.set(polls.get() + 1);
            if polls.get() == 2 {
                write_endpoint(&publish_root, 77, 41234, TOKEN_A).unwrap();
            }
        }));
        let http = FakeHttp::new();
        http.healthy.borrow_mut().push(endpoint());
        http.push_reply(ok_json(json!({ "result": 1 })));
        let result = browser_call(
            &host,
            &http,
            &root,
            &request("open"),
            None,
            &BrowserCallOptions::default(),
        )
        .unwrap();
        assert_eq!(result, json!(1));
        // Two empty polls, then the endpoint appears healthy: two 100 ms sleeps.
        assert_eq!(*host.sleeps.borrow(), vec![START_POLL_MS, START_POLL_MS]);
    }

    #[test]
    fn browser_call_compiled_binary_omits_index_script_and_stale_chrome_path_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut host = FakeHost::new();
        host.compiled = true;
        host.executable = None;
        host.base_env = vec![
            ("PATH".into(), "/bin".into()),
            ("BUN_CHROME_PATH".into(), "/old/chrome".into()),
        ];
        let spawn_root = root.clone();
        host.on_spawn = Some(Box::new(move |_host, _log| {
            write_endpoint(&spawn_root, 1, 41234, TOKEN_A).unwrap();
        }));
        let http = FakeHttp::new();
        http.healthy.borrow_mut().push(endpoint());
        http.push_reply(ok_json(json!({ "result": true })));
        browser_call(
            &host,
            &http,
            &root,
            &request("open"),
            None,
            &BrowserCallOptions::default(),
        )
        .unwrap();
        let spawned = host.spawned.borrow();
        assert_eq!(
            spawned[0].0,
            vec![
                BROWSER_SUBCOMMAND.to_string(),
                root.to_string_lossy().into_owned()
            ]
        );
        assert_eq!(spawned[0].1, vec![("PATH".to_string(), "/bin".to_string())]);
    }

    #[test]
    fn browser_call_replaces_existing_chrome_path_in_env() {
        let mut env = vec![
            ("PATH".into(), "/bin".into()),
            ("BUN_CHROME_PATH".into(), "/old/chrome".into()),
        ];
        set_chrome_path(&mut env, Some("/new/chrome"));
        assert_eq!(
            env,
            vec![
                ("PATH".to_string(), "/bin".to_string()),
                ("BUN_CHROME_PATH".to_string(), "/new/chrome".to_string())
            ]
        );
        set_chrome_path(&mut env, Some(""));
        assert_eq!(env, vec![("PATH".to_string(), "/bin".to_string())]);
    }

    #[test]
    fn browser_call_launch_timeout_reports_worker_log() {
        let dir = tempfile::tempdir().unwrap();
        let host = FakeHost::new();
        let http = FakeHttp::new();
        let err = browser_call(
            &host,
            &http,
            dir.path(),
            &request("open"),
            None,
            &BrowserCallOptions::default(),
        )
        .unwrap_err();
        assert_eq!(
            err,
            format!(
                "Browser worker did not start; see {} (requires a Chrome-family browser)",
                dir.path().join("worker.log").display()
            )
        );
        // 10 s deadline polled every 100 ms.
        assert_eq!(host.sleeps.borrow().len(), 100);
        assert!(host.sleeps.borrow().iter().all(|ms| *ms == START_POLL_MS));
    }

    #[test]
    fn browser_call_spawn_error_propagates() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = FakeHost::new();
        host.spawn_error = Some("spawn ENOENT".into());
        let http = FakeHttp::new();
        let err = browser_call(
            &host,
            &http,
            dir.path(),
            &request("open"),
            None,
            &BrowserCallOptions::default(),
        )
        .unwrap_err();
        assert_eq!(err, "spawn ENOENT");
        assert_eq!(*host.sleeps.borrow(), Vec::<u64>::new());
    }

    #[test]
    fn browser_call_abort_during_launch_stops_polling() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = FakeHost::new();
        let signal = AbortSignal::new();
        let flag = signal.clone();
        host.on_sleep = Some(Box::new(move |_host| flag.abort()));
        let http = FakeHttp::new();
        let err = browser_call(
            &host,
            &http,
            dir.path(),
            &request("open"),
            Some(&signal),
            &BrowserCallOptions::default(),
        )
        .unwrap_err();
        assert_eq!(err, "aborted");
        assert_eq!(*host.sleeps.borrow(), vec![START_POLL_MS]);
    }

    #[test]
    fn browser_call_drops_cached_executable_on_chrome_start_failure() {
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("browser");
        write_endpoint(dir.path(), 1, 41234, TOKEN_A).unwrap();
        let host = FakeHost::new();
        let http = FakeHttp::new();
        http.healthy.borrow_mut().push(endpoint());
        http.push_reply(err_json(400, "Chrome failed to start: boom"));
        let err = browser_call(
            &host,
            &http,
            dir.path(),
            &request("open"),
            None,
            &BrowserCallOptions {
                settings: Some(settings.clone()),
            },
        )
        .unwrap_err();
        assert_eq!(err, "Chrome failed to start: boom");
        assert_eq!(*host.forget_calls.borrow(), vec![settings]);
    }

    #[test]
    fn browser_call_keeps_cache_on_other_errors_and_falls_back_to_status() {
        let dir = tempfile::tempdir().unwrap();
        write_endpoint(dir.path(), 1, 41234, TOKEN_A).unwrap();
        let host = FakeHost::new();
        let http = FakeHttp::new();
        http.healthy.borrow_mut().push(endpoint());
        http.push_reply(Ok(HttpReply {
            ok: false,
            status: 500,
            text: "{}".into(),
        }));
        let err = browser_call(
            &host,
            &http,
            dir.path(),
            &request("read"),
            None,
            &BrowserCallOptions::default(),
        )
        .unwrap_err();
        assert_eq!(err, "Browser worker returned 500");
        assert!(host.forget_calls.borrow().is_empty());
        http.push_reply(err_json(400, "element not found"));
        let err = browser_call(
            &host,
            &http,
            dir.path(),
            &request("read"),
            None,
            &BrowserCallOptions::default(),
        )
        .unwrap_err();
        assert_eq!(err, "element not found");
        assert!(host.forget_calls.borrow().is_empty());
    }

    #[test]
    fn browser_call_never_retries_a_transport_failure() {
        let dir = tempfile::tempdir().unwrap();
        write_endpoint(dir.path(), 1, 41234, TOKEN_A).unwrap();
        let host = FakeHost::new();
        let http = FakeHttp::new();
        http.healthy.borrow_mut().push(endpoint());
        http.push_reply(Err("connection reset".into()));
        let err = browser_call(
            &host,
            &http,
            dir.path(),
            &request("click"),
            None,
            &BrowserCallOptions::default(),
        )
        .unwrap_err();
        assert_eq!(err, "connection reset");
        assert_eq!(http.requests.borrow().len(), 1);
    }

    #[test]
    fn browser_call_stop_posts_shutdown_and_waits_for_worker_exit() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        write_endpoint(dir.path(), 1, 41234, TOKEN_A).unwrap();
        let host = FakeHost::new();
        let mut http = FakeHttp::new();
        http.healthy.borrow_mut().push(endpoint());
        http.push_reply(ok_json(json!({ "result": { "stopped": true } })));
        let gone_root = root.clone();
        http.on_request = Some(Box::new(move |http, _endpoint, path| {
            assert_eq!(path, SHUTDOWN_PATH);
            // The old worker removed its endpoint and stopped serving before exiting.
            http.healthy.borrow_mut().clear();
            write_endpoint(&gone_root, 2, 41235, TOKEN_B).unwrap();
        }));
        let result = browser_call(
            &host,
            &http,
            &root,
            &request("stop"),
            None,
            &BrowserCallOptions::default(),
        )
        .unwrap();
        assert_eq!(result, json!({ "stopped": true }));
        // New token + not healthy + lock free on the first poll.
        assert!(http.health_calls.get() >= 1);
        assert_eq!(host.lock_calls.get(), 1);
        assert_eq!(*host.sleeps.borrow(), Vec::<u64>::new());
    }

    #[test]
    fn worker_gone_fails_when_old_worker_keeps_serving() {
        let dir = tempfile::tempdir().unwrap();
        write_endpoint(dir.path(), 1, 41234, TOKEN_A).unwrap();
        let host = FakeHost::new();
        let http = FakeHttp::new();
        http.healthy.borrow_mut().push(endpoint());
        let err = worker_gone(&host, &http, dir.path(), &endpoint()).unwrap_err();
        assert_eq!(
            err,
            format!(
                "Browser worker did not exit within 10s; see {}",
                dir.path().join("worker.log").display()
            )
        );
        assert!(host
            .sleeps
            .borrow()
            .iter()
            .all(|ms| *ms == WORKER_GONE_POLL_MS));
        assert_eq!(host.lock_calls.get(), 0);
    }

    #[test]
    fn worker_gone_waits_for_lock_release() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        // Endpoint already belongs to a new worker; only the lock gate delays.
        write_endpoint(&root, 2, 41235, TOKEN_B).unwrap();
        let host = FakeHost::new();
        host.lock_free.set(false);
        let http = FakeHttp::new();
        let err = worker_gone(&host, &http, &root, &endpoint()).unwrap_err();
        assert_eq!(
            err,
            format!(
                "Browser worker did not exit within 10s; see {}",
                root.join("worker.log").display()
            )
        );
        assert!(host.lock_calls.get() > 0);
        assert!(host
            .sleeps
            .borrow()
            .iter()
            .all(|ms| *ms == WORKER_GONE_POLL_MS));
    }

    #[test]
    fn worker_gone_returns_once_lock_is_free() {
        let dir = tempfile::tempdir().unwrap();
        write_endpoint(dir.path(), 2, 41235, TOKEN_B).unwrap();
        let host = FakeHost::new();
        let http = FakeHttp::new();
        worker_gone(&host, &http, dir.path(), &endpoint()).unwrap();
        assert_eq!(host.lock_calls.get(), 1);
        assert_eq!(http.health_calls.get(), 1);
        assert!(host.sleeps.borrow().is_empty());
    }

    #[test]
    fn browser_call_mkdirs_root_0700_on_launch() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("browser-root");
        let mut host = FakeHost::new();
        host.spawn_error = Some("stop here".into());
        let http = FakeHttp::new();
        let _ = browser_call(
            &host,
            &http,
            &root,
            &request("open"),
            None,
            &BrowserCallOptions::default(),
        );
        assert!(root.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&root).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }
    }

    fn state() -> DaemonState {
        DaemonState::new(TOKEN_A, BROWSER_IDLE_MS, 1_000)
    }

    #[test]
    fn route_forbids_origin_header_and_bad_authorization_first() {
        let mut s = state();
        let auth = format!("Bearer {TOKEN_A}");
        assert_eq!(
            s.route("GET", HEALTH_PATH, true, Some(&auth), 1_000),
            Route::Forbidden
        );
        assert_eq!(
            s.route("GET", HEALTH_PATH, false, Some("Bearer wrong"), 1_000),
            Route::Forbidden
        );
        assert_eq!(
            s.route("GET", HEALTH_PATH, false, None, 1_000),
            Route::Forbidden
        );
        // Auth is checked even for unknown paths.
        assert_eq!(
            s.route("GET", "/nope", false, None, 1_000),
            Route::Forbidden
        );
        assert_eq!(s.pending, 0);
        assert!(!s.closing);
    }

    #[test]
    fn route_health_and_not_found() {
        let mut s = state();
        let auth = format!("Bearer {TOKEN_A}");
        assert_eq!(
            s.route("GET", HEALTH_PATH, false, Some(&auth), 1_000),
            Route::Health
        );
        assert_eq!(
            s.route("POST", HEALTH_PATH, false, Some(&auth), 1_000),
            Route::NotFound
        );
        assert_eq!(
            s.route("POST", "/nope", false, Some(&auth), 1_000),
            Route::NotFound
        );
        assert_eq!(
            s.route("GET", CALL_PATH, false, Some(&auth), 1_000),
            Route::NotFound
        );
    }

    #[test]
    fn route_shutdown_closes_and_reports_whether_calls_are_pending() {
        let mut s = state();
        let auth = format!("Bearer {TOKEN_A}");
        assert_eq!(
            s.route("POST", SHUTDOWN_PATH, false, Some(&auth), 1_000),
            Route::Shutdown { close_all: false }
        );
        assert!(s.closing);
        assert_eq!(s.pending, 0);

        let mut s = state();
        assert_eq!(
            s.route("POST", CALL_PATH, false, Some(&auth), 1_000),
            Route::Call
        );
        assert_eq!(s.pending, 1);
        assert_eq!(
            s.route("POST", SHUTDOWN_PATH, false, Some(&auth), 1_000),
            Route::Shutdown { close_all: true }
        );
        assert_eq!(s.pending, 1);
    }

    #[test]
    fn route_call_takes_single_slot_and_rejects_busy_or_closing() {
        let mut s = state();
        let auth = format!("Bearer {TOKEN_A}");
        assert_eq!(
            s.route("POST", CALL_PATH, false, Some(&auth), 5_000),
            Route::Call
        );
        assert_eq!(s.pending, 1);
        assert_eq!(s.last_use_ms, 5_000);
        assert_eq!(
            s.route("POST", CALL_PATH, false, Some(&auth), 5_100),
            Route::Busy
        );
        assert_eq!(s.pending, 1);
        assert_eq!(s.last_use_ms, 5_000);

        // A successful non-stop call frees the slot again.
        let (reply, finish) = s.finish_call(
            CallOutcome::Ok {
                result: None,
                request_stop: false,
            },
            6_000,
        );
        assert!(!finish);
        assert!(matches!(reply, CallReply::Ok(None)));
        assert_eq!(s.pending, 0);
        assert_eq!(s.last_use_ms, 6_000);
        assert!(!s.closing);
        assert_eq!(
            s.route("POST", CALL_PATH, false, Some(&auth), 6_100),
            Route::Call
        );

        // Closing rejects further calls with busy.
        s.closing = true;
        assert_eq!(
            s.route("POST", CALL_PATH, false, Some(&auth), 6_200),
            Route::Busy
        );
    }

    #[test]
    fn finish_call_closes_on_stop_or_chrome_gone() {
        let auth = format!("Bearer {TOKEN_A}");
        let mut s = state();
        s.route("POST", CALL_PATH, false, Some(&auth), 1_000);
        let (reply, finish) = s.finish_call(
            CallOutcome::Ok {
                result: Some(json!({ "tab": 1 })),
                request_stop: true,
            },
            2_000,
        );
        assert!(finish);
        assert!(s.closing);
        assert_eq!(s.pending, 0);
        assert!(matches!(reply, CallReply::Ok(Some(_))));

        let mut s = state();
        s.route("POST", CALL_PATH, false, Some(&auth), 1_000);
        let (reply, finish) = s.finish_call(
            CallOutcome::Err {
                error: "Chrome exited".into(),
                chrome_gone: true,
            },
            2_000,
        );
        assert!(finish);
        assert!(s.closing);
        assert_eq!(s.pending, 0);
        match reply {
            CallReply::Error(message) => assert_eq!(message, "Chrome exited"),
            _ => panic!("expected error reply"),
        }

        let mut s = state();
        s.route("POST", CALL_PATH, false, Some(&auth), 1_000);
        let (reply, finish) = s.finish_call(
            CallOutcome::Err {
                error: "element not found".into(),
                chrome_gone: false,
            },
            2_000,
        );
        assert!(!finish);
        assert!(!s.closing);
        assert!(matches!(reply, CallReply::Error(_)));
    }

    #[test]
    fn idle_expired_needs_no_pending_and_strictly_past_window() {
        let mut s = state();
        assert!(!s.idle_expired(1_000 + BROWSER_IDLE_MS));
        assert!(s.idle_expired(1_000 + BROWSER_IDLE_MS + 1));
        s.last_use_ms = 10_000;
        assert!(!s.idle_expired(10_000 + BROWSER_IDLE_MS));
        s.pending = 1;
        assert!(!s.idle_expired(999_999));
        assert_eq!(idle_tick_ms(BROWSER_IDLE_MS), IDLE_TICK_MAX_MS);
        assert_eq!(idle_tick_ms(250), 250);
        assert_eq!(idle_tick_ms(0), 0);
    }

    #[test]
    fn route_responses_match_the_wire_shape() {
        assert_eq!(
            route_response(&Route::Forbidden),
            Some(HttpResponse {
                status: 403,
                body: "Forbidden".into()
            })
        );
        assert_eq!(
            route_response(&Route::Health),
            Some(HttpResponse {
                status: 200,
                body: "phantombot-browser".into()
            })
        );
        assert_eq!(
            route_response(&Route::NotFound),
            Some(HttpResponse {
                status: 404,
                body: "Not found".into()
            })
        );
        assert_eq!(
            route_response(&Route::Busy),
            Some(HttpResponse {
                status: 409,
                body: json!({ "error": BUSY_MESSAGE }).to_string()
            })
        );
        assert_eq!(
            route_response(&Route::Shutdown { close_all: true }),
            Some(HttpResponse {
                status: 200,
                body: r#"{"result":{"stopped":true}}"#.into()
            })
        );
        assert_eq!(route_response(&Route::Call), None);
    }

    #[test]
    fn call_responses_match_response_json() {
        assert_eq!(
            call_response(&CallReply::Ok(Some(json!({ "ok": true })))),
            HttpResponse {
                status: 200,
                body: r#"{"result":{"ok":true}}"#.into()
            }
        );
        // `{ result: undefined }` serialises to `{}` in JS.
        assert_eq!(
            call_response(&CallReply::Ok(None)),
            HttpResponse {
                status: 200,
                body: "{}".into()
            }
        );
        assert_eq!(
            call_response(&CallReply::Error("element not found".into())),
            HttpResponse {
                status: 400,
                body: r#"{"error":"element not found"}"#.into()
            }
        );
    }
}

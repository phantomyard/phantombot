//! The browser worker process and the live host behind `browserCall`
//! (`runBrowserDaemon` and the process half of `src/browser/daemon.ts`), R7.
//!
//! `phantombot __browser <root>` owns one Chrome profile. It serves the
//! authenticated loopback protocol of [`crate::browser_daemon`], runs one
//! operation at a time on its main thread (the tabs live there) and exits when
//! stopped, idle for five minutes, or left without a Chrome.

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::Value;

use crate::browser_broker::{BrowserBrokerHost, TurnBrowser};
use crate::browser_chrome::{fallback_executable, ChromeSlot, LiveSessionHost};
use crate::browser_daemon::{
    browser_call, call_response, endpoint_path, idle_tick_ms, route_response, token_from_uuids,
    write_endpoint, BrowserCallOptions, BrowserDaemonHost, CallOutcome, DaemonHttp, DaemonState,
    Endpoint, HttpReply, HttpResponse, ReqwestHttp, Route, MAX_REQUEST_BODY_SIZE,
    SHUTDOWN_DELAY_MS,
};
use crate::browser_discovery::{
    browser_child_env, forget_detected, resolve_browser_executable, LiveProbe, SystemHost,
};
use crate::browser_session::{validate_request, BrowserSessions};
use crate::memory::store::random_uuid;
use crate::run_lock::acquire_run_lock;
use crate::turn::harness::AbortSignal;

/// Largest request head the worker reads.
const MAX_HEAD: usize = 16 * 1024;
/// A connection that sends nothing is dropped after this.
const READ_TIMEOUT: Duration = Duration::from_secs(10);
/// How often a waiting caller looks at its abort signal.
const ABORT_POLL: Duration = Duration::from_millis(50);

/// Set by SIGTERM/SIGINT.
static TERMINATED: AtomicBool = AtomicBool::new(false);

enum Job {
    Call(Value, Sender<CallOutcome>),
    Shutdown(Sender<()>),
    Finish,
}

struct Server {
    state: Mutex<DaemonState>,
    jobs: Mutex<Sender<Job>>,
    slot: Arc<ChromeSlot>,
    stopped: AtomicBool,
}

impl Server {
    fn state(&self) -> MutexGuard<'_, DaemonState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn job(&self, job: Job) {
        let _ = self
            .jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(job);
    }

    /// `setTimeout(finish, 25)`: let the reply reach the caller first.
    fn finish_soon(self: &Arc<Self>) {
        let server = Arc::clone(self);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(SHUTDOWN_DELAY_MS));
            server.job(Job::Finish);
        });
    }

    /// The worker is leaving: refuse new calls and end the one in flight.
    fn end(&self) {
        self.state().closing = true;
        self.job(Job::Finish);
        if self.state().pending > 0 {
            self.slot.end();
        }
    }

    fn respond(self: &Arc<Self>, request: &HttpRequest) -> HttpResponse {
        let route = self.state().route(
            &request.method,
            &request.path,
            request.has_origin,
            request.authorization.as_deref(),
            now(),
        );
        if let Some(response) = route_response(&route) {
            if let Route::Shutdown { close_all } = route {
                if close_all {
                    self.slot.end();
                } else {
                    let (done, wait) = mpsc::channel();
                    self.job(Job::Shutdown(done));
                    let _ = wait.recv();
                }
                self.finish_soon();
            }
            return response;
        }
        let outcome = match serde_json::from_slice(&request.body) {
            Ok(body) => {
                let (done, wait) = mpsc::channel();
                self.job(Job::Call(body, done));
                wait.recv().unwrap_or(CallOutcome::Err {
                    error: "Browser worker is closing".into(),
                    chrome_gone: true,
                })
            }
            Err(_) => CallOutcome::Err {
                error: "Failed to parse JSON".into(),
                chrome_gone: false,
            },
        };
        let (reply, finish) = self.state().finish_call(outcome, now());
        if finish {
            self.finish_soon();
        }
        call_response(&reply)
    }
}

fn now() -> u64 {
    crate::js::now_ms() as u64
}

struct HttpRequest {
    method: String,
    path: String,
    has_origin: bool,
    authorization: Option<String>,
    body: Vec<u8>,
}

/// One HTTP/1.1 request, or the status that refuses it.
fn read_request(stream: &mut impl Read) -> Result<HttpRequest, u16> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        if buf.len() > MAX_HEAD {
            return Err(431);
        }
        match stream.read(&mut chunk) {
            Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
            _ => return Err(400),
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or("").split(' ');
    let (method, target) = (first.next().unwrap_or(""), first.next().unwrap_or(""));
    let mut request = HttpRequest {
        method: method.to_string(),
        path: target.split('?').next().unwrap_or("").to_string(),
        has_origin: false,
        authorization: None,
        body: buf.split_off(head_end + 4),
    };
    let mut length = 0usize;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        match name.to_ascii_lowercase().as_str() {
            "origin" => request.has_origin = true,
            "authorization" => request.authorization = Some(value.trim().to_string()),
            "content-length" => length = value.trim().parse().map_err(|_| 400u16)?,
            "transfer-encoding" => return Err(411),
            _ => {}
        }
    }
    if length > MAX_REQUEST_BODY_SIZE {
        return Err(413);
    }
    while request.body.len() < length {
        match stream.read(&mut chunk) {
            Ok(n) if n > 0 => request.body.extend_from_slice(&chunk[..n]),
            _ => return Err(400),
        }
    }
    request.body.truncate(length);
    Ok(request)
}

fn write_reply(stream: &mut impl Write, response: &HttpResponse) {
    let kind = if response.body.starts_with('{') {
        "application/json;charset=utf-8"
    } else {
        "text/plain;charset=utf-8"
    };
    let reason = if response.status == 200 {
        "OK"
    } else {
        "Error"
    };
    let _ = write!(
        stream,
        "HTTP/1.1 {} {reason}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        response.status,
        response.body.len(),
        response.body
    );
    let _ = stream.flush();
}

fn serve_connection(server: &Arc<Server>, mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
    let response = match read_request(&mut stream) {
        Ok(request) => server.respond(&request),
        Err(status) => HttpResponse {
            status,
            body: String::new(),
        },
    };
    write_reply(&mut stream, &response);
}

/// `runBrowserDaemon(root, idleMs)`: serve until stopped or idle. Returns at
/// once when another worker already owns `root`.
pub fn run_browser_daemon(
    root: &Path,
    idle_ms: u64,
    executable: Option<String>,
) -> Result<(), String> {
    create_private_dir(root)?;
    let Ok(lock) = acquire_run_lock(&root.join("worker.lock")) else {
        return Ok(()); // Another simultaneous starter won.
    };
    let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|e| e.to_string())?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let token = token_from_uuids(&random_uuid(), &random_uuid());
    let slot = ChromeSlot::new(executable);
    let (jobs, queue) = mpsc::channel();
    let server = Arc::new(Server {
        state: Mutex::new(DaemonState::new(token.clone(), idle_ms, now())),
        jobs: Mutex::new(jobs),
        slot: Arc::clone(&slot),
        stopped: AtomicBool::new(false),
    });

    let accepting = Arc::clone(&server);
    let accept = std::thread::spawn(move || {
        for stream in listener.incoming() {
            if accepting.stopped.load(Ordering::SeqCst) {
                break;
            }
            if let Ok(stream) = stream {
                let server = Arc::clone(&accepting);
                std::thread::spawn(move || serve_connection(&server, stream));
            }
        }
    });

    let watching = Arc::clone(&server);
    std::thread::spawn(move || {
        while !watching.stopped.load(Ordering::SeqCst) {
            if TERMINATED.load(Ordering::SeqCst) {
                return watching.end();
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    });

    let mut sessions = BrowserSessions::new(root.to_path_buf());
    let mut host = LiveSessionHost::new(Arc::clone(&slot));
    let published = write_endpoint(root, std::process::id(), port, &token);
    if published.is_ok() {
        let tick = Duration::from_millis(idle_tick_ms(idle_ms).max(1));
        loop {
            match queue.recv_timeout(tick) {
                Ok(Job::Call(request, done)) => {
                    let stop = request["action"] == "stop";
                    let outcome = match sessions.execute(&mut host, &request) {
                        Ok(result) => CallOutcome::Ok {
                            result: Some(result),
                            request_stop: stop,
                        },
                        // A worker without a browser exits; the next call
                        // starts a fresh one.
                        Err(error) => CallOutcome::Err {
                            error,
                            chrome_gone: sessions.chrome_gone,
                        },
                    };
                    let _ = done.send(outcome);
                }
                Ok(Job::Shutdown(done)) => {
                    sessions.shutdown(&mut host);
                    let _ = done.send(());
                }
                Ok(Job::Finish) | Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {
                    let mut state = server.state();
                    if state.idle_expired(now()) {
                        state.closing = true;
                        break;
                    }
                }
            }
        }
    }
    server.state().closing = true;
    sessions.shutdown(&mut host);
    slot.end();
    // Dropping the queue answers a call that lost the race with the exit.
    drop(queue);
    server.stopped.store(true, Ordering::SeqCst);
    let _ = TcpStream::connect(("127.0.0.1", port));
    let _ = accept.join();
    let _ = std::fs::remove_file(endpoint_path(root));
    drop(lock);
    published.map_err(|e| e.to_string())
}

#[cfg(unix)]
fn watch_signals() {
    extern "C" fn terminated(_: libc::c_int) {
        TERMINATED.store(true, Ordering::SeqCst);
    }
    let handler = terminated as extern "C" fn(libc::c_int) as libc::sighandler_t;
    // SAFETY: the handler only stores to an atomic.
    unsafe {
        libc::signal(libc::SIGTERM, handler);
        libc::signal(libc::SIGINT, handler);
    }
}
#[cfg(not(unix))]
fn watch_signals() {}

/// `phantombot __browser <root>`: no config, vault or persona store is read.
pub fn browser_main(args: &[String]) -> i32 {
    let Some(root) = args.first().filter(|r| !r.is_empty()) else {
        eprintln!("usage: phantombot __browser <root>");
        return 2;
    };
    watch_signals();
    let executable = std::env::var("BUN_CHROME_PATH")
        .ok()
        .filter(|p| !p.is_empty())
        .or_else(|| fallback_executable(&SystemHost::new()));
    match run_browser_daemon(
        Path::new(root),
        crate::browser_daemon::BROWSER_IDLE_MS,
        executable,
    ) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("{error}");
            1
        }
    }
}

/// `phantombot __browser_probe <executable> <dir>`.
pub fn browser_probe_main(args: &[String]) -> i32 {
    let [executable, dir, ..] = args else {
        eprintln!("usage: phantombot __browser_probe <executable> <dir>");
        return 2;
    };
    match crate::browser_chrome::run_browser_probe(executable, dir) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("{error}");
            1
        }
    }
}

fn create_private_dir(path: &Path) -> Result<(), String> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path).map_err(|e| e.to_string())
}

/// The process half of `browserCall`: this binary is the worker.
pub struct LiveDaemonHost;

impl BrowserDaemonHost for LiveDaemonHost {
    fn resolve_executable(&self, settings: &Path, root: &Path) -> Result<Option<String>, String> {
        let resolved = resolve_browser_executable(
            &settings.to_string_lossy(),
            &root.to_string_lossy(),
            &SystemHost::new(),
            &LiveProbe,
        )?;
        Ok(resolved.path)
    }

    fn browser_child_env(&self) -> Vec<(String, String)> {
        browser_child_env(&std::env::vars().collect::<HashMap<_, _>>())
    }

    fn is_compiled_binary(&self) -> bool {
        true
    }

    fn index_script(&self) -> PathBuf {
        PathBuf::new()
    }

    fn spawn_worker(
        &self,
        args: &[String],
        env: &[(String, String)],
        log_path: &Path,
    ) -> Result<(), String> {
        let mut options = OpenOptions::new();
        options.create(true).write(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let log = options.open(log_path).map_err(|e| e.to_string())?;
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let mut command = Command::new(exe);
        command
            .args(args)
            .env_clear()
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log);
        // `detached`: the worker outlives this command.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // SAFETY: setsid is async-signal-safe.
            unsafe {
                command.pre_exec(|| {
                    if libc::setsid() < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
            crate::detached_stdio::keep_own_stdio_from_children();
        }
        let mut child = command.spawn().map_err(|e| e.to_string())?;
        // A long-lived caller (a turn's broker) must not keep it as a zombie.
        std::thread::spawn(move || child.wait());
        Ok(())
    }

    fn forget_detected(&self, settings: &Path) -> Result<(), String> {
        forget_detected(&settings.to_string_lossy())
    }

    fn probe_lock(&self, path: &Path) -> bool {
        acquire_run_lock(path).is_ok()
    }

    fn now_ms(&self) -> u64 {
        now()
    }

    fn sleep_ms(&self, ms: u64) {
        std::thread::sleep(Duration::from_millis(ms));
    }

    fn validate_request(&self, request: &Value) -> Result<(), String> {
        validate_request(request).map(|_| ())
    }
}

/// [`ReqwestHttp`] that stops waiting when `signal` aborts (the TS
/// `AbortSignal.any([signal, timeout])`).
struct AbortableHttp(AbortSignal);

impl DaemonHttp for AbortableHttp {
    fn health(&self, endpoint: &Endpoint) -> bool {
        ReqwestHttp.health(endpoint)
    }

    fn request(
        &self,
        endpoint: &Endpoint,
        path: &str,
        body: &str,
        timeout_ms: u64,
    ) -> Result<HttpReply, String> {
        let (endpoint, path, body) = (endpoint.clone(), path.to_string(), body.to_string());
        let (done, wait) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(ReqwestHttp.request(&endpoint, &path, &body, timeout_ms));
        });
        loop {
            match wait.recv_timeout(ABORT_POLL) {
                Ok(reply) => return reply,
                Err(RecvTimeoutError::Disconnected) => return Err("request failed".into()),
                Err(RecvTimeoutError::Timeout) if self.0.is_aborted() => {
                    return Err("aborted".into())
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

/// `browserCall(root, request, signal, { settings })` on the real worker.
pub fn live_browser_call(
    root: &Path,
    request: &Value,
    signal: Option<&AbortSignal>,
    settings: Option<&Path>,
) -> Result<Value, String> {
    let options = BrowserCallOptions {
        settings: settings.map(Path::to_path_buf),
    };
    match signal {
        Some(s) => browser_call(
            &LiveDaemonHost,
            &AbortableHttp(s.clone()),
            root,
            request,
            signal,
            &options,
        ),
        None => browser_call(&LiveDaemonHost, &ReqwestHttp, root, request, None, &options),
    }
}

/// The live host of an untrusted turn's [`TurnBrowser`].
pub struct LiveBrokerHost {
    signal: AbortSignal,
}

impl BrowserBrokerHost for LiveBrokerHost {
    fn validate_request(&mut self, raw: Value) -> Result<Value, String> {
        validate_request(&raw).map(|_| raw)
    }

    fn browser_call(
        &mut self,
        root: &Path,
        request: &Value,
        settings: Option<&Path>,
    ) -> Result<Value, String> {
        // `close()` omits settings, and the signal: it must still stop the
        // worker after the turn was aborted.
        let signal = settings.map(|_| &self.signal);
        live_browser_call(root, request, signal, settings)
    }

    fn check_aborted(&self) -> Result<(), String> {
        if self.signal.is_aborted() {
            return Err("aborted".into());
        }
        Ok(())
    }

    fn pid(&self) -> u32 {
        std::process::id()
    }

    fn sleep_ms(&mut self, ms: u64) {
        std::thread::sleep(Duration::from_millis(ms));
    }

    fn now_ms(&self) -> f64 {
        crate::js::now_ms()
    }
}

/// The bounded session's browser: `new TurnBrowser(personaDir, workspace,
/// signal, conversation)`.
pub fn live_turn_browser(
    persona_dir: &Path,
    workspace: &Path,
    signal: AbortSignal,
    conversation: Option<String>,
) -> TurnBrowser<LiveBrokerHost> {
    TurnBrowser::new(
        LiveBrokerHost { signal },
        persona_dir,
        workspace,
        conversation,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser_daemon::{read_endpoint, worker_gone, CALL_PATH};

    fn start(root: &Path, idle_ms: u64) -> (std::thread::JoinHandle<Result<(), String>>, Endpoint) {
        let dir = root.to_path_buf();
        let worker = std::thread::spawn(move || run_browser_daemon(&dir, idle_ms, None));
        for _ in 0..500 {
            if let Some(endpoint) = read_endpoint(root) {
                return (worker, endpoint);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("no endpoint");
    }

    fn raw(endpoint: &Endpoint, request: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", endpoint.port)).unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut reply = String::new();
        let _ = stream.read_to_string(&mut reply);
        reply
    }

    #[test]
    fn transport_refuses_strangers_and_bad_requests_and_idle_removes_the_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let (worker, endpoint) = start(dir.path(), 400);
        assert!(ReqwestHttp.health(&endpoint));
        let stranger = Endpoint {
            token: "a".repeat(64),
            ..endpoint.clone()
        };
        assert!(!ReqwestHttp.health(&stranger));
        let refused = ReqwestHttp.request(&stranger, CALL_PATH, "{}", 5_000);
        assert_eq!(refused.unwrap().status, 403);
        let auth = format!("Authorization: Bearer {}", endpoint.token);
        let cross = format!(
            "POST /call HTTP/1.1\r\n{auth}\r\nOrigin: https://evil.example\r\nContent-Length: 2\r\n\r\n{{}}"
        );
        assert!(raw(&endpoint, &cross).starts_with("HTTP/1.1 403 "));
        let huge = format!("POST /call HTTP/1.1\r\n{auth}\r\nContent-Length: 65537\r\n\r\n");
        assert!(raw(&endpoint, &huge).starts_with("HTTP/1.1 413 "));
        for (body, want) in [
            (
                r#"{"action":"open","url":"file:///x"}"#,
                "Only http:// and https://",
            ),
            ("nonsense", "Failed to parse JSON"),
        ] {
            let reply = ReqwestHttp
                .request(&endpoint, CALL_PATH, body, 5_000)
                .unwrap();
            assert_eq!(reply.status, 400);
            assert!(reply.text.contains(want), "{}", reply.text);
        }
        worker.join().unwrap().unwrap();
        assert!(read_endpoint(dir.path()).is_none());
        assert!(LiveDaemonHost.probe_lock(&dir.path().join("worker.lock")));
    }

    #[test]
    fn stop_returns_after_the_worker_is_gone_and_a_second_starter_yields() {
        let dir = tempfile::tempdir().unwrap();
        let (worker, endpoint) = start(dir.path(), 60_000);
        run_browser_daemon(dir.path(), 60_000, None).unwrap();
        assert_eq!(read_endpoint(dir.path()), Some(endpoint.clone()));
        let stop = serde_json::json!({ "action": "stop" });
        let result = live_browser_call(dir.path(), &stop, None, None).unwrap();
        assert_eq!(result["stopped"], true);
        worker_gone(&LiveDaemonHost, &ReqwestHttp, dir.path(), &endpoint).unwrap();
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn a_worker_whose_chrome_cannot_start_reports_it_and_exits() {
        let dir = tempfile::tempdir().unwrap();
        let (worker, _) = start(dir.path(), 60_000);
        let open = serde_json::json!({ "action": "open", "url": "http://127.0.0.1:9/" });
        let error = live_browser_call(dir.path(), &open, None, None).unwrap_err();
        assert!(
            error.starts_with("Chrome failed to start: Failed to spawn"),
            "{error}"
        );
        worker.join().unwrap().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn shutdown_ends_an_operation_in_flight() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("mute-chrome");
        std::fs::write(&exe, "#!/bin/sh\nexec sleep 60\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let root = dir.path().join("root");
        let (at, exe) = (root.clone(), exe.to_string_lossy().into_owned());
        let worker = std::thread::spawn(move || run_browser_daemon(&at, 60_000, Some(exe)));
        while read_endpoint(&root).is_none() {
            std::thread::sleep(Duration::from_millis(5));
        }
        let at = root.clone();
        let started = std::time::Instant::now();
        let open = std::thread::spawn(move || {
            let open = serde_json::json!({ "action": "open", "url": "http://127.0.0.1:9/" });
            // A read below can hold the slot first; then `open` is the busy one.
            loop {
                let result = live_browser_call(&at, &open, None, None);
                if !matches!(&result, Err(e) if e.starts_with("Browser is busy")) {
                    return result;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        // Busy, not queued, once the first call holds the slot.
        let read = serde_json::json!({ "action": "read" });
        loop {
            let error = live_browser_call(&root, &read, None, None).unwrap_err();
            if error.starts_with("Browser is busy") {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let stop = serde_json::json!({ "action": "stop" });
        live_browser_call(&root, &stop, None, None).unwrap();
        assert!(open.join().unwrap().is_err());
        worker.join().unwrap().unwrap();
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn an_aborted_turn_stops_waiting_for_its_browser() {
        let silent = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let endpoint = Endpoint {
            port: silent.local_addr().unwrap().port(),
            token: "a".repeat(64),
        };
        let signal = AbortSignal::new();
        let http = AbortableHttp(signal.clone());
        let call = std::thread::spawn(move || http.request(&endpoint, CALL_PATH, "{}", 30_000));
        signal.abort();
        assert_eq!(call.join().unwrap().unwrap_err(), "aborted");
    }
}

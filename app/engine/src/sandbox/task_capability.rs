//! `createTaskCapability` and `inheritedTaskCancellation`
//! (src/security/taskCancellation.ts, R4): the narrow loopback endpoint a
//! command-backed poller's `ask` child borrows, and the client that
//! re-hydrates it from `PHANTOMBOT_TASK_CAPABILITY`.
//!
//! A forged endpoint can only cancel through itself; it never selects a host
//! row. The server answers only `POST /task` with the per-fire bearer token,
//! serves `{ "kind": "context" }` with the authority's own id and
//! `{ "kind": "cancel", "id": <same id> }` by calling the authority — the
//! persona on every operation must match the authority's.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{json, Value};

use super::session::TaskCancellation;
use crate::tasks::run_tick::{TaskCapability, ENV_TASK_CAPABILITY};
use crate::turn::harness::AbortSignal;

/// `Bun.serve({ maxRequestBodySize: 4096 })`.
pub const MAX_CAPABILITY_BODY: usize = 4096;
/// `AbortSignal.timeout(5000)` on the client's invoke.
pub const CAPABILITY_TIMEOUT_MS: u64 = 5_000;
/// Per-connection read timeout: a client that opens a socket and writes
/// nothing holds a worker thread for at most this long (Bun has no such
/// timeout, but the client already gives up after `CAPABILITY_TIMEOUT_MS`).
const CONNECTION_READ_TIMEOUT: Duration = Duration::from_secs(5);
/// Concurrent connection cap: past this a new socket is closed immediately so
/// a hostile poller cannot spawn unbounded threads.
const MAX_CONCURRENT_CONNECTIONS: usize = 64;

struct ServerState {
    authority: TaskCancellation,
    signal: Option<Arc<AbortSignal>>,
    token: String,
    closed: Arc<AtomicBool>,
}

impl ServerState {
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
    fn is_aborted(&self) -> bool {
        self.is_closed() || self.signal.as_ref().is_some_and(|s| s.is_aborted())
    }
}

/// A running task-capability endpoint: the poller's `ask` child gets its
/// descriptor in `PHANTOMBOT_TASK_CAPABILITY`, and `close` stops the server.
pub struct TaskCapabilityServer {
    descriptor: String,
    closed: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl TaskCapabilityServer {
    /// `createTaskCapability(authority, signal)`: bind on loopback, start
    /// serving `POST /task` with a fresh 32-byte bearer token.
    pub fn start(
        authority: TaskCancellation,
        signal: Option<Arc<AbortSignal>>,
    ) -> Result<Self, String> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|e| e.to_string())?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        let token = random_hex(32);
        let descriptor = json!({
            "url": format!("http://127.0.0.1:{port}/task"),
            "token": token,
        })
        .to_string();
        let closed = Arc::new(AtomicBool::new(false));
        let state = Arc::new(ServerState {
            authority,
            signal,
            token,
            closed: Arc::clone(&closed),
        });
        let thread = thread::Builder::new()
            .name("task-capability".to_string())
            .spawn(crate::engine_scope::inherit_scope(move || {
                serve(listener, &state)
            }))
            .map_err(|e| e.to_string())?;
        Ok(Self {
            descriptor,
            closed,
            thread: Some(thread),
        })
    }

    /// The `PHANTOMBOT_TASK_CAPABILITY` value for the child.
    pub fn descriptor_line(&self) -> &str {
        &self.descriptor
    }

    /// `close()`: refuse every further request and stop the accept loop.
    pub fn shutdown(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl TaskCapability for TaskCapabilityServer {
    fn descriptor(&self) -> String {
        self.descriptor.clone()
    }
    fn close(&mut self) {
        self.shutdown();
    }
}

impl Drop for TaskCapabilityServer {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

fn random_hex(bytes: usize) -> String {
    let mut out = String::with_capacity(bytes * 2);
    for _ in 0..bytes {
        let b: u8 = rand::random();
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Accept loop: `Bun.serve` serves connections CONCURRENTLY, so one idle
/// socket must never wedge the endpoint for later requests — or stall
/// `shutdown()` on the tick fire-completion path (review 4f044e3).
fn serve(listener: TcpListener, state: &Arc<ServerState>) {
    let active = Arc::new(AtomicUsize::new(0));
    while !state.is_closed() {
        match listener.accept() {
            Ok((stream, _)) => {
                if active.fetch_add(1, Ordering::SeqCst) >= MAX_CONCURRENT_CONNECTIONS {
                    active.fetch_sub(1, Ordering::SeqCst);
                    drop(stream);
                    continue;
                }
                let state = Arc::clone(state);
                let conn_active = Arc::clone(&active);
                let spawned = thread::Builder::new()
                    .name("task-capability-conn".to_string())
                    .spawn(crate::engine_scope::inherit_scope(move || {
                        handle_connection(stream, &state);
                        conn_active.fetch_sub(1, Ordering::SeqCst);
                    }));
                if spawned.is_err() {
                    active.fetch_sub(1, Ordering::SeqCst);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => break,
        }
    }
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn handle_connection(mut stream: TcpStream, state: &Arc<ServerState>) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(CONNECTION_READ_TIMEOUT));
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end;
    loop {
        match stream.read(&mut tmp) {
            Ok(0) => return,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
                    header_end = pos + 4;
                    break;
                }
                if buf.len() > 64 * 1024 {
                    let _ = write_response(&mut stream, 413, b"");
                    return;
                }
            }
            Err(_) => return,
        }
    }
    let head = String::from_utf8_lossy(&buf[..header_end - 4]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split(' ');
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    let mut content_length: usize = 0;
    let mut authorization = String::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_ascii_lowercase();
            let value = value.trim();
            if name == "content-length" {
                content_length = value.parse().unwrap_or(usize::MAX);
            } else if name == "authorization" {
                authorization = value.to_string();
            }
        }
    }
    if content_length > MAX_CAPABILITY_BODY {
        // Drain what the client is still sending so the refusal is a clean
        // 413 rather than a reset that can swallow it.
        let mut remaining = content_length.saturating_sub(buf.len() - header_end);
        let mut drained = 0usize;
        while remaining > 0 && drained < 64 * 1024 {
            match stream.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => {
                    remaining -= n.min(remaining);
                    drained += n;
                }
                Err(_) => break,
            }
        }
        let _ = write_response(&mut stream, 413, b"");
        return;
    }
    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => body.extend_from_slice(&tmp[..n]),
            Err(_) => return,
        }
    }
    body.truncate(content_length);

    let expected = format!("Bearer {}", state.token);
    let authorized = !state.is_aborted()
        && ct_eq(authorization.as_bytes(), expected.as_bytes())
        && method == "POST"
        && target == "/task";
    if !authorized {
        let _ = write_response(&mut stream, 403, b"");
        return;
    }

    let refused = json!({ "error": "task capability refused" }).to_string();
    let parsed: Result<Value, _> = serde_json::from_slice(&body);
    let response = (|| -> Result<String, ()> {
        let op = parsed.map_err(|_| ())?;
        if state.is_aborted() {
            return Err(());
        }
        let persona = op.get("persona").and_then(Value::as_str);
        if persona != Some(state.authority.persona.as_str()) {
            return Err(());
        }
        match op.get("kind").and_then(Value::as_str) {
            Some("context") => Ok(json!({ "id": state.authority.id }).to_string()),
            Some("cancel") => {
                let id_ok = op
                    .get("id")
                    .and_then(Value::as_f64)
                    .is_some_and(|n| n.fract() == 0.0)
                    && op.get("id").and_then(Value::as_i64) == Some(state.authority.id);
                if !id_ok {
                    return Err(());
                }
                let result = (state.authority.cancel)().map_err(|_| ())?;
                Ok(json!({ "result": result }).to_string())
            }
            _ => Err(()),
        }
    })();
    match response {
        Ok(payload) => {
            let _ = write_response(&mut stream, 200, payload.as_bytes());
        }
        Err(()) => {
            let _ = write_response(&mut stream, 409, refused.as_bytes());
        }
    }
}

fn write_response(stream: &mut TcpStream, status: u16, body: &[u8]) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        403 => "Forbidden",
        409 => "Conflict",
        413 => "Payload Too Large",
        _ => "Error",
    };
    let content_type = if body.is_empty() {
        String::new()
    } else {
        "Content-Type: application/json\r\n".to_string()
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\n{content_type}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

// ── client ───────────────────────────────────────────────────────────────

/// Whether `url` is an `http://127.0.0.1:<port>/task` endpoint
/// (`url.protocol === "http:" && url.hostname === "127.0.0.1" &&
/// url.pathname === "/task"`).
fn is_loopback_task_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://127.0.0.1:") else {
        return false;
    };
    let Some((port, path)) = rest.split_once('/') else {
        return false;
    };
    path == "task"
        && !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok()
}

/// `/^[a-f0-9]{64}$/`.
fn is_hex64(token: &str) -> bool {
    token.len() == 64
        && token
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// One authenticated `POST /task` call; `Err` when the call failed or
/// answered a non-2xx status.
fn invoke(
    url: &str,
    token: &str,
    operation: &Value,
    signal: Option<&AbortSignal>,
) -> Result<Value, ()> {
    if signal.is_some_and(|s| s.is_aborted()) {
        return Err(());
    }
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| ())?;
    rt.block_on(async {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(CAPABILITY_TIMEOUT_MS))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .map_err(|_| ())?;
        let res = client
            .post(url)
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json")
            .body(operation.to_string())
            .send()
            .await
            .map_err(|_| ())?;
        if !res.status().is_success() {
            return Err(());
        }
        if signal.is_some_and(|s| s.is_aborted()) {
            return Err(());
        }
        let body = res.bytes().await.map_err(|_| ())?;
        serde_json::from_slice::<Value>(&body).map_err(|_| ())
    })
}

/// `inheritedTaskCancellation(persona, signal, env)` reading the process
/// environment. `None` when there is no capability, the descriptor is
/// malformed or the endpoint does not answer its context call.
pub fn inherited_task_cancellation(
    persona: &str,
    signal: Option<Arc<AbortSignal>>,
) -> Option<TaskCancellation> {
    inherited_task_cancellation_from(persona, signal, |name| std::env::var(name).ok())
}

/// As [`inherited_task_cancellation`], with the env lookup injected.
pub fn inherited_task_cancellation_from(
    persona: &str,
    signal: Option<Arc<AbortSignal>>,
    env: impl Fn(&str) -> Option<String>,
) -> Option<TaskCancellation> {
    let raw = env(ENV_TASK_CAPABILITY)?;
    let descriptor: Value = serde_json::from_str(&raw).ok()?;
    let url = descriptor.get("url")?.as_str()?.to_string();
    let token = descriptor.get("token")?.as_str()?.to_string();
    if !is_loopback_task_url(&url) || !is_hex64(&token) {
        return None;
    }
    let persona = persona.to_string();
    let context = invoke(
        &url,
        &token,
        &json!({ "kind": "context", "persona": persona }),
        signal.as_deref(),
    )
    .ok()?;
    let id = context.get("id")?.as_f64()?;
    if id.fract() != 0.0 || !(1.0..=9_007_199_254_740_991.0).contains(&id) {
        return None;
    }
    let id = id as i64;
    let cancel_url = url.clone();
    let cancel_token = token.clone();
    let cancel_persona = persona.clone();
    let cancel_signal = signal.clone();
    Some(TaskCancellation {
        id,
        persona,
        cancel: Arc::new(move || {
            let response = invoke(
                &cancel_url,
                &cancel_token,
                &json!({ "kind": "cancel", "id": id, "persona": cancel_persona }),
                cancel_signal.as_deref(),
            )
            .map_err(|_| "task capability unavailable".to_string())?;
            match response.get("result") {
                Some(Value::String(result)) => Ok(Value::String(result.clone())),
                _ => Err("task cancellation failed".to_string()),
            }
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn authority(
        id: i64,
        persona: &str,
        on_cancel: impl Fn() + Send + Sync + 'static,
    ) -> TaskCancellation {
        TaskCancellation {
            id,
            persona: persona.to_string(),
            cancel: Arc::new(move || {
                on_cancel();
                Ok(Value::String(format!("task {id} cancelled")))
            }),
        }
    }

    fn post_raw(port: u16, raw: &str) -> (u16, String) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.write_all(raw.as_bytes()).unwrap();
        stream.flush().unwrap();
        let mut out = String::new();
        stream.read_to_string(&mut out).unwrap();
        let (head, body) = out.split_once("\r\n\r\n").unwrap();
        let status: u16 = head.split(' ').nth(1).unwrap().parse().unwrap();
        (status, body.to_string())
    }

    fn port_of(descriptor: &str) -> u16 {
        let v: Value = serde_json::from_str(descriptor).unwrap();
        v["url"]
            .as_str()
            .unwrap()
            .trim_start_matches("http://127.0.0.1:")
            .split('/')
            .next()
            .unwrap()
            .parse()
            .unwrap()
    }

    fn request(port: u16, token: &str, method: &str, path: &str, body: &str) -> (u16, String) {
        let raw = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        post_raw(port, &raw)
    }

    #[test]
    fn context_and_cancel_over_http() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancelled);
        let server = TaskCapabilityServer::start(
            authority(7, "omar", move || flag.store(true, Ordering::SeqCst)),
            None,
        )
        .unwrap();
        let descriptor: Value = serde_json::from_str(server.descriptor_line()).unwrap();
        let token = descriptor["token"].as_str().unwrap().to_string();
        assert_eq!(
            descriptor["url"].as_str().unwrap(),
            format!(
                "http://127.0.0.1:{}/task",
                port_of(server.descriptor_line())
            )
        );
        assert!(is_hex64(&token));
        let port = port_of(server.descriptor_line());

        let (status, body) = request(
            port,
            &token,
            "POST",
            "/task",
            r#"{"kind":"context","persona":"omar"}"#,
        );
        assert_eq!(status, 200);
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["id"], 7);

        // Wrong persona is refused and does not cancel.
        let (status, body) = request(
            port,
            &token,
            "POST",
            "/task",
            r#"{"kind":"cancel","id":7,"persona":"kai"}"#,
        );
        assert_eq!(status, 409);
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["error"],
            "task capability refused"
        );
        assert!(!cancelled.load(Ordering::SeqCst));

        // Wrong id is refused.
        let (status, _) = request(
            port,
            &token,
            "POST",
            "/task",
            r#"{"kind":"cancel","id":8,"persona":"omar"}"#,
        );
        assert_eq!(status, 409);
        assert!(!cancelled.load(Ordering::SeqCst));

        // The authority's own task cancels.
        let (status, body) = request(
            port,
            &token,
            "POST",
            "/task",
            r#"{"kind":"cancel","id":7,"persona":"omar"}"#,
        );
        assert_eq!(status, 200);
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["result"], "task 7 cancelled");
        assert!(cancelled.load(Ordering::SeqCst));

        // Unknown kinds and malformed JSON are refused, never a crash.
        let (status, _) = request(
            port,
            &token,
            "POST",
            "/task",
            r#"{"kind":"delete","persona":"omar"}"#,
        );
        assert_eq!(status, 409);
        let (status, body) = request(port, &token, "POST", "/task", "{oops");
        assert_eq!(status, 409);
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["error"],
            "task capability refused"
        );
    }

    #[test]
    fn auth_method_path_and_size_are_gated() {
        let server = TaskCapabilityServer::start(authority(1, "omar", || {}), None).unwrap();
        let descriptor: Value = serde_json::from_str(server.descriptor_line()).unwrap();
        let token = descriptor["token"].as_str().unwrap().to_string();
        let port = port_of(server.descriptor_line());

        let (status, body) = request(
            port,
            "nope",
            "POST",
            "/task",
            r#"{"kind":"context","persona":"omar"}"#,
        );
        assert_eq!((status, body.as_str()), (403, ""));
        let (status, _) = request(port, &token, "GET", "/task", "{}");
        assert_eq!(status, 403);
        let (status, _) = request(port, &token, "POST", "/other", "{}");
        assert_eq!(status, 403);

        // A body past 4096 bytes is refused before parsing.
        let big = format!(
            r#"{{"kind":"context","persona":"omar","pad":"{}"}}"#,
            "x".repeat(5000)
        );
        let (status, _) = request(port, &token, "POST", "/task", &big);
        assert_eq!(status, 413);
    }

    #[test]
    fn an_aborted_signal_closes_the_endpoint() {
        let signal = Arc::new(AbortSignal::new());
        let server =
            TaskCapabilityServer::start(authority(1, "omar", || {}), Some(Arc::clone(&signal)))
                .unwrap();
        let descriptor: Value = serde_json::from_str(server.descriptor_line()).unwrap();
        let token = descriptor["token"].as_str().unwrap().to_string();
        let port = port_of(server.descriptor_line());
        let (status, _) = request(
            port,
            &token,
            "POST",
            "/task",
            r#"{"kind":"context","persona":"omar"}"#,
        );
        assert_eq!(status, 200);
        signal.abort();
        let (status, _) = request(
            port,
            &token,
            "POST",
            "/task",
            r#"{"kind":"context","persona":"omar"}"#,
        );
        assert_eq!(status, 403);
    }

    #[test]
    fn an_idle_connection_does_not_wedge_later_requests() {
        let server = TaskCapabilityServer::start(authority(7, "omar", || {}), None).unwrap();
        let descriptor: Value = serde_json::from_str(server.descriptor_line()).unwrap();
        let token = descriptor["token"].as_str().unwrap().to_string();
        let port = port_of(server.descriptor_line());
        // A socket that connects and writes nothing — no token needed.
        let idle = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let started = std::time::Instant::now();
        let (status, body) = request(
            port,
            &token,
            "POST",
            "/task",
            r#"{"kind":"context","persona":"omar"}"#,
        );
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("\"id\":7"), "{body}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "valid request waited {:?} behind an idle socket",
            started.elapsed()
        );
        drop(idle);
    }

    #[test]
    fn close_is_not_held_by_an_idle_connection() {
        let mut server = TaskCapabilityServer::start(authority(7, "omar", || {}), None).unwrap();
        let port = port_of(server.descriptor_line());
        let _idle = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let started = std::time::Instant::now();
        server.close();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "close waited {:?} on an idle socket",
            started.elapsed()
        );
    }

    #[test]
    fn close_stops_the_endpoint() {
        let mut server = TaskCapabilityServer::start(authority(1, "omar", || {}), None).unwrap();
        let descriptor: Value = serde_json::from_str(server.descriptor_line()).unwrap();
        let token = descriptor["token"].as_str().unwrap().to_string();
        let port = port_of(server.descriptor_line());
        server.shutdown();
        let mut stream = TcpStream::connect(("127.0.0.1", port));
        // Either the connect fails or nothing answers; never a successful response.
        if let Ok(stream) = stream.as_mut() {
            let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
            let _ = stream.write_all(
                format!(
                    "POST /task HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nContent-Length: 0\r\n\r\n"
                )
                .as_bytes(),
            );
            let mut out = String::new();
            let _ = stream.read_to_string(&mut out);
            assert!(out.is_empty());
        }
    }

    #[test]
    fn the_client_round_trips_a_live_endpoint() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancelled);
        let server = TaskCapabilityServer::start(
            authority(12, "omar", move || flag.store(true, Ordering::SeqCst)),
            None,
        )
        .unwrap();
        let descriptor = server.descriptor_line().to_string();
        let env = |name: &str| (name == ENV_TASK_CAPABILITY).then(|| descriptor.clone());
        let auth = inherited_task_cancellation_from("omar", None, env).expect("capability");
        assert_eq!(auth.id, 12);
        assert_eq!(auth.persona, "omar");
        // The wrong persona gets nothing: the context call is refused.
        let descriptor2 = server.descriptor_line().to_string();
        let env2 = |name: &str| (name == ENV_TASK_CAPABILITY).then(|| descriptor2.clone());
        assert!(inherited_task_cancellation_from("kai", None, env2).is_none());
        let out = (auth.cancel)().expect("cancels");
        assert_eq!(out, Value::String("task 12 cancelled".into()));
        assert!(cancelled.load(Ordering::SeqCst));
    }

    #[test]
    fn the_client_refuses_malformed_descriptors() {
        let cases = [
            // No capability at all.
            None,
            // Not JSON.
            Some("not json".to_string()),
            // Wrong scheme.
            Some(r#"{"url":"https://127.0.0.1:1234/task","token":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#.to_string()),
            // Not loopback.
            Some(r#"{"url":"http://10.0.0.1:1234/task","token":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#.to_string()),
            // Wrong path.
            Some(r#"{"url":"http://127.0.0.1:1234/operation","token":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#.to_string()),
            // Short or non-hex token.
            Some(r#"{"url":"http://127.0.0.1:1234/task","token":"abc"}"#.to_string()),
            Some(r#"{"url":"http://127.0.0.1:1234/task","token":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"}"#.to_string()),
            // Nothing listening.
            Some(r#"{"url":"http://127.0.0.1:1/task","token":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#.to_string()),
        ];
        for raw in cases {
            let env = |name: &str| (name == ENV_TASK_CAPABILITY).then(|| raw.clone()).flatten();
            assert!(inherited_task_cancellation_from("omar", None, env).is_none());
        }
    }
}

//! Loopback redirect capture for the MCP OAuth login flow
//! (`src/mcp/loopback.ts`).
//!
//! OAuth 2.1 authorization-code + PKCE needs a `redirect_uri` the auth server
//! sends the user back to with `?code=...`. On a normal desktop that's a
//! localhost port the client owns; we do the same — bind an ephemeral port on
//! 127.0.0.1, hand its URL to the SDK as the redirect_uri, and resolve when the
//! browser hits it. The user opens the authorization URL (in their own browser,
//! routed however they reach this host); the auth server then redirects to this
//! loopback endpoint and we read the code.
//!
//! Headless note: on a headless VPS the user's browser and this listener may be
//! on different machines. Two supported paths (issue #338 open question):
//!   - the operator port-forwards / tunnels the loopback port to their browser, or
//!   - the agent pastes the captured `?code=...` back via `mcp login --code`
//!     (see cli/mcp.ts), which skips the listener entirely.
//!
//! This module implements the listener path; the manual-code path lives in the CLI.
//!
//! Divergence from the TypeScript: TS captures the code into `resolveCode`,
//! which `waitForCode()` only assigns when it is called — a redirect that lands
//! BEFORE `waitForCode()` is lost and the wait then runs to its timeout. Here
//! the outcome is stored in the shared capture state, so an early callback is
//! returned immediately by the wait and never hangs. TS also normalises the
//! request URL through WHATWG `URL`; we split path/query on the raw target.

use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::json;

/// The callback path a caller gets when it does not pick one (`path = "/callback"`).
pub const DEFAULT_CALLBACK_PATH: &str = "/callback";

/// The HTTP body answering a successful callback.
pub const AUTHORIZED_HTML: &str =
    "<html><body><h3>Authorized.</h3><p>You can close this tab and return to phantombot.</p></body></html>";

/// Start a loopback HTTP listener on an ephemeral 127.0.0.1 port. `path` is the
/// callback path (default [`DEFAULT_CALLBACK_PATH`]). The returned `redirect_url`
/// is the full URL to register as `redirect_uri`.
pub fn start_loopback_capture(path: &str) -> Result<LoopbackCapture, String> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|e| e.to_string())?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;

    let redirect_url = format!("http://127.0.0.1:{port}{path}");
    crate::log::info(
        "mcp.oauth.loopback listening",
        &[
            ("host", json!("127.0.0.1")),
            ("port", json!(port)),
            ("path", json!(path)),
        ],
    );

    let state = Arc::new(Mutex::new(CaptureState::default()));
    let wake = Arc::new(Condvar::new());
    let closed = Arc::new(AtomicBool::new(false));

    let thread_path = path.to_string();
    let thread_state = Arc::clone(&state);
    let thread_wake = Arc::clone(&wake);
    let thread_closed = Arc::clone(&closed);
    thread::Builder::new()
        .name("mcp-oauth-loopback".to_string())
        .spawn(move || {
            serve(
                listener,
                &thread_path,
                &thread_state,
                &thread_wake,
                &thread_closed,
            )
        })
        .map_err(|e| e.to_string())?;

    Ok(LoopbackCapture {
        redirect_url,
        port,
        state,
        wake,
        closed,
    })
}

/// The capture listener: a `redirect_url` to register, a wait for the browser
/// hitting it, and a close.
pub struct LoopbackCapture {
    redirect_url: String,
    port: u16,
    state: Arc<Mutex<CaptureState>>,
    wake: Arc<Condvar>,
    closed: Arc<AtomicBool>,
}

#[derive(Default)]
struct CaptureState {
    settled: bool,
    outcome: Option<Result<String, String>>,
}

impl LoopbackCapture {
    /// The redirect_uri to register with the auth server
    /// (e.g. http://127.0.0.1:54321/callback).
    pub fn redirect_url(&self) -> &str {
        &self.redirect_url
    }

    /// The bound ephemeral port.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Resolves with the authorization code once the browser hits the redirect.
    /// Errors on timeout or an `error` query param.
    pub fn wait_for_code(&self, timeout_ms: u64) -> Result<String, String> {
        crate::log::info(
            "mcp.oauth.loopback waiting for redirect",
            &[
                ("timeoutMs", json!(timeout_ms)),
                ("redirectUrl", json!(self.redirect_url)),
            ],
        );
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(outcome) = &guard.outcome {
                return outcome.clone();
            }
            let now = Instant::now();
            if now >= deadline {
                crate::log::warn(
                    "mcp.oauth.loopback timed out waiting for redirect",
                    &[("timeoutMs", json!(timeout_ms))],
                );
                let err = format!("timed out after {timeout_ms}ms waiting for the OAuth redirect");
                guard.settled = true;
                guard.outcome = Some(Err(err.clone()));
                self.wake.notify_all();
                return Err(err);
            }
            let (next, _) = self
                .wake
                .wait_timeout(guard, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            guard = next;
        }
    }

    /// Stop the listener. Idempotent.
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        crate::log::debug(
            "mcp.oauth.loopback listener closed",
            &[("port", json!(self.port))],
        );
    }
}

fn settle(state: &Mutex<CaptureState>, wake: &Condvar, outcome: Result<String, String>) {
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    if !guard.settled {
        guard.settled = true;
        guard.outcome = Some(outcome);
        wake.notify_all();
    }
}

// ── HTTP listener ────────────────────────────────────────────────────────

fn serve(
    listener: TcpListener,
    path: &str,
    state: &Arc<Mutex<CaptureState>>,
    wake: &Arc<Condvar>,
    closed: &Arc<AtomicBool>,
) {
    while !closed.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => handle_connection(stream, path, state, wake),
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => break,
        }
    }
}

fn handle_connection(
    mut stream: TcpStream,
    path: &str,
    state: &Arc<Mutex<CaptureState>>,
    wake: &Arc<Condvar>,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 64 * 1024 {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let Some(target) = request_target(&buf) else {
        let _ = write_response(&mut stream, "400 Bad Request", None, b"bad request");
        return;
    };
    let (pathname, query) = split_request_target(&target);
    // Never log the raw `code`/`error` query values — codes are single-use
    // secrets. Log only presence + path so a failed round-trip is diagnosable.
    crate::log::info(
        "mcp.oauth.loopback request received",
        &[
            ("path", json!(pathname)),
            ("hasCode", json!(query.contains_key("code"))),
            ("hasError", json!(query.contains_key("error"))),
        ],
    );
    if pathname != path {
        crate::log::warn(
            "mcp.oauth.loopback request to unexpected path",
            &[("path", json!(pathname)), ("expected", json!(path))],
        );
        let _ = write_response(&mut stream, "404 Not Found", None, b"not found");
        return;
    }
    // TS tests `if (error)` on the query value, so an empty `?error=` is
    // falsy and falls through to the code check.
    if let Some(error) = query.get("error").filter(|e| !e.is_empty()) {
        crate::log::warn(
            "mcp.oauth.loopback authorization error returned",
            &[("error", json!(error))],
        );
        let body = format!("Authorization failed: {error}");
        let _ = write_response(
            &mut stream,
            "400 Bad Request",
            Some("text/plain"),
            body.as_bytes(),
        );
        settle(state, wake, Err(format!("authorization error: {error}")));
        return;
    }
    // TS tests `if (!code)`: an empty `?code=` is Missing authorization code
    // (400) and leaves the capture open.
    let Some(code) = query.get("code").filter(|c| !c.is_empty()) else {
        crate::log::warn("mcp.oauth.loopback callback missing code", &[]);
        let _ = write_response(
            &mut stream,
            "400 Bad Request",
            Some("text/plain"),
            b"Missing authorization code.",
        );
        return;
    };
    crate::log::info("mcp.oauth.loopback authorization code captured", &[]);
    let _ = write_response(
        &mut stream,
        "200 OK",
        Some("text/html"),
        AUTHORIZED_HTML.as_bytes(),
    );
    settle(state, wake, Ok(code.clone()));
}

fn write_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: Option<&str>,
    body: &[u8],
) -> std::io::Result<()> {
    let mut head = format!("HTTP/1.1 {status}\r\n");
    if let Some(ct) = content_type {
        head.push_str(&format!("Content-Type: {ct}\r\n"));
    }
    head.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    ));
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

/// The request target from the first request line (`GET <target> HTTP/1.1`).
fn request_target(buf: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(buf);
    let line = text.split("\r\n").next()?;
    let mut parts = line.split(' ');
    let _method = parts.next()?;
    let target = parts.next()?;
    if target.is_empty() {
        None
    } else {
        Some(target.to_string())
    }
}

/// Split a request target into its pathname and first-valued query parameters,
/// percent-decoding names and values (`+` as space), like `URL` +
/// `URLSearchParams.get`/`has`.
pub fn split_request_target(target: &str) -> (String, HashMap<String, String>) {
    let mut rest = target;
    if !rest.starts_with('/') {
        if let Some(idx) = rest.find("://") {
            let after = &rest[idx + 3..];
            rest = match after.find('/') {
                Some(slash) => &after[slash..],
                None => "/",
            };
        }
    }
    let (raw_path, raw_query) = match rest.split_once('?') {
        Some((p, q)) => (p, q),
        None => (rest, ""),
    };
    let pathname = if raw_path.is_empty() { "/" } else { raw_path };
    let mut query = HashMap::new();
    for pair in raw_query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        let key = percent_decode(k);
        query.entry(key).or_insert_with(|| percent_decode(v));
    }
    (pathname.to_string(), query)
}

/// Decode `%XX` escapes and `+` the way `URLSearchParams` does. Invalid escapes
/// stay literal; invalid UTF-8 becomes U+FFFD.
pub fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len()
                && hex(bytes[i + 1]).is_some()
                && hex(bytes[i + 2]).is_some() =>
            {
                let hi = hex(bytes[i + 1]).unwrap();
                let lo = hex(bytes[i + 2]).unwrap();
                out.push((hi << 4) | lo);
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http_get(capture: &LoopbackCapture, target: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", capture.port())).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        write!(
            stream,
            "GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut out = String::new();
        let _ = stream.read_to_string(&mut out);
        out
    }

    #[test]
    fn binds_an_ephemeral_port_and_reports_the_redirect_url() {
        let capture = start_loopback_capture(DEFAULT_CALLBACK_PATH).unwrap();
        assert!(capture.port() > 0);
        assert_eq!(
            capture.redirect_url(),
            format!("http://127.0.0.1:{}/callback", capture.port())
        );
        capture.close();
        capture.close(); // idempotent
    }

    #[test]
    fn a_callback_returns_the_code_to_the_waiter() {
        let capture = start_loopback_capture("/callback").unwrap();
        let port = capture.port();
        let waiter = thread::spawn(move || {
            let mut out = String::new();
            let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
            write!(
                stream,
                "GET /callback?code=abc123&state=xyz HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n"
            )
            .unwrap();
            let _ = stream.read_to_string(&mut out);
            out
        });
        let code = capture.wait_for_code(5000).unwrap();
        assert_eq!(code, "abc123");
        let response = waiter.join().unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
        assert!(response.contains("Content-Type: text/html"));
        assert!(response.ends_with(AUTHORIZED_HTML));
        capture.close();
    }

    #[test]
    fn a_code_captured_before_the_wait_is_not_lost() {
        // TS loses this code; the stored outcome hands it back at once.
        let capture = start_loopback_capture(DEFAULT_CALLBACK_PATH).unwrap();
        let response = http_get(&capture, "/callback?code=early");
        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
        assert_eq!(capture.wait_for_code(5000).unwrap(), "early");
        capture.close();
    }

    #[test]
    fn an_error_param_fails_the_wait_and_answers_400() {
        let capture = start_loopback_capture(DEFAULT_CALLBACK_PATH).unwrap();
        let response = http_get(&capture, "/callback?error=access_denied");
        assert!(
            response.starts_with("HTTP/1.1 400 Bad Request"),
            "{response}"
        );
        assert!(response.contains("Content-Type: text/plain"));
        assert!(response.ends_with("Authorization failed: access_denied"));
        assert_eq!(
            capture.wait_for_code(100).unwrap_err(),
            "authorization error: access_denied"
        );
        capture.close();
    }

    #[test]
    fn an_empty_code_param_is_a_400_and_does_not_settle() {
        let capture = start_loopback_capture(DEFAULT_CALLBACK_PATH).unwrap();
        let response = http_get(&capture, "/callback?code=");
        assert!(
            response.starts_with("HTTP/1.1 400 Bad Request"),
            "{response}"
        );
        assert!(response.ends_with("Missing authorization code."));
        // Still open: a later good callback resolves the wait.
        let response = http_get(&capture, "/callback?code=late");
        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
        assert_eq!(capture.wait_for_code(1000).unwrap(), "late");
        capture.close();
    }

    #[test]
    fn an_empty_error_param_is_ignored_and_the_code_still_wins() {
        let capture = start_loopback_capture(DEFAULT_CALLBACK_PATH).unwrap();
        let response = http_get(&capture, "/callback?error=&code=abc");
        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
        assert!(response.ends_with(AUTHORIZED_HTML));
        assert_eq!(capture.wait_for_code(1000).unwrap(), "abc");
        capture.close();
    }

    #[test]
    fn a_missing_code_is_a_400_and_does_not_settle() {
        let capture = start_loopback_capture(DEFAULT_CALLBACK_PATH).unwrap();
        let response = http_get(&capture, "/callback?state=only");
        assert!(
            response.starts_with("HTTP/1.1 400 Bad Request"),
            "{response}"
        );
        assert!(response.ends_with("Missing authorization code."));
        // Still open: a later good callback resolves the wait.
        let response = http_get(&capture, "/callback?code=late");
        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
        assert_eq!(capture.wait_for_code(1000).unwrap(), "late");
        capture.close();
    }

    #[test]
    fn an_unexpected_path_is_404_and_leaves_the_capture_open() {
        let capture = start_loopback_capture(DEFAULT_CALLBACK_PATH).unwrap();
        let response = http_get(&capture, "/other?code=nope");
        assert!(response.starts_with("HTTP/1.1 404 Not Found"), "{response}");
        assert!(response.ends_with("not found"));
        let response = http_get(&capture, "/callback?code=ok");
        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
        assert_eq!(capture.wait_for_code(1000).unwrap(), "ok");
        capture.close();
    }

    #[test]
    fn the_wait_times_out_with_the_ts_message() {
        let capture = start_loopback_capture(DEFAULT_CALLBACK_PATH).unwrap();
        let err = capture.wait_for_code(30).unwrap_err();
        assert_eq!(err, "timed out after 30ms waiting for the OAuth redirect");
        // Settled: a later callback is ignored and the wait returns the error.
        let response = http_get(&capture, "/callback?code=too-late");
        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
        assert_eq!(
            capture.wait_for_code(1000).unwrap_err(),
            "timed out after 30ms waiting for the OAuth redirect"
        );
        capture.close();
    }

    #[test]
    fn a_custom_callback_path_is_honoured() {
        let capture = start_loopback_capture("/oauth/return").unwrap();
        assert!(capture.redirect_url().ends_with("/oauth/return"));
        let response = http_get(&capture, "/oauth/return?code=c");
        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
        assert_eq!(capture.wait_for_code(1000).unwrap(), "c");
        capture.close();
    }

    #[test]
    fn request_targets_split_into_path_and_first_valued_query() {
        let (path, query) = split_request_target("/cb?code=a%20b&code=second&flag&error=");
        assert_eq!(path, "/cb");
        assert_eq!(query.get("code").map(String::as_str), Some("a b"));
        assert_eq!(query.get("error").map(String::as_str), Some(""));
        assert_eq!(query.get("flag").map(String::as_str), Some(""));
        let (path, query) = split_request_target("http://127.0.0.1:9999/cb?code=z");
        assert_eq!(path, "/cb");
        assert_eq!(query.get("code").map(String::as_str), Some("z"));
        let (path, query) = split_request_target("http://127.0.0.1:9999");
        assert_eq!(path, "/");
        assert!(query.is_empty());
        let (path, query) = split_request_target("/cb");
        assert_eq!(path, "/cb");
        assert!(query.is_empty());
        let (path, query) =
            split_request_target("/callback?code=abc&iss=https://accounts.google.com");
        assert_eq!(path, "/callback");
        assert_eq!(query.get("code").map(String::as_str), Some("abc"));
        assert_eq!(
            query.get("iss").map(String::as_str),
            Some("https://accounts.google.com")
        );
        let (path, query) =
            split_request_target("/callback?code=abc&redirect_uri=http://localhost/cb");
        assert_eq!(path, "/callback");
        assert_eq!(query.get("code").map(String::as_str), Some("abc"));
        assert_eq!(
            query.get("redirect_uri").map(String::as_str),
            Some("http://localhost/cb")
        );
    }

    #[test]
    fn percent_decoding_handles_plus_bad_escapes_and_utf8() {
        assert_eq!(percent_decode("a+b"), "a b");
        assert_eq!(percent_decode("%41%42"), "AB");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz"), "%zz");
        assert_eq!(percent_decode("%E2%9C%93"), "✓");
        assert_eq!(percent_decode("%FF"), "\u{FFFD}");
    }

    #[test]
    fn a_raw_malformed_request_still_gets_a_response() {
        let capture = start_loopback_capture(DEFAULT_CALLBACK_PATH).unwrap();
        let mut stream = TcpStream::connect(("127.0.0.1", capture.port())).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        write!(stream, "GARBAGE\r\n\r\n").unwrap();
        let mut out = String::new();
        let _ = stream.read_to_string(&mut out);
        assert!(out.starts_with("HTTP/1.1 400 Bad Request"), "{out}");
        capture.close();
    }
}

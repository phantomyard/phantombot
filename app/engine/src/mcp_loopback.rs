//! Loopback OAuth redirect capture (`src/mcp/loopback.ts`), R6.
//!
//! OAuth 2.1 authorization-code + PKCE needs a `redirect_uri` the auth server
//! sends the user back to with `?code=...`. On a desktop that is a localhost
//! port the client owns: bind an ephemeral port on 127.0.0.1, hand its URL to
//! the SDK as the redirect_uri, and resolve when the browser hits it. The
//! operator port-forwards the loopback port on a headless VPS, or pastes the
//! captured `?code=...` back via `mcp login --code` (the CLI path, which skips
//! this listener entirely).
//!
//! The listener is a plain `std::net::TcpListener` on a background thread —
//! no HTTP framework, no tokio net feature — so the port adds no crates. The
//! raw `code`/`error` query values are never logged (codes are single-use
//! secrets); only presence + path, as in TypeScript.
//!
//! Divergences from TypeScript, noted for parity review:
//! - A `wait_for_code` call after the flow already settled returns the
//!   recorded outcome immediately. TypeScript assigns a fresh
//!   resolve/reject pair to a promise that the settled server callback never
//!   touches again, so a second wait hangs until the timeout check sees
//!   `settled` and never settles it either. No caller waits twice; an
//!   immediate answer is the useful behaviour.
//! - The request target is parsed as `path[?query]` against the same
//!   `http://127.0.0.1` origin, so an absolute-form target
//!   (`GET http://host/callback`) is accepted too; `+` in a query value
//!   decodes to a space and `%XX` is percent-decoded, matching
//!   `URLSearchParams`.
//! - Connections are read once up to the end of the request head and answered
//!   with `Connection: close`; Node's HTTP server keeps connections alive.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::Value;

/// Default callback path (`startLoopbackCapture(path = "/callback")`).
pub const DEFAULT_CALLBACK_PATH: &str = "/callback";

/// A running loopback listener: the redirect_uri to register and the pending
/// authorization code.
pub trait LoopbackCapture {
    /// The redirect_uri to register with the auth server
    /// (e.g. `http://127.0.0.1:54321/callback`).
    fn redirect_url(&self) -> &str;
    /// Resolves with the authorization code once the browser hits the
    /// redirect. Errors on timeout or an `error` query parameter.
    fn wait_for_code(&mut self, timeout_ms: u64) -> Result<String, String>;
    /// Stop the listener. Idempotent.
    fn close(&mut self);
}

#[derive(Default)]
struct Pending {
    settled: bool,
    code: Option<String>,
    error: Option<String>,
}

struct Shared {
    pending: Mutex<Pending>,
    wake: Condvar,
    closed: Mutex<bool>,
}

struct LoopbackListener {
    redirect_url: String,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl LoopbackListener {
    fn shutdown(&mut self) {
        if let Some(handle) = self.thread.take() {
            *self.shared.closed.lock().unwrap() = true;
            handle.join().ok();
        }
    }
}

impl Drop for LoopbackListener {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl LoopbackCapture for LoopbackListener {
    fn redirect_url(&self) -> &str {
        &self.redirect_url
    }

    fn wait_for_code(&mut self, timeout_ms: u64) -> Result<String, String> {
        crate::log::info(
            "mcp.oauth.loopback waiting for redirect",
            &[
                ("timeoutMs", Value::from(timeout_ms)),
                ("redirectUrl", Value::from(self.redirect_url.clone())),
            ],
        );
        let mut pending = self.shared.pending.lock().unwrap();
        if pending.settled {
            return settled_outcome(&pending);
        }
        let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let now = std::time::Instant::now();
            if now >= deadline {
                pending.settled = true;
                crate::log::warn(
                    "mcp.oauth.loopback timed out waiting for redirect",
                    &[("timeoutMs", Value::from(timeout_ms))],
                );
                return Err(format!(
                    "timed out after {}ms waiting for the OAuth redirect",
                    timeout_ms
                ));
            }
            let (guard, _) = self
                .shared
                .wake
                .wait_timeout(pending, deadline - now)
                .unwrap();
            pending = guard;
            if pending.settled {
                return settled_outcome(&pending);
            }
        }
    }

    fn close(&mut self) {
        if self.thread.is_none() {
            return;
        }
        self.shutdown();
        crate::log::debug(
            "mcp.oauth.loopback listener closed",
            &[(
                "port",
                Value::from(port_of(&self.redirect_url).unwrap_or(0)),
            )],
        );
    }
}

fn settled_outcome(pending: &Pending) -> Result<String, String> {
    if let Some(error) = &pending.error {
        return Err(format!("authorization error: {}", error));
    }
    Ok(pending.code.clone().unwrap_or_default())
}

fn port_of(url: &str) -> Option<u16> {
    let rest = url.strip_prefix("http://127.0.0.1:")?;
    let port = rest.split('/').next()?;
    port.parse().ok()
}

/// Start a loopback HTTP listener on an ephemeral 127.0.0.1 port. `path` is
/// the callback path (default `/callback`). The returned `redirect_url` is the
/// full URL to register as redirect_uri.
pub fn start_loopback_capture(path: Option<&str>) -> Result<Box<dyn LoopbackCapture>, String> {
    let path = path.unwrap_or(DEFAULT_CALLBACK_PATH).to_string();
    let listener =
        TcpListener::bind(("127.0.0.1", 0)).map_err(|e| format!("loopback bind failed: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("loopback address unavailable: {e}"))?
        .port();
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("loopback nonblocking failed: {e}"))?;

    let redirect_url = format!("http://127.0.0.1:{}{}", port, path);
    crate::log::info(
        "mcp.oauth.loopback listening",
        &[
            ("host", Value::from("127.0.0.1")),
            ("port", Value::from(port)),
            ("path", Value::from(path.clone())),
        ],
    );

    let shared = Arc::new(Shared {
        pending: Mutex::new(Pending::default()),
        wake: Condvar::new(),
        closed: Mutex::new(false),
    });
    let thread_shared = Arc::clone(&shared);
    let thread = thread::Builder::new()
        .name("mcp-oauth-loopback".into())
        .spawn(move || accept_loop(listener, &path, &thread_shared))
        .map_err(|e| format!("loopback thread failed: {e}"))?;

    Ok(Box::new(LoopbackListener {
        redirect_url,
        shared,
        thread: Some(thread),
    }))
}

fn accept_loop(listener: TcpListener, path: &str, shared: &Shared) {
    loop {
        if *shared.closed.lock().unwrap() {
            return;
        }
        match listener.accept() {
            Ok((stream, _)) => handle_connection(stream, path, shared),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(2));
            }
            Err(_) => return,
        }
    }
}

fn handle_connection(mut stream: TcpStream, path: &str, shared: &Shared) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let target = match read_request_target(&mut stream) {
        Some(target) => target,
        None => return,
    };
    let (pathname, query) = split_target(&target);
    let params = parse_query(&query);
    let code = first_param(&params, "code");
    let error = first_param(&params, "error");

    crate::log::info(
        "mcp.oauth.loopback request received",
        &[
            ("path", Value::from(pathname.clone())),
            ("hasCode", Value::from(code.is_some())),
            ("hasError", Value::from(error.is_some())),
        ],
    );

    if pathname != path {
        crate::log::warn(
            "mcp.oauth.loopback request to unexpected path",
            &[
                ("path", Value::from(pathname.clone())),
                ("expected", Value::from(path.to_string())),
            ],
        );
        write_response(&mut stream, 404, None, "not found");
        return;
    }

    // `URLSearchParams.get()` returns the first value, and the TS check is
    // truthiness: an empty `?error=` or `?code=` counts as absent.
    if let Some(error) = error.filter(|v| !v.is_empty()) {
        crate::log::warn(
            "mcp.oauth.loopback authorization error returned",
            &[("error", Value::from(error.clone()))],
        );
        write_response(
            &mut stream,
            400,
            Some("text/plain"),
            &format!("Authorization failed: {}", error),
        );
        settle(shared, None, Some(error));
        return;
    }
    let Some(code) = code.filter(|v| !v.is_empty()) else {
        crate::log::warn("mcp.oauth.loopback callback missing code", &[]);
        write_response(
            &mut stream,
            400,
            Some("text/plain"),
            "Missing authorization code.",
        );
        return;
    };
    crate::log::info("mcp.oauth.loopback authorization code captured", &[]);
    write_response(
        &mut stream,
        200,
        Some("text/html"),
        "<html><body><h3>Authorized.</h3><p>You can close this tab and return to phantombot.</p></body></html>",
    );
    settle(shared, Some(code), None);
}

fn settle(shared: &Shared, code: Option<String>, error: Option<String>) {
    let mut pending = shared.pending.lock().unwrap();
    if pending.settled {
        return;
    }
    pending.settled = true;
    pending.code = code;
    pending.error = error;
    shared.wake.notify_all();
}

fn read_request_target(stream: &mut TcpStream) -> Option<String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            buf.truncate(pos);
            break;
        }
        if buf.windows(2).any(|w| w == b"\n\n") || buf.len() > 64 * 1024 {
            break;
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let line = text.lines().next()?;
    let mut parts = line.split_whitespace();
    let _method = parts.next()?;
    let target = parts.next()?;
    Some(target.to_string())
}

/// Split a request target into pathname + query string the way
/// `new URL(target, "http://127.0.0.1")` does for the forms that reach us.
fn split_target(target: &str) -> (String, String) {
    let mut t = target;
    if let Some(rest) = t
        .strip_prefix("http://")
        .or_else(|| t.strip_prefix("https://"))
    {
        match rest.find('/') {
            Some(pos) => t = &rest[pos..],
            None => t = "/",
        }
    }
    let mut t = t.split('#').next().unwrap_or("/");
    if t.is_empty() {
        t = "/";
    }
    match t.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (t.to_string(), String::new()),
    }
}

fn parse_query(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((k, v)) => (decode_component(k), decode_component(v)),
            None => (decode_component(pair), String::new()),
        })
        .collect()
}

fn first_param(params: &[(String, String)], name: &str) -> Option<String> {
    params
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.clone())
}

fn decode_component(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => match hex_pair(bytes[i + 1], bytes[i + 2]) {
                Some(byte) => {
                    out.push(byte);
                    i += 3;
                }
                None => {
                    out.push(bytes[i]);
                    i += 1;
                }
            },
            other => {
                out.push(other);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_pair(hi: u8, lo: u8) -> Option<u8> {
    let hi = (hi as char).to_digit(16)?;
    let lo = (lo as char).to_digit(16)?;
    Some((hi * 16 + lo) as u8)
}

fn write_response(stream: &mut TcpStream, status: u16, content_type: Option<&str>, body: &str) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        _ => "OK",
    };
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nConnection: close\r\nContent-Length: {}\r\n",
        status,
        reason,
        body.len()
    );
    if let Some(ct) = content_type {
        head.push_str(&format!("Content-Type: {}\r\n", ct));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
    let _ = stream.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http_get(url: &str) -> String {
        let rest = url.strip_prefix("http://").unwrap();
        let (hostport, path) = match rest.find('/') {
            Some(pos) => (&rest[..pos], &rest[pos..]),
            None => (rest, "/"),
        };
        let mut stream = TcpStream::connect(hostport).unwrap();
        stream
            .write_all(format!("GET {} HTTP/1.1\r\nHost: {}\r\n\r\n", path, hostport).as_bytes())
            .unwrap();
        let mut out = String::new();
        stream.read_to_string(&mut out).unwrap();
        out
    }

    #[test]
    fn binds_loopback_and_reports_a_callback_redirect_url() {
        let cap = start_loopback_capture(None).unwrap();
        let url = cap.redirect_url().to_string();
        assert!(url.starts_with("http://127.0.0.1:"));
        assert!(url.ends_with("/callback"));
        let port = port_of(&url).unwrap();
        assert!(port > 0);
    }

    #[test]
    fn captures_the_authorization_code_from_the_redirect() {
        let mut cap = start_loopback_capture(None).unwrap();
        let url = cap.redirect_url().to_string();
        let response = http_get(&format!("{}?code=abc123&state=xyz", url));
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        assert!(response.contains("text/html"));
        assert!(response.contains("Authorized."));
        assert_eq!(cap.wait_for_code(5000), Ok("abc123".to_string()));
    }

    #[test]
    fn an_error_callback_rejects_the_wait() {
        let mut cap = start_loopback_capture(None).unwrap();
        let url = cap.redirect_url().to_string();
        let response = http_get(&format!("{}?error=access_denied", url));
        assert!(response.starts_with("HTTP/1.1 400 Bad Request"));
        assert!(response.contains("text/plain"));
        assert!(response.contains("Authorization failed: access_denied"));
        assert_eq!(
            cap.wait_for_code(5000),
            Err("authorization error: access_denied".to_string())
        );
    }

    #[test]
    fn missing_code_is_a_400_and_does_not_settle() {
        let mut cap = start_loopback_capture(None).unwrap();
        let url = cap.redirect_url().to_string();
        let response = http_get(&url);
        assert!(response.starts_with("HTTP/1.1 400 Bad Request"));
        assert!(response.contains("Missing authorization code."));
        // Still pending: a later real callback settles the wait.
        let wait = http_get(&format!("{}?code=late", url));
        assert!(wait.starts_with("HTTP/1.1 200 OK"));
        assert_eq!(cap.wait_for_code(5000), Ok("late".to_string()));
    }

    #[test]
    fn unexpected_path_is_404_and_keeps_listening() {
        let mut cap = start_loopback_capture(Some("/cb")).unwrap();
        let url = cap.redirect_url().to_string();
        assert!(url.ends_with("/cb"));
        let port = port_of(&url).unwrap();
        let response = http_get(&format!("http://127.0.0.1:{}/callback?code=x", port));
        assert!(response.starts_with("HTTP/1.1 404 Not Found"));
        assert!(response.ends_with("not found"));
        let ok = http_get(&format!("{}?code=after404", url));
        assert!(ok.starts_with("HTTP/1.1 200 OK"));
        assert_eq!(cap.wait_for_code(5000), Ok("after404".to_string()));
    }

    #[test]
    fn timeout_message_matches_typescript() {
        let mut cap = start_loopback_capture(None).unwrap();
        let started = std::time::Instant::now();
        let err = cap.wait_for_code(20).unwrap_err();
        assert_eq!(err, "timed out after 20ms waiting for the OAuth redirect");
        assert!(started.elapsed() >= Duration::from_millis(15));
    }

    #[test]
    fn percent_decoding_and_plus_match_url_search_params() {
        let params = parse_query("code=a%2Fb%2Bc+d&error=&state=x");
        assert_eq!(first_param(&params, "code"), Some("a/b+c d".to_string()));
        assert_eq!(first_param(&params, "error"), Some(String::new()));
        assert_eq!(first_param(&params, "state"), Some("x".to_string()));
        assert_eq!(first_param(&params, "missing"), None);
    }

    #[test]
    fn empty_error_param_is_treated_as_absent() {
        // TS `if (error)` is false for `?error=`; then `code` (if any) wins.
        let mut cap = start_loopback_capture(None).unwrap();
        let url = cap.redirect_url().to_string();
        let response = http_get(&format!("{}?error=&code=ok", url));
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        assert_eq!(cap.wait_for_code(5000), Ok("ok".to_string()));
    }

    #[test]
    fn close_is_idempotent_and_stops_accepting() {
        let mut cap = start_loopback_capture(None).unwrap();
        let url = cap.redirect_url().to_string();
        let port = port_of(&url).unwrap();
        cap.close();
        cap.close();
        let connect = TcpStream::connect(("127.0.0.1", port));
        assert!(connect.is_err());
    }

    #[test]
    fn absolute_form_request_target_is_accepted() {
        let mut cap = start_loopback_capture(None).unwrap();
        let url = cap.redirect_url().to_string();
        let port = port_of(&url).unwrap();
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .write_all(
                format!(
                    "GET http://127.0.0.1:{}/callback?code=abs HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
                    port
                )
                .as_bytes(),
            )
            .unwrap();
        let mut out = String::new();
        stream.read_to_string(&mut out).unwrap();
        assert!(out.starts_with("HTTP/1.1 200 OK"));
        assert_eq!(cap.wait_for_code(5000), Ok("abs".to_string()));
    }

    #[test]
    fn second_wait_returns_the_settled_outcome() {
        let mut cap = start_loopback_capture(None).unwrap();
        let url = cap.redirect_url().to_string();
        http_get(&format!("{}?code=once", url));
        assert_eq!(cap.wait_for_code(5000), Ok("once".to_string()));
        assert_eq!(cap.wait_for_code(5000), Ok("once".to_string()));
    }
}

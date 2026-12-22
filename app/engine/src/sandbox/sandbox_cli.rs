//! `phantombot memory search|capture`, `phantombot notify` and the task
//! commands inside a sandboxed turn (src/security/sandboxCli.ts).
//!
//! Inside a sandboxed turn the persona folder is hidden, so those commands
//! cannot open it. When the runtime set a session (`PHANTOMBOT_SECURITY_SESSION`,
//! sandbox.ts) they forward to it instead — the same host operations the
//! broker tool runs — so the CLI works in a sandboxed turn as it does in a
//! trusted one. No session: the caller runs normally.

use std::collections::BTreeMap;
use std::io::Write;

use serde_json::{json, Value};

use super::mcp_server::{invoke_session, session_from_env, SessionInvokeResponse};
use super::session::SessionDescriptor;

/// The injected session call, so tests share one code path with the real
/// loopback POST.
pub type SandboxInvokeFn<'a> =
    &'a dyn Fn(&SessionDescriptor, &Value) -> Result<SessionInvokeResponse, String>;

/// `forwardToSandboxSession`. `None` = no session here: the caller runs
/// normally. `Some(code)` = the command is answered from the session.
pub fn forward_to_sandbox_session(
    operation: &Value,
    out: &mut dyn Write,
    err: &mut dyn Write,
    env: &BTreeMap<String, String>,
) -> Option<i32> {
    forward_to_sandbox_session_with(operation, out, err, env, &|s, body| {
        invoke_session(s, body, None)
    })
}

pub fn forward_to_sandbox_session_with(
    operation: &Value,
    out: &mut dyn Write,
    err: &mut dyn Write,
    env: &BTreeMap<String, String>,
    invoke: SandboxInvokeFn<'_>,
) -> Option<i32> {
    let session = session_from_env(env)?;
    let body = json!({ "kind": "broker", "operation": operation });
    let reply = match invoke(&session, &body) {
        Ok(reply) => reply,
        Err(message) => {
            let _ = writeln!(err, "sandbox session unavailable: {message}");
            return Some(1);
        }
    };
    if !reply.ok {
        let _ = writeln!(err, "{}", reply.text);
        return Some(1);
    }
    let parsed: Value = match serde_json::from_str(&reply.text) {
        Ok(v) => v,
        Err(e) => {
            // TS catches V8's JSON.parse message here; serde's wording is the
            // closest port of it.
            let message = if reply.text.is_empty() {
                "Unexpected end of JSON input".to_string()
            } else {
                e.to_string()
            };
            let _ = writeln!(err, "sandbox session unavailable: {message}");
            return Some(1);
        }
    };
    // `body.result` on a literal null throws in JS (`null` has no properties);
    // every other JSON value boxes and yields undefined here.
    if parsed.is_null() {
        let _ = writeln!(
            err,
            "sandbox session unavailable: Cannot read properties of null (reading 'result')"
        );
        return Some(1);
    }
    let result = parsed.get("result");
    if let Some(text) = result.and_then(Value::as_str) {
        if text.ends_with('\n') {
            let _ = out.write_all(text.as_bytes());
        } else {
            let _ = writeln!(out, "{text}");
        }
    } else if operation.get("kind").and_then(Value::as_str) == Some("notify") {
        let _ = writeln!(out, "sent");
    } else if operation.get("kind").and_then(Value::as_str) == Some("memory-capture") {
        let _ = writeln!(out, "captured");
    }
    Some(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::session::ENV_SECURITY_SESSION;

    fn env_with(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn session_env() -> BTreeMap<String, String> {
        let raw = json!({
            "url": "http://127.0.0.1:1/operation",
            "token": "a".repeat(64),
            "workspace": "/w"
        })
        .to_string();
        env_with(&[(ENV_SECURITY_SESSION, raw.as_str())])
    }

    fn forward(
        operation: &Value,
        env: &BTreeMap<String, String>,
        reply: Result<SessionInvokeResponse, String>,
    ) -> (Option<i32>, String, String) {
        let mut out: Vec<u8> = Vec::new();
        let mut err: Vec<u8> = Vec::new();
        let seen = std::cell::RefCell::new(Vec::<Value>::new());
        let code =
            forward_to_sandbox_session_with(operation, &mut out, &mut err, env, &|s, body| {
                assert_eq!(s.url, "http://127.0.0.1:1/operation");
                seen.borrow_mut().push(body.clone());
                reply.clone()
            });
        assert_eq!(
            seen.borrow().len(),
            1,
            "one session POST per forwarded call"
        );
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    fn ok(text: &str) -> Result<SessionInvokeResponse, String> {
        Ok(SessionInvokeResponse {
            text: text.to_string(),
            ok: true,
        })
    }

    #[test]
    fn no_session_returns_none_without_output() {
        let mut out: Vec<u8> = Vec::new();
        let mut err: Vec<u8> = Vec::new();
        let code = forward_to_sandbox_session(
            &json!({ "kind": "notify", "message": "hi" }),
            &mut out,
            &mut err,
            &env_with(&[("OTHER", "x")]),
        );
        assert_eq!(code, None);
        assert!(out.is_empty() && err.is_empty());
        // A malformed descriptor is no session either.
        let code = forward_to_sandbox_session(
            &json!({ "kind": "notify", "message": "hi" }),
            &mut out,
            &mut err,
            &env_with(&[(ENV_SECURITY_SESSION, "{\"url\":\"http://evil/operation\"}")]),
        );
        assert_eq!(code, None);
    }

    #[test]
    fn broker_body_wraps_the_operation_and_a_string_result_gets_one_newline() {
        let op = json!({ "kind": "memory-search", "query": "q" });
        let body = std::cell::RefCell::new(Value::Null);
        let mut out: Vec<u8> = Vec::new();
        let mut err: Vec<u8> = Vec::new();
        let reply = ok("{\"result\":\"line\"}");
        let code =
            forward_to_sandbox_session_with(&op, &mut out, &mut err, &session_env(), &|_s, b| {
                *body.borrow_mut() = b.clone();
                reply.clone()
            });
        assert_eq!(code, Some(0));
        assert_eq!(
            *body.borrow(),
            json!({ "kind": "broker", "operation": { "kind": "memory-search", "query": "q" } })
        );
        assert_eq!(String::from_utf8(out).unwrap(), "line\n");
        assert!(err.is_empty());

        // A result already ending in a newline is written unchanged.
        let (code, out, err) = forward(&op, &session_env(), ok("{\"result\":\"line\\n\"}"));
        assert_eq!((code, out.as_str(), err.as_str()), (Some(0), "line\n", ""));
        let (code, out, _) = forward(&op, &session_env(), ok("{\"result\":\"two\\n\\n\"}"));
        assert_eq!(code, Some(0));
        assert_eq!(out, "two\n\n");
    }

    #[test]
    fn non_string_results_leave_notify_and_capture_to_their_own_line() {
        let notify = json!({ "kind": "notify", "message": "done" });
        let (code, out, err) = forward(&notify, &session_env(), ok("{\"result\":{}}"));
        assert_eq!((code, out.as_str(), err.as_str()), (Some(0), "sent\n", ""));
        let capture = json!({ "kind": "memory-capture", "text": "t", "tags": ["lesson"] });
        let (code, out, _) = forward(&capture, &session_env(), ok("{\"result\":5}"));
        assert_eq!((code, out.as_str()), (Some(0), "captured\n"));
        let (code, out, _) = forward(&capture, &session_env(), ok("{}"));
        assert_eq!((code, out.as_str()), (Some(0), "captured\n"));
        // Another operation with no string result writes nothing.
        let search = json!({ "kind": "memory-search", "query": "q" });
        let (code, out, err) = forward(&search, &session_env(), ok("{}"));
        assert_eq!((code, out.as_str(), err.as_str()), (Some(0), "", ""));
        // JSON bodies that box (number, string, array) behave like `{}`.
        for text in ["5", "\"x\"", "[]"] {
            let (code, out, err) = forward(&notify, &session_env(), ok(text));
            assert_eq!((code, out.as_str(), err.as_str()), (Some(0), "sent\n", ""));
        }
    }

    #[test]
    fn a_failed_reply_prints_the_session_text_and_returns_1() {
        let op = json!({ "kind": "notify", "message": "hi" });
        let (code, out, err) = forward(
            &op,
            &session_env(),
            Ok(SessionInvokeResponse {
                text: "denied: grant missing".into(),
                ok: false,
            }),
        );
        assert_eq!(
            (code, out.as_str(), err.as_str()),
            (Some(1), "", "denied: grant missing\n")
        );
    }

    #[test]
    fn a_transport_error_says_the_session_is_unavailable() {
        let op = json!({ "kind": "notify", "message": "hi" });
        let (code, out, err) = forward(&op, &session_env(), Err("send: connection refused".into()));
        assert_eq!(code, Some(1));
        assert_eq!(out, "");
        assert_eq!(
            err,
            "sandbox session unavailable: send: connection refused\n"
        );
    }

    #[test]
    fn an_unparseable_body_says_the_session_is_unavailable() {
        let op = json!({ "kind": "notify", "message": "hi" });
        let (code, out, err) = forward(&op, &session_env(), ok("not json"));
        assert_eq!(code, Some(1));
        assert_eq!(out, "");
        assert!(err.starts_with("sandbox session unavailable: "), "{err}");
        assert!(err.ends_with('\n'));
        let (code, _, err) = forward(&op, &session_env(), ok(""));
        assert_eq!(code, Some(1));
        assert_eq!(
            err,
            "sandbox session unavailable: Unexpected end of JSON input\n"
        );
    }

    #[test]
    fn a_null_body_throws_like_js_property_access_on_null() {
        let op = json!({ "kind": "notify", "message": "hi" });
        let (code, out, err) = forward(&op, &session_env(), ok("null"));
        assert_eq!(code, Some(1));
        assert_eq!(out, "");
        assert_eq!(
            err,
            "sandbox session unavailable: Cannot read properties of null (reading 'result')\n"
        );
    }

    #[test]
    fn a_null_result_is_not_a_string_so_the_operation_phrase_applies() {
        // typeof null === "object": notify/capture still print their own line.
        let notify = json!({ "kind": "notify", "message": "hi" });
        let (code, out, err) = forward(&notify, &session_env(), ok("{\"result\":null}"));
        assert_eq!((code, out.as_str(), err.as_str()), (Some(0), "sent\n", ""));
        let search = json!({ "kind": "memory-search", "query": "q" });
        let (code, out, err) = forward(&search, &session_env(), ok("{\"result\":null}"));
        assert_eq!((code, out.as_str(), err.as_str()), (Some(0), "", ""));
    }

    #[test]
    fn the_operation_kind_must_be_a_string() {
        let op = json!({ "kind": 7 });
        let (code, out, _) = forward(&op, &session_env(), ok("{}"));
        assert_eq!((code, out.as_str()), (Some(0), ""));
    }

    #[test]
    fn real_loopback_session_is_reached() {
        use std::net::TcpListener;
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            use std::io::Read;
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).unwrap();
            let body = "{\"result\":\"captured\\n\"}";
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(reply.as_bytes()).unwrap();
        });
        let env = env_with(&[(
            ENV_SECURITY_SESSION,
            json!({
                "url": format!("http://{addr}/operation"),
                "token": "a".repeat(64),
                "workspace": "/w"
            })
            .to_string()
            .as_str(),
        )]);
        let mut out: Vec<u8> = Vec::new();
        let mut err: Vec<u8> = Vec::new();
        let code = forward_to_sandbox_session(
            &json!({ "kind": "memory-capture", "text": "t" }),
            &mut out,
            &mut err,
            &env,
        );
        server.join().unwrap();
        assert_eq!(code, Some(0));
        assert_eq!(String::from_utf8(out).unwrap(), "captured\n");
        assert!(err.is_empty());
    }
}

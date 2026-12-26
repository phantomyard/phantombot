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

/// [`forward_to_sandbox_session`] for this process's own session, printing
/// through [`crate::vault::out`] / [`crate::vault::err`] so a tool call
/// captures it like any other command output.
pub(crate) fn forward_own_session(operation: &Value) -> Option<i32> {
    let env: BTreeMap<String, String> = std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = forward_to_sandbox_session(operation, &mut out, &mut err, &env)?;
    crate::vault::out(&String::from_utf8_lossy(&out));
    crate::vault::err(&String::from_utf8_lossy(&err));
    Some(code)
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
    let parsed = match js_json_parse(&reply.text) {
        Ok(v) => v,
        Err(detail) => {
            let _ = writeln!(
                err,
                "sandbox session unavailable: JSON Parse error: {detail}"
            );
            return Some(1);
        }
    };
    // `body.result` on a literal null throws in JS (`null` has no properties);
    // every other JSON value boxes and yields undefined here.
    if parsed.is_null() {
        let _ = writeln!(
            err,
            "sandbox session unavailable: null is not an object (evaluating 'body.result')"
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

/// `JSON.parse` as the reference runs it: Bun's JavaScriptCore. Valid JSON is
/// parsed by serde; when it is invalid the error text below reproduces JSC's
/// `JSON Parse error: ...` wording, because these stderr lines are the whole
/// observable output of a failed forward.
fn js_json_parse(text: &str) -> Result<Value, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    match serde_json::from_str::<Value>(text) {
        Ok(v) => Ok(v),
        Err(_) => Err(jsc_json_error(text)),
    }
}

fn jsc_json_error(text: &str) -> String {
    let mut p = JscParser {
        b: text.as_bytes(),
        i: 0,
        text,
    };
    if let Err(e) = p.parse_document() {
        return e;
    }
    // The scanner only runs after serde rejected the text; should it accept
    // what serde did not, keep JSC's top-level failure.
    "Unable to parse JSON string".to_string()
}

struct JscParser<'a> {
    b: &'a [u8],
    i: usize,
    text: &'a str,
}

impl<'a> JscParser<'a> {
    fn skip_ws(&mut self) {
        while matches!(self.b.get(self.i), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.i += 1;
        }
    }

    fn parse_document(&mut self) -> Result<(), String> {
        self.skip_ws();
        self.parse_value()?;
        self.skip_ws();
        if self.i < self.b.len() {
            return Err("Unable to parse JSON string".into());
        }
        Ok(())
    }

    fn parse_value(&mut self) -> Result<(), String> {
        self.skip_ws();
        let Some(&c) = self.b.get(self.i) else {
            return Err("Unexpected EOF".into());
        };
        match c {
            b'"' => self.parse_string(),
            b'{' => self.parse_object(),
            b'[' => self.parse_array(),
            b'-' | b'0'..=b'9' => self.parse_number(),
            b'\'' => Err("Single quotes (') are not allowed in JSON".into()),
            b'}' | b']' | b',' | b':' => Err(format!("Unexpected token '{}'", c as char)),
            b'+' => Err("Unrecognized token '+'".into()),
            _ if c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80 => {
                self.parse_literal()
            }
            _ => Err(format!("Unexpected token '{}'", c as char)),
        }
    }

    fn parse_literal(&mut self) -> Result<(), String> {
        for lit in ["true", "false", "null"] {
            if self.b[self.i..].starts_with(lit.as_bytes()) {
                self.i += lit.len();
                return Ok(());
            }
        }
        let start = self.i;
        while let Some(&c) = self.b.get(self.i) {
            if c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80 {
                self.i += 1;
            } else {
                break;
            }
        }
        let ident = &self.text[start..self.i];
        Err(format!("Unexpected identifier \"{ident}\""))
    }

    fn parse_number(&mut self) -> Result<(), String> {
        if self.b.get(self.i) == Some(&b'-') {
            self.i += 1;
            match self.b.get(self.i) {
                Some(c) if c.is_ascii_digit() => {}
                _ => return Err("Invalid number".into()),
            }
        }
        if self.b.get(self.i) == Some(&b'0') {
            self.i += 1;
        } else {
            while matches!(self.b.get(self.i), Some(c) if c.is_ascii_digit()) {
                self.i += 1;
            }
        }
        if self.b.get(self.i) == Some(&b'.') {
            self.i += 1;
            let start = self.i;
            while matches!(self.b.get(self.i), Some(c) if c.is_ascii_digit()) {
                self.i += 1;
            }
            if self.i == start {
                return Err("Invalid digits after decimal point".into());
            }
        }
        if matches!(self.b.get(self.i), Some(b'e' | b'E')) {
            self.i += 1;
            if matches!(self.b.get(self.i), Some(b'+' | b'-')) {
                self.i += 1;
            }
            let start = self.i;
            while matches!(self.b.get(self.i), Some(c) if c.is_ascii_digit()) {
                self.i += 1;
            }
            if self.i == start {
                return Err("Unable to parse JSON string".into());
            }
        }
        Ok(())
    }

    fn parse_string(&mut self) -> Result<(), String> {
        self.i += 1;
        loop {
            let Some(&c) = self.b.get(self.i) else {
                return Err("Unterminated string".into());
            };
            if c == b'"' {
                self.i += 1;
                return Ok(());
            }
            if c == b'\\' {
                self.i += 1;
                let Some(&e) = self.b.get(self.i) else {
                    return Err("Unterminated string".into());
                };
                match e {
                    b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => self.i += 1,
                    b'u' => {
                        let hex = self.i + 1;
                        // JS reads 4 UTF-16 code units here, and its error
                        // quotes them verbatim: a multi-byte character among
                        // them must neither panic the byte slice nor change
                        // the wording (an unpaired surrogate becomes U+FFFD
                        // through `from_utf16_lossy`, as JSC prints it).
                        let units: Vec<u16> = self.text[hex..].encode_utf16().take(4).collect();
                        if units.len() < 4 {
                            return Err("\\u must be followed by 4 hex digits".into());
                        }
                        let is_hex = units
                            .iter()
                            .all(|u| *u < 0x80 && (*u as u8 as char).is_ascii_hexdigit());
                        if !is_hex {
                            let got = String::from_utf16_lossy(&units);
                            return Err(format!("\"\\u{got}\" is not a valid unicode escape"));
                        }
                        self.i = hex + 4;
                    }
                    other => return Err(format!("Invalid escape character {}", other as char)),
                }
            } else if c < 0x20 {
                return Err("Unterminated string".into());
            } else {
                self.i += 1;
            }
        }
    }

    fn parse_object(&mut self) -> Result<(), String> {
        self.i += 1;
        self.skip_ws();
        let Some(&c) = self.b.get(self.i) else {
            return Err("Expected '}'".into());
        };
        if c == b'}' {
            self.i += 1;
            return Ok(());
        }
        let mut first = true;
        loop {
            self.skip_ws();
            let Some(&c) = self.b.get(self.i) else {
                return Err("Unexpected EOF".into());
            };
            if c != b'"' {
                return Err(if c == b'\'' {
                    "Single quotes (') are not allowed in JSON".into()
                } else if first {
                    "Expected '}'".into()
                } else {
                    "Property name must be a string literal".into()
                });
            }
            first = false;
            self.parse_string()?;
            self.skip_ws();
            if self.b.get(self.i) != Some(&b':') {
                return Err("Expected ':' before value in object property definition".into());
            }
            self.i += 1;
            self.skip_ws();
            match self.b.get(self.i) {
                None => return Err("Unexpected EOF".into()),
                Some(b'}') => return Err("Unexpected token '}'".into()),
                _ => {}
            }
            self.parse_value()?;
            self.skip_ws();
            match self.b.get(self.i) {
                None => return Err("Expected '}'".into()),
                Some(b'}') => {
                    self.i += 1;
                    return Ok(());
                }
                Some(b',') => {
                    self.i += 1;
                    self.skip_ws();
                    if self.i >= self.b.len() {
                        return Err("Property name must be a string literal".into());
                    }
                }
                _ => return Err("Expected '}'".into()),
            }
        }
    }

    fn parse_array(&mut self) -> Result<(), String> {
        self.i += 1;
        self.skip_ws();
        match self.b.get(self.i) {
            None => return Err("Unexpected EOF".into()),
            Some(b']') => {
                self.i += 1;
                return Ok(());
            }
            _ => {}
        }
        loop {
            self.parse_value()?;
            self.skip_ws();
            match self.b.get(self.i) {
                None => return Err("Expected ']'".into()),
                Some(b']') => {
                    self.i += 1;
                    return Ok(());
                }
                Some(b',') => {
                    self.i += 1;
                    self.skip_ws();
                    match self.b.get(self.i) {
                        None => return Err("Unexpected EOF".into()),
                        Some(b']') => {
                            return Err("Unexpected comma at the end of array expression".into())
                        }
                        _ => {}
                    }
                }
                _ => return Err("Expected ']'".into()),
            }
        }
    }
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
        let refused = "ECONNREFUSED: Unable to connect. Is the computer able to access the url?";
        let (code, out, err) = forward(&op, &session_env(), Err(refused.into()));
        assert_eq!(code, Some(1));
        assert_eq!(out, "");
        assert_eq!(err, format!("sandbox session unavailable: {refused}\n"));
    }

    #[test]
    fn a_refused_loopback_connection_prints_buns_fetch_message() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let raw = json!({
            "url": format!("http://127.0.0.1:{port}/operation"),
            "token": "a".repeat(64),
            "workspace": "/w"
        })
        .to_string();
        let env = env_with(&[(ENV_SECURITY_SESSION, raw.as_str())]);
        let mut out: Vec<u8> = Vec::new();
        let mut err: Vec<u8> = Vec::new();
        let code = forward_to_sandbox_session(
            &json!({ "kind": "notify", "message": "hi" }),
            &mut out,
            &mut err,
            &env,
        );
        assert_eq!(code, Some(1));
        assert_eq!(String::from_utf8(out).unwrap(), "");
        assert_eq!(
            String::from_utf8(err).unwrap(),
            "sandbox session unavailable: ECONNREFUSED: Unable to connect. Is the computer able to access the url?\n"
        );
    }

    #[test]
    fn an_unparseable_body_reports_bun_json_parse_errors() {
        let op = json!({ "kind": "notify", "message": "hi" });
        let cases = [
            ("", "JSON Parse error: Unexpected EOF"),
            ("  \n", "JSON Parse error: Unexpected EOF"),
            (
                "not json",
                "JSON Parse error: Unexpected identifier \"not\"",
            ),
            ("tru", "JSON Parse error: Unexpected identifier \"tru\""),
            ("[", "JSON Parse error: Unexpected EOF"),
            ("{", "JSON Parse error: Expected '}'"),
            (
                "[1,]",
                "JSON Parse error: Unexpected comma at the end of array expression",
            ),
            ("[1 2]", "JSON Parse error: Expected ']'"),
            ("[\"a\"", "JSON Parse error: Expected ']'"),
            ("{\"result\":}", "JSON Parse error: Unexpected token '}'"),
            (
                "{\"a\":1,}",
                "JSON Parse error: Property name must be a string literal",
            ),
            (
                "{\"a\":1,",
                "JSON Parse error: Property name must be a string literal",
            ),
            (
                "[true,fals]",
                "JSON Parse error: Unexpected identifier \"fals\"",
            ),
            ("{\"a\":1", "JSON Parse error: Expected '}'"),
            (
                "{\"a\" 1}",
                "JSON Parse error: Expected ':' before value in object property definition",
            ),
            (
                "{\"a\": tru}",
                "JSON Parse error: Unexpected identifier \"tru\"",
            ),
            ("{1:2}", "JSON Parse error: Expected '}'"),
            (
                "{'a':1}",
                "JSON Parse error: Single quotes (') are not allowed in JSON",
            ),
            ("+1", "JSON Parse error: Unrecognized token '+'"),
            ("-", "JSON Parse error: Invalid number"),
            ("1.", "JSON Parse error: Invalid digits after decimal point"),
            ("01", "JSON Parse error: Unable to parse JSON string"),
            ("\"abc", "JSON Parse error: Unterminated string"),
            ("\"\\x\"", "JSON Parse error: Invalid escape character x"),
            (
                "\"\\u12\"",
                "JSON Parse error: \\u must be followed by 4 hex digits",
            ),
            (
                "\"\\u123g\"",
                "JSON Parse error: \"\\u123g\" is not a valid unicode escape",
            ),
            // Multi-byte characters after \u: JS counts 4 UTF-16 units, not
            // bytes; the message quotes them and never panics.
            (
                "\"\\u123\u{e9}\"",
                "JSON Parse error: \"\\u123\u{e9}\" is not a valid unicode escape",
            ),
            (
                "\"\\u12\u{e9}\"",
                "JSON Parse error: \"\\u12\u{e9}\"\" is not a valid unicode escape",
            ),
            (
                "\"\\u123\u{1F600}\"",
                "JSON Parse error: \"\\u123\u{FFFD}\" is not a valid unicode escape",
            ),
            (
                "\"\\u12\\u00e9\"",
                "JSON Parse error: \"\\u12\\u\" is not a valid unicode escape",
            ),
            (
                "\"\\u12\u{e9}",
                "JSON Parse error: \\u must be followed by 4 hex digits",
            ),
            (
                "\"\\u123",
                "JSON Parse error: \\u must be followed by 4 hex digits",
            ),
            ("\"\\u1234", "JSON Parse error: Unterminated string"),
            ("{} {}", "JSON Parse error: Unable to parse JSON string"),
            ("nullx", "JSON Parse error: Unable to parse JSON string"),
        ];
        for (body, expected) in cases {
            let (code, out, err) = forward(&op, &session_env(), ok(body));
            assert_eq!(out, "", "{body:?}");
            if expected.is_empty() {
                assert_eq!(code, Some(0), "{body:?}: {err}");
                assert_eq!(err, "", "{body:?}");
                continue;
            }
            assert_eq!(code, Some(1), "{body:?}");
            assert_eq!(
                err,
                format!("sandbox session unavailable: {expected}\n"),
                "{body:?}"
            );
        }
    }

    #[test]
    fn a_null_body_throws_like_js_property_access_on_null() {
        let op = json!({ "kind": "notify", "message": "hi" });
        let (code, out, err) = forward(&op, &session_env(), ok("null"));
        assert_eq!(code, Some(1));
        assert_eq!(out, "");
        assert_eq!(
            err,
            "sandbox session unavailable: null is not an object (evaluating 'body.result')\n"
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

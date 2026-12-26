//! `phantombot browser` (`src/cli/browser.ts`), R7: rendered pages for the
//! persona through its own Chrome worker, plus `browser list` / `browser use`.
//!
//! A sandboxed turn never reaches the persona's authenticated profile: it goes
//! through the runtime's broker ([`crate::sandbox::mcp_server::invoke_session`])
//! or is refused.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::browser_discovery::{browser_status, choose_browser, DiscoveryHost, ProbeFn};
use crate::browser_session::validate_request;
use crate::cli::Parsed;
use crate::config::Config;
use crate::pbot_host::{persona_dir, resolve_persona, ENV_PERSONA};
use crate::sandbox::mcp_server::{invoke_session, session_from_env};
use crate::sandbox::session::ENV_SECURITY_SESSION;

const ENV_TURN_ID: &str = "PHANTOMBOT_TURN_ID";
const ENV_CONVERSATION: &str = "PHANTOMBOT_CONVERSATION";
const ENV_TRUSTED: &str = "PHANTOMBOT_TRUSTED";
/// `AbortSignal.timeout(40_000)` on the broker call.
const BROKER_TIMEOUT: Duration = Duration::from_secs(40);
const USE_USAGE: &str =
    "Usage: phantombot browser use <chrome|chromium|brave|edge|auto|/path/to/executable>";

type Env = BTreeMap<String, String>;
/// `browserCall(root, request)`.
pub type CallFn<'a> = dyn Fn(&Path, &Value) -> Result<Value, String> + 'a;

fn set<'a>(env: &'a Env, name: &str) -> Option<&'a str> {
    env.get(name).map(String::as_str).filter(|v| !v.is_empty())
}

fn untrusted_turn(env: &Env) -> bool {
    (set(env, ENV_TURN_ID).is_some() || set(env, ENV_CONVERSATION).is_some())
        && env.get(ENV_TRUSTED).map(String::as_str) != Some("1")
}

fn sandboxed(env: &Env) -> bool {
    env.contains_key(ENV_SECURITY_SESSION) || untrusted_turn(env)
}

/// `browserRoot(persona, config, env)`: `<persona-dir>/browser`.
pub fn browser_root(
    persona: Option<&str>,
    config: Option<&Config>,
    env: &Env,
) -> Result<PathBuf, String> {
    // Untrusted turns never connect to persistent, authenticated host sessions.
    if untrusted_turn(env) {
        return Err("Sandboxed browsers require the runtime broker; Chrome cannot run inside the OS sandbox".into());
    }
    let loaded;
    let config = match config {
        Some(config) => config,
        None => {
            loaded = crate::config::load(None).map_err(|e| e.to_string())?;
            &loaded
        }
    };
    let name = resolve_persona(persona, config, env);
    let valid = !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if !valid || !persona_dir(config, &name).exists() {
        return Err(format!("Persona '{name}' does not exist"));
    }
    Ok(persona_dir(config, &name).join("browser"))
}

fn report(result: Result<Value, String>, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    match result {
        Ok(value) => {
            let _ = writeln!(out, "{value}");
            let _ = out.flush();
            0
        }
        Err(error) => {
            let _ = writeln!(err, "browser: {error}");
            1
        }
    }
}

/// `browser list` / `browser use`.
pub struct BrowserChoice<'a> {
    pub action: &'a str,
    /// For `use`: chrome | chromium | brave | edge | auto | /absolute/executable.
    pub value: Option<&'a str>,
    pub persona: Option<&'a str>,
    pub config: Option<&'a Config>,
    pub env: &'a Env,
    pub host: &'a dyn DiscoveryHost,
    pub probe: &'a dyn ProbeFn,
    pub call: &'a CallFn<'a>,
}

/// `runBrowserChoice`: which installed browser this persona launches. Trusted
/// turns and terminals only: a choice names a host executable.
pub fn run_browser_choice(
    input: &BrowserChoice<'_>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    report(choice(input), out, err)
}

fn choice(input: &BrowserChoice<'_>) -> Result<Value, String> {
    if sandboxed(input.env) {
        return Err(format!(
            "browser {} needs a trusted turn; sandboxed turns use the persona's current browser",
            input.action
        ));
    }
    let settings = browser_root(input.persona, input.config, input.env)?;
    let dir = settings.to_string_lossy();
    if input.action == "list" {
        return Ok(browser_status(&dir, input.host));
    }
    let value = input.value.filter(|v| !v.is_empty()).ok_or(USE_USAGE)?;
    let mut result = choose_browser(&dir, value, input.host, input.probe)?.to_json();
    // Chrome is launched once per worker: restart it so the next open uses the
    // new browser. Cookies stay in the persona profile.
    (input.call)(&settings, &json!({ "action": "stop" }))?;
    result["restarted"] = json!(true);
    result["note"] = json!("Open tabs were closed; the next 'browser open' uses this browser.");
    Ok(result)
}

/// `runBrowser`: one page action.
pub struct BrowserRun<'a> {
    pub request: Value,
    pub persona: Option<&'a str>,
    pub config: Option<&'a Config>,
    pub env: &'a Env,
    pub call: &'a CallFn<'a>,
}

pub fn run_browser(input: BrowserRun<'_>, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    report(action(input), out, err)
}

fn action(input: BrowserRun<'_>) -> Result<Value, String> {
    validate_request(&input.request)?;
    let mut request = input.request;
    let env = input.env;
    // Tabs are conversation-scoped by default; cookies remain persona-scoped.
    if let Some(conversation) = set(env, ENV_CONVERSATION) {
        if request.get("session").is_none() {
            request["session"] = json!(crate::memory::ledger::sha256_hex(conversation));
        }
    }
    if !sandboxed(env) {
        let root = browser_root(input.persona, input.config, env)?;
        return (input.call)(&root, &request);
    }
    let persona = input.persona.filter(|p| !p.is_empty());
    if persona.is_some() && persona != env.get(ENV_PERSONA).map(String::as_str) {
        return Err("Cannot select another persona from a sandboxed turn".into());
    }
    let session =
        session_from_env(env).ok_or("Sandboxed browsers require a live runtime broker session")?;
    let body = json!({ "kind": "broker", "operation": { "kind": "browser", "request": request } });
    let (done, wait) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(invoke_session(&session, &body, None));
    });
    let response = wait
        .recv_timeout(BROKER_TIMEOUT)
        .map_err(|_| "The operation timed out.")??;
    let mut body: Value = serde_json::from_str(&response.text).map_err(|e| e.to_string())?;
    if !response.ok {
        return Err(body["error"]
            .as_str()
            .unwrap_or("Browser broker refused the operation")
            .to_string());
    }
    Ok(body["result"].take())
}

/// `Number(text)` as JSON. JSON has no NaN or Infinity: those stay text, which
/// the validator refuses as it refuses NaN.
fn number(text: &str) -> Value {
    let t = crate::js::trim(text);
    if t.is_empty() {
        return json!(0);
    }
    let radix = |digits: &str, radix| u64::from_str_radix(digits, radix).ok().map(|n| n as f64);
    let parsed = match t.get(..2).map(str::to_ascii_lowercase).as_deref() {
        Some("0x") => radix(&t[2..], 16),
        Some("0b") => radix(&t[2..], 2),
        Some("0o") => radix(&t[2..], 8),
        _ => t.parse::<f64>().ok(),
    };
    match parsed.filter(|n| n.is_finite()) {
        Some(n) if n.fract() == 0.0 && n.abs() < 9e15 => json!(n as i64),
        Some(n) => json!(n),
        None => json!(text),
    }
}

/// The request the arguments describe; an argument not given is left out.
fn request_from(a: &Parsed) -> Value {
    let action = a.text("action").unwrap_or_default();
    let mut request = Map::new();
    request.insert("action".into(), json!(action));
    if let Some(session) = a.text("session") {
        request.insert("session".into(), json!(session));
    }
    if let Some(agent) = a.text("user-agent") {
        let agent = Some(agent).filter(|v| !v.is_empty());
        request.insert("userAgent".into(), json!(agent));
    }
    let field = match action.as_str() {
        "open" => Some("url"),
        "click" => Some("selector"),
        "type" => Some("text"),
        "press" => Some("key"),
        _ => None,
    };
    if let (Some(field), Some(value)) = (field, a.text("value")) {
        request.insert(field.into(), json!(value));
    }
    for name in ["dx", "dy", "width", "height"] {
        if let Some(value) = a.text(name) {
            request.insert(name.into(), number(&value));
        }
    }
    Value::Object(request)
}

/// The command's run handler.
pub fn run(a: &Parsed) -> i32 {
    let env: Env = std::env::vars().collect();
    let action = a.text("action").unwrap_or_default();
    let (persona, value) = (a.text("persona"), a.text("value"));
    let call = |root: &Path, request: &Value| {
        crate::browser_worker::live_browser_call(root, request, None, None)
    };
    let (mut out, mut err) = (std::io::stdout(), std::io::stderr());
    if action == "list" || action == "use" {
        let input = BrowserChoice {
            action: &action,
            value: value.as_deref(),
            persona: persona.as_deref(),
            config: None,
            env: &env,
            host: &crate::browser_discovery::SystemHost::new(),
            probe: &crate::browser_discovery::LiveProbe,
            call: &call,
        };
        return run_browser_choice(&input, &mut out, &mut err);
    }
    let input = BrowserRun {
        request: request_from(a),
        persona: persona.as_deref(),
        config: None,
        env: &env,
        call: &call,
    };
    run_browser(input, &mut out, &mut err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser_discovery::{ProbeResult, SystemHost};
    use std::cell::RefCell;

    struct Starts(bool);
    impl ProbeFn for Starts {
        fn probe(&self, _: &str, _: &str) -> Result<ProbeResult, String> {
            Ok(if self.0 {
                ProbeResult::Ok
            } else {
                ProbeResult::Failed("no".into())
            })
        }
    }

    fn env(pairs: &[(&str, &str)]) -> Env {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn personas(default: &str) -> (tempfile::TempDir, Config) {
        let root = tempfile::tempdir().unwrap();
        for name in ["alice", "bob"] {
            std::fs::create_dir(root.path().join(name)).unwrap();
        }
        let mut config = crate::embedding_cli::tests::cfg(root.path(), Value::Null);
        config.personas_dir = root.path().into();
        config.default_persona = default.into();
        (root, config)
    }

    #[test]
    fn persona_and_trust_scopes_cannot_share_browser_cookies() {
        let (root, config) = personas("bob");
        let alice = env(&[("PHANTOMBOT_PERSONA", "alice")]);
        let at = |persona, env: &Env| browser_root(persona, Some(&config), env);
        assert_eq!(at(None, &alice).unwrap(), root.path().join("alice/browser"));
        assert_eq!(
            at(Some("bob"), &alice).unwrap(),
            root.path().join("bob/browser")
        );
        assert_eq!(
            at(None, &env(&[])).unwrap(),
            root.path().join("bob/browser")
        );
        let untrusted = env(&[("PHANTOMBOT_TURN_ID", "1"), ("PHANTOMBOT_PERSONA", "alice")]);
        for persona in [None, Some("bob")] {
            assert!(at(persona, &untrusted)
                .unwrap_err()
                .contains("runtime broker"));
        }
        for bad in ["../escape", "nobody", "a/b"] {
            assert!(at(Some(bad), &env(&[]))
                .unwrap_err()
                .contains("does not exist"));
        }
    }

    #[test]
    fn tabs_follow_the_conversation_and_requests_are_validated_first() {
        let (_root, config) = personas("alice");
        let trusted = env(&[
            ("PHANTOMBOT_CONVERSATION", "chat:a"),
            ("PHANTOMBOT_TRUSTED", "1"),
        ]);
        let seen = RefCell::new(Vec::new());
        let call = |_: &Path, request: &Value| {
            seen.borrow_mut().push(request.clone());
            Ok(json!({ "text": "ok" }))
        };
        let run = |request: Value| {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let input = BrowserRun {
                request,
                persona: None,
                config: Some(&config),
                env: &trusted,
                call: &call,
            };
            let code = run_browser(input, &mut out, &mut err);
            (
                code,
                String::from_utf8(out).unwrap(),
                String::from_utf8(err).unwrap(),
            )
        };
        let (code, out, _) = run(json!({ "action": "open", "url": "https://example.com" }));
        assert_eq!((code, out.as_str()), (0, "{\"text\":\"ok\"}\n"));
        run(json!({ "action": "read", "session": "mine" }));
        let (code, _, err) = run(json!({ "action": "open", "url": "file:///etc/passwd" }));
        assert_eq!(code, 1);
        assert_eq!(
            err,
            "browser: Only http:// and https:// URLs are supported\n"
        );
        let seen = seen.borrow();
        assert_eq!(seen.len(), 2);
        assert_eq!(
            seen[0]["session"],
            crate::memory::ledger::sha256_hex("chat:a")
        );
        assert_eq!(seen[1]["session"], "mine");
    }

    #[test]
    fn a_sandboxed_turn_uses_only_its_broker_and_never_a_local_worker() {
        use std::io::{Read, Write as _};
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let served = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let (mut seen, mut chunk) = (String::new(), [0u8; 4096]);
            while !seen.ends_with("}}}") {
                let n = stream.read(&mut chunk).unwrap();
                seen.push_str(std::str::from_utf8(&chunk[..n]).unwrap());
            }
            let body = r#"{"result":{"text":"broker page"}}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            seen
        });
        let session = json!({ "url": format!("http://127.0.0.1:{port}/operation"), "token": "a".repeat(64), "workspace": "/ignored" }).to_string();
        let run = |persona: Option<&str>, session: &str| {
            let env = env(&[
                ("PHANTOMBOT_TURN_ID", "turn"),
                ("PHANTOMBOT_PERSONA", "alice"),
                (ENV_SECURITY_SESSION, session),
            ]);
            let call = |_: &Path, _: &Value| panic!("must not spawn locally");
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let input = BrowserRun {
                request: json!({ "action": "read" }),
                persona,
                config: None,
                env: &env,
                call: &call,
            };
            let code = run_browser(input, &mut out, &mut err);
            (code, String::from_utf8(out).unwrap())
        };
        assert_eq!(run(Some("bob"), &session).0, 1);
        assert_eq!(run(None, "bad").0, 1);
        assert_eq!(
            run(None, &session),
            (0, "{\"text\":\"broker page\"}\n".into())
        );
        let seen = served.join().unwrap();
        let body: Value = serde_json::from_str(seen.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(
            body,
            json!({ "kind": "broker", "operation": { "kind": "browser", "request": { "action": "read" } } })
        );
    }

    #[test]
    fn a_choice_is_saved_and_restarts_the_worker_only_when_it_starts() {
        let (root, config) = personas("alice");
        let exe = root.path().join("my-chrome");
        std::fs::write(&exe, "x").unwrap();
        let exe = exe.to_string_lossy().into_owned();
        let stops = RefCell::new(0);
        let call = |_: &Path, request: &Value| {
            assert_eq!(request["action"], "stop");
            *stops.borrow_mut() += 1;
            Ok(Value::Null)
        };
        let run = |action: &str, value: Option<&str>, env: &Env, starts: bool| {
            let input = BrowserChoice {
                action,
                value,
                persona: None,
                config: Some(&config),
                env,
                host: &SystemHost::with_env(Default::default()),
                probe: &Starts(starts),
                call: &call,
            };
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = run_browser_choice(&input, &mut out, &mut err);
            let value: Value = serde_json::from_slice(&out).unwrap_or(Value::Null);
            (code, value, String::from_utf8(err).unwrap())
        };
        let terminal = env(&[("PHANTOMBOT_PERSONA", "alice")]);
        assert_eq!(run("use", Some(&exe), &terminal, false).0, 1);
        assert!(run("use", None, &terminal, true)
            .2
            .contains("Usage: phantombot browser use"));
        assert_eq!(*stops.borrow(), 0);
        let (code, chosen, _) = run("use", Some(&exe), &terminal, true);
        assert_eq!(code, 0);
        assert_eq!(chosen["path"], exe.as_str());
        assert_eq!(chosen["restarted"], true);
        assert_eq!(*stops.borrow(), 1);
        let (_, status, _) = run("list", None, &terminal, true);
        assert_eq!(status["using"]["path"], exe.as_str());
        let session = env(&[(ENV_SECURITY_SESSION, "{}")]);
        let (code, _, err) = run("list", None, &session, true);
        assert_eq!(code, 1);
        assert!(err.contains("needs a trusted turn"));
    }

    #[test]
    fn arguments_become_the_request_and_bad_numbers_are_refused() {
        let parse = |args: &[&str]| {
            let raw: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            request_from(&crate::cli::parse_args(&raw, crate::misc::BROWSER_ARGS).unwrap())
        };
        assert_eq!(
            parse(&[
                "open",
                "https://x.test",
                "--user-agent",
                "",
                "--session",
                "s"
            ]),
            json!({ "action": "open", "url": "https://x.test", "userAgent": null, "session": "s" })
        );
        assert_eq!(
            parse(&["press", "Enter"]),
            json!({ "action": "press", "key": "Enter" })
        );
        assert_eq!(parse(&["read"]), json!({ "action": "read" }));
        assert_eq!(
            parse(&["resize", "--width", "0x10", "--height", "9"]),
            json!({ "action": "resize", "width": 16, "height": 9 })
        );
        for bad in ["abc", "Infinity", "NaN"] {
            let request = parse(&["scroll", "--dx", bad, "--dy", "1"]);
            assert!(validate_request(&request)
                .unwrap_err()
                .contains("finite dx/dy"));
        }
    }
}

//! Real rendering and process proof for `phantombot browser` (the cases of
//! tests/browser-live.test.ts), through the built binary: CLI, worker, probe
//! and Chrome. Opt-in: `PHANTOMBOT_BROWSER_LIVE=1`, with `BUN_CHROME_PATH`
//! naming a Chrome unless discovery finds one.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

fn live() -> bool {
    std::env::var("PHANTOMBOT_BROWSER_LIVE").as_deref() == Ok("1")
}

#[derive(Clone, Debug)]
struct Seen {
    path: String,
    headers: HashMap<String, String>,
}

/// A fixture site: `page(path)` is the HTML, every request is recorded.
fn site(page: fn(&str) -> String) -> (String, Arc<Mutex<Vec<Seen>>>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let (mut stream, log) = (stream.unwrap(), Arc::clone(&log));
            std::thread::spawn(move || {
                let (mut head, mut chunk) = (Vec::new(), [0u8; 4096]);
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut chunk) {
                        Ok(n) if n > 0 => head.extend_from_slice(&chunk[..n]),
                        _ => return,
                    }
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                let path = head.split(' ').nth(1).unwrap_or("").to_string();
                let headers = head
                    .lines()
                    .skip(1)
                    .filter_map(|l| l.split_once(": "))
                    .map(|(k, v)| (k.to_ascii_lowercase(), v.to_string()))
                    .collect();
                log.lock().unwrap().push(Seen {
                    path: path.clone(),
                    headers,
                });
                let body = page(&path);
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    (base, seen)
}

/// An isolated phantombot home with two personas; its workers stop with it.
struct Home(tempfile::TempDir);

impl Home {
    fn new() -> Self {
        let home = Home(tempfile::tempdir().unwrap());
        for name in ["alice", "bob"] {
            std::fs::create_dir_all(home.persona(name)).unwrap();
        }
        home
    }

    fn persona(&self, name: &str) -> PathBuf {
        self.0.path().join("data/phantombot/personas").join(name)
    }

    fn run(&self, persona: &str, args: &[&str]) -> Result<Value, String> {
        let at = |dir: &str| self.0.path().join(dir);
        let mut command = Command::new(env!("CARGO_BIN_EXE_phantomyard-native"));
        for (name, _) in std::env::vars() {
            if name.starts_with("PHANTOMBOT_") {
                command.env_remove(name);
            }
        }
        let output = command
            .env("PHANTOMYARD_CONTRACT_ROUTE", "misc")
            .env("XDG_CONFIG_HOME", at("config"))
            .env("XDG_DATA_HOME", at("data"))
            .env("XDG_STATE_HOME", at("state"))
            .arg("browser")
            .args(args)
            .args(["--persona", persona])
            .output()
            .unwrap();
        if output.status.success() {
            return Ok(serde_json::from_slice(&output.stdout).unwrap());
        }
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    }

    fn ok(&self, args: &[&str]) -> Value {
        self.run("alice", args).unwrap_or_else(|e| {
            let log = self.persona("alice").join("browser/worker.log");
            panic!(
                "{args:?}: {e}\n{}",
                std::fs::read_to_string(log).unwrap_or_default()
            )
        })
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        for persona in ["alice", "bob"] {
            let _ = self.run(persona, &["stop"]);
        }
    }
}

fn text(page: &Value) -> &str {
    page["text"].as_str().unwrap()
}

fn be32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes[..4].try_into().unwrap())
}

#[test]
fn chrome_renders_interacts_captures_and_keeps_identity_and_cookies_apart() {
    if !live() {
        return;
    }
    let (base, seen) = site(|path| {
        if path.starts_with("/identity/") {
            return "<body><script>document.body.innerText=JSON.stringify({ua:navigator.userAgent,brands:navigator.userAgentData?.brands ?? []})</script>".into();
        }
        if path == "/check" {
            return "cookies checked".into();
        }
        r#"<html><head><title>Phantom fixture</title></head><body><h1>Rendered fixture</h1><p hidden>HIDDEN SECRET</p><input id="entry"><button id="button" onclick="document.querySelector('#result').textContent=document.querySelector('#entry').value">Apply</button><p id="result">waiting</p><script>document.cookie='phantom=present; Max-Age=3600; Path=/'</script></body></html>"#.into()
    });
    let home = Home::new();
    let page = home.ok(&["open", &base]);
    assert_eq!(page["title"], "Phantom fixture");
    assert!(text(&page).contains("Rendered fixture"));
    assert!(!text(&page).contains("HIDDEN SECRET"));
    let agent = seen.lock().unwrap()[0].headers["user-agent"].clone();
    assert!(agent.contains("Chrome/") && !agent.contains("HeadlessChrome"));

    let refused = home.run("alice", &["type", "nowhere"]).unwrap_err();
    assert!(refused.contains("Nothing editable is focused"), "{refused}");
    let input = page["elements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["tag"] == "input")
        .unwrap();
    home.ok(&["click", input["selector"].as_str().unwrap()]);
    home.ok(&["type", "Phantom typed this"]);
    let clicked = home.ok(&["click", "#button"]);
    assert!(text(&clicked).contains("Phantom typed this"));

    home.ok(&["resize", "--width", "900", "--height", "600"]);
    let shot = home.ok(&["screenshot"]);
    let png = std::fs::read(shot["path"].as_str().unwrap()).unwrap();
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    assert_eq!((be32(&png[16..]), be32(&png[20..])), (900, 600));

    // Headers AND page JavaScript must agree on who the browser is.
    let identity = |name: &str, extra: &[&str]| {
        let path = format!("/identity/{name}");
        let url = format!("{base}{path}");
        let page = home.ok(&[&["open", url.as_str()], extra].concat());
        let js: Value = serde_json::from_str(text(&page)).unwrap();
        let headers = seen
            .lock()
            .unwrap()
            .iter()
            .find(|s| s.path == path)
            .unwrap()
            .headers
            .clone();
        assert_eq!(js["ua"], headers["user-agent"].as_str());
        (js, headers.get("sec-ch-ua").cloned())
    };
    let baseline = identity("default", &[]);
    let custom = identity("custom", &["--user-agent", "PhantomCustom/1.0"]);
    assert_eq!(custom.0["ua"], "PhantomCustom/1.0");
    assert_eq!(custom.0["brands"], serde_json::json!([]));
    assert_eq!(custom.1, None);
    assert_eq!(identity("kept", &[]).0["ua"], "PhantomCustom/1.0");
    assert_eq!(identity("other", &["--session", "other"]), baseline);
    assert_eq!(identity("reset", &["--user-agent="]), baseline);

    // Cookies survive the worker (Chrome flushed its profile) and stay with
    // their persona.
    home.ok(&["stop"]);
    let check = format!("{base}/check");
    home.ok(&["open", &check]);
    home.run("bob", &["open", &check]).unwrap();
    let cookies: Vec<Option<String>> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|s| s.path == "/check")
        .map(|s| s.headers.get("cookie").cloned())
        .collect();
    assert_eq!(cookies, [Some("phantom=present".to_string()), None]);

    // Closing the last tab ends Chrome; the same worker opens another.
    home.ok(&["close"]);
    assert_eq!(text(&home.ok(&["open", &check])), "cookies checked");
}

#[test]
fn actions_return_the_navigated_page_and_failures_keep_the_tab() {
    if !live() {
        return;
    }
    let (base, seen) = site(|path| {
        let (body, wait) = match path.split('?').next().unwrap() {
            "/results" => (
                r#"<p>Results page</p><a id="next" href="/slow">Slow link</a>"#,
                700,
            ),
            "/slow" => ("<p>Slow page arrived</p>", 700),
            // The input's box moves every animation frame; the button sits
            // under a full-page overlay.
            "/" => (
                r##"<form action="/results"><input id="q" name="q"></form><p id="mirror"></p>
<div style="margin-top:400px"><button id="hidden" onclick="fetch('/covered')">Covered</button></div><div style="height:1200px"></div>
<div style="position:fixed;left:0;top:200px;right:0;bottom:0;background:#fff"></div>
<script>const q=document.querySelector('#q');let f=0;(function wiggle(){q.style.marginLeft=(f++%2)+'px';requestAnimationFrame(wiggle)})();
q.addEventListener('input',()=>{document.querySelector('#mirror').textContent='typed:'+q.value});</script>"##,
                0,
            ),
            _ => ("other", 0),
        };
        std::thread::sleep(Duration::from_millis(wait));
        let title = path.split('?').next().unwrap();
        format!("<html><head><title>{title}</title></head><body>{body}</body></html>")
    });
    let home = Home::new();
    let start = format!("{base}/");
    home.ok(&["open", &start]);
    home.ok(&["click", "#q"]);
    assert!(text(&home.ok(&["type", "phantom"])).contains("typed:phantom"));
    let searched = home.ok(&["press", "Enter"]);
    assert!(searched["url"]
        .as_str()
        .unwrap()
        .contains("/results?q=phantom"));
    assert!(text(&searched).contains("Results page"));
    assert!(text(&home.ok(&["click", "#next"])).contains("Slow page arrived"));
    assert_eq!(home.ok(&["screenshot"])["title"], "/slow");
    let missing = home
        .run("alice", &["click", "#does-not-exist"])
        .unwrap_err();
    assert!(missing.contains("(the tab is still open)"), "{missing}");
    let bad = home.run("alice", &["press", "Bogus"]).unwrap_err();
    assert!(bad.contains("virtual key name"), "{bad}");
    assert!(text(&home.ok(&["read"])).contains("Slow page arrived"));

    // A fragment is the same document: it answers at once.
    let same = home.ok(&["open", &format!("{base}/slow")]);
    let fragment = home.ok(&["open", &format!("{base}/slow#part")]);
    assert_eq!(text(&same), text(&fragment));

    home.ok(&["open", &start]);
    let covered = home.run("alice", &["click", "#hidden"]).unwrap_err();
    assert!(covered.contains("still open"), "{covered}");
    assert!(!seen.lock().unwrap().iter().any(|s| s.path == "/covered"));
    let scrolled = home.ok(&["scroll", "--dy", "300"]);
    assert_eq!(scrolled["title"], "/");
}

#[test]
fn only_a_browser_that_starts_is_saved_and_probes_leave_nothing_behind() {
    if !live() {
        return;
    }
    let home = Home::new();
    let settings = home.persona("alice").join("browser");
    let broken = home.0.path().join("broken-chrome");
    std::fs::write(&broken, "not a browser").unwrap();
    let error = home
        .run("alice", &["use", &broken.to_string_lossy()])
        .unwrap_err();
    assert!(error.contains("Not saved: it cannot start"), "{error}");
    let chrome = std::env::var("BUN_CHROME_PATH").ok().or_else(|| {
        let listed = home.ok(&["list"]);
        listed["installed"][0]["path"].as_str().map(String::from)
    });
    if let Some(chrome) = chrome {
        let used = home.ok(&["use", &chrome]);
        assert_eq!(used["path"], chrome.as_str());
        assert_eq!(home.ok(&["list"])["using"]["source"], "preference");
    }
    let left = |dir: &Path| {
        std::fs::read_dir(dir)
            .unwrap()
            .filter(|e| {
                let name = e.as_ref().unwrap().file_name();
                name.to_string_lossy().starts_with("probe-")
            })
            .count()
    };
    assert_eq!(left(&settings), 0);
}

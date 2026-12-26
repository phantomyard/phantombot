//! The browser of a sandboxed turn and Playwright's cached Chromium:
//! tests/browser-broker-live.test.ts and browser-cache-live.test.ts. Opt-in,
//! like `browser_live.rs`: `PHANTOMBOT_BROWSER_LIVE=1`, and for the cache also
//! `PHANTOMBOT_BROWSER_CACHE_LIVE=<PLAYWRIGHT_BROWSERS_PATH>`.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, MAIN_SEPARATOR};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use base64::Engine;
use phantomyard_engine::browser_discovery::{
    browser_candidates, probe_browser, resolve_browser_executable, BrowserSource, DiscoveryHost,
    ProbeFn, ProbeResult, SystemHost,
};
use phantomyard_engine::browser_worker::live_browser_call;
use phantomyard_engine::sandbox::host::PersonaHost;
use phantomyard_engine::sandbox::mcp_server::{invoke_session, SessionInvokeResponse};
use phantomyard_engine::sandbox::session::SecuritySession;
use phantomyard_engine::sandbox::windows::set_windows_app_container_usable_for_tests;
use serde_json::{json, Value};

use crate::{cases, sandboxed, session_on, Case, Dir, NATIVE, WIN};

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";

pub fn cases() -> Vec<Case> {
    if std::env::var("PHANTOMBOT_BROWSER_LIVE").as_deref() != Ok("1") {
        return Vec::new();
    }
    let mut all: Vec<Case> = cases![sandboxed_calls_share_the_turns_browser_and_return_an_image];
    if std::env::var_os("PHANTOMBOT_BROWSER_CACHE_LIVE").is_some() {
        all.extend(cases![a_cached_chromium_is_found_tested_and_renders]);
    }
    all
}

const PAGE: &str = r#"<html><title>Broker fixture</title><body><h1>Sandbox browser</h1><input id="entry"><button id="apply" onclick="document.getElementById('result').textContent=document.getElementById('entry').value">Apply</button><p id="result">ready</p><script>document.cookie="turn=private; Max-Age=3600; Path=/"</script></body></html>"#;

/// Request headers by path.
type Seen = Arc<Mutex<HashMap<String, HashMap<String, String>>>>;

fn site() -> (String, Seen) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Seen::default();
    let log = Arc::clone(&seen);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let log = Arc::clone(&log);
            std::thread::spawn(move || {
                let (mut head, mut chunk) = (Vec::new(), [0u8; 4096]);
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut chunk) {
                        Ok(n) if n > 0 => head.extend_from_slice(&chunk[..n]),
                        _ => return,
                    }
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                let path = head.split(' ').nth(1).unwrap_or_default().to_string();
                let headers = head
                    .lines()
                    .skip(1)
                    .filter_map(|l| l.split_once(": "))
                    .map(|(k, v)| (k.to_ascii_lowercase(), v.to_string()))
                    .collect();
                log.lock().unwrap().insert(path, headers);
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{PAGE}",
                    PAGE.len()
                );
            });
        }
    });
    (base, seen)
}

fn header(seen: &Seen, path: &str, name: &str) -> Option<String> {
    seen.lock().unwrap().get(path)?.get(name).cloned()
}

fn browser(session: &SecuritySession, request: Value) -> SessionInvokeResponse {
    let operation = json!({ "kind": "browser", "request": request });
    let body = json!({ "kind": "broker", "operation": operation });
    invoke_session(session.descriptor(), &body, None).unwrap()
}

fn sandboxed_calls_share_the_turns_browser_and_return_an_image() {
    // An AppContainer cannot reach the session on host loopback; Windows runs
    // this unconfined, as its shipped builds with a closed NUL do.
    set_windows_app_container_usable_for_tests(WIN.then_some(false));
    let root = Dir::new();
    let turns = root.path().join("browser-turns");
    let stale = root.file("browser-turns/turn-stale-fixture/profile-data", "abandoned");
    let old = SystemTime::now() - Duration::from_secs(2 * 60 * 60);
    let folder = stale.parent().unwrap();
    set_mtime(folder, old);
    let sentinel = root.file("host-sentinel", "unchanged");
    let (base, seen) = site();
    let open = || session_on(&root, None, Arc::new(PersonaHost::new(root.path())));
    let turn = open();
    let workspace = turn.descriptor().workspace.clone();
    let program = workspace.join(if WIN {
        "browser-cli.exe"
    } else {
        "browser-cli"
    });
    std::fs::copy(NATIVE, &program).unwrap();
    // The host must never keep its browser profile under a folder the sandbox
    // can replace with a link to somewhere else on the host.
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.path(), workspace.join("browser")).unwrap();
    let command = |suffix: &str| {
        let line = format!("\"{}\" browser {suffix}", program.display());
        let (code, output) = sandboxed(&turn, &line);
        assert_eq!(code, 0, "{suffix}: {output}");
        output
    };
    assert!(command(&format!("open {base}")).contains("Sandbox browser"));
    // Each call is a new sandbox process group; the browser on the host must
    // survive between them.
    assert!(command("read").contains("Sandbox browser"));
    command("click \"#entry\"");
    command("type \"typed-through-broker\"");
    assert!(command("click \"#apply\"").contains("typed-through-broker"));
    let agent = |path: &str| header(&seen, path, "user-agent").unwrap();
    command(&format!(
        "open {base}/ua-custom --user-agent \"BrokerCustom/1.0\""
    ));
    assert_eq!(agent("/ua-custom"), "BrokerCustom/1.0");
    command(&format!("open {base}/ua-retained"));
    assert_eq!(agent("/ua-retained"), "BrokerCustom/1.0");
    command(&format!("open {base}/ua-reset --user-agent \"\""));
    assert!(agent("/ua-reset").contains("Chrome/"));
    assert!(!agent("/ua-reset").contains("HeadlessChrome"));

    let shot = browser(&turn, json!({ "action": "screenshot" }));
    assert!(shot.ok, "{}", shot.text);
    let shot: Value = serde_json::from_str(&shot.text).unwrap();
    let image = shot["image"]["data"].as_str().unwrap();
    let image = base64::engine::general_purpose::STANDARD.decode(image);
    assert!(image.unwrap().starts_with(PNG));
    let saved = Path::new(shot["result"]["path"].as_str().unwrap());
    assert!(saved.starts_with(&workspace), "{}", saved.display());
    assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "unchanged");
    let file = json!({ "action": "open", "url": "file:///etc/passwd" });
    assert!(!browser(&turn, file).ok);

    // The abandoned turn is gone, this one's own folder is there.
    assert!(!stale.exists());
    let folders = || std::fs::read_dir(&turns).unwrap().count();
    assert_eq!(folders(), 1);
    let own = std::fs::read_dir(&turns).unwrap().next().unwrap();
    let endpoint = own.unwrap().path().join("endpoint.json");
    assert!(endpoint.exists());

    let other = open();
    let check = json!({ "action": "open", "url": format!("{base}/isolation-check") });
    let opened = browser(&other, check);
    assert!(opened.ok, "{}", opened.text);
    assert_eq!(header(&seen, "/isolation-check", "cookie"), None);
    assert_eq!(folders(), 2);
    other.close();
    assert!(command("read").contains("Sandbox browser"));
    turn.close();
    assert!(!endpoint.exists());
    set_windows_app_container_usable_for_tests(WIN.then_some(true));
}

fn set_mtime(folder: &Path, at: SystemTime) {
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_BACKUP_SEMANTICS opens a folder.
        options.write(true).custom_flags(0x0200_0000);
    }
    options.open(folder).unwrap().set_modified(at).unwrap();
}

/// Only what is under `cache` exists: a runner's own Chrome must not do.
struct CacheOnly {
    cache: String,
    host: SystemHost,
}

impl CacheOnly {
    fn new(cache: &Path) -> Self {
        let mut env: HashMap<String, String> = std::env::vars().collect();
        env.remove("BUN_CHROME_PATH");
        let cache = cache.to_string_lossy().into_owned();
        env.insert("PLAYWRIGHT_BROWSERS_PATH".into(), cache.clone());
        CacheOnly {
            cache: format!("{cache}{MAIN_SEPARATOR}"),
            host: SystemHost::with_env(env),
        }
    }
}

impl DiscoveryHost for CacheOnly {
    fn platform(&self) -> &str {
        self.host.platform()
    }
    fn env(&self, name: &str) -> Option<String> {
        self.host.env(name)
    }
    fn is_file(&self, path: &str) -> bool {
        path.starts_with(&self.cache) && self.host.is_file(path)
    }
    fn which(&self, _name: &str) -> Option<String> {
        None
    }
    fn directories(&self, path: &str) -> Vec<String> {
        self.host.directories(path)
    }
    fn realpath(&self, path: &str) -> String {
        self.host.realpath(path)
    }
    fn head(&self, path: &str) -> String {
        self.host.head(path)
    }
}

struct RealProbe;

impl ProbeFn for RealProbe {
    fn probe(&self, executable: &str, root: &str) -> Result<ProbeResult, String> {
        probe_browser(executable, root)
    }
}

fn a_cached_chromium_is_found_tested_and_renders() {
    let cache = std::env::var_os("PHANTOMBOT_BROWSER_CACHE_LIVE").unwrap();
    let cache = std::path::absolute(cache).unwrap();
    let root = Dir::new();
    let resolve = |settings: &Path, host: &CacheOnly| {
        let settings = settings.to_string_lossy();
        resolve_browser_executable(&settings, &settings, host, &RealProbe)
    };
    let detected = |settings: &Path| {
        let text = std::fs::read_to_string(settings.join("detected.json")).ok()?;
        let saved: Value = serde_json::from_str(&text).unwrap();
        saved["path"].as_str().map(str::to_string)
    };
    let host = CacheOnly::new(&cache);
    let candidates = browser_candidates(&host);
    let selected = resolve(root.path(), &host).unwrap();
    assert_eq!(selected.source, BrowserSource::Probed);
    let chrome = selected.path.unwrap();
    assert!(candidates.iter().any(|c| c.path == chrome));
    assert_eq!(detected(root.path()).as_deref(), Some(chrome.as_str()));
    let again = resolve(root.path(), &host).unwrap();
    assert_eq!(again.source, BrowserSource::Detected);

    // The worker takes the saved choice, not the runner's own Chrome.
    let own = std::env::var_os("BUN_CHROME_PATH");
    std::env::remove_var("BUN_CHROME_PATH");
    let (base, _) = site();
    let call = |request: Value| live_browser_call(root.path(), &request, None, None);
    let page = call(json!({ "action": "open", "url": base }));
    let shot = call(json!({ "action": "screenshot" }));
    let _ = call(json!({ "action": "stop" }));
    if let Some(own) = own {
        std::env::set_var("BUN_CHROME_PATH", own);
    }
    let log = std::fs::read_to_string(root.path().join("worker.log")).unwrap_or_default();
    let page = page.unwrap_or_else(|e| panic!("{e}\n{log}"));
    assert!(page["text"].as_str().unwrap().contains("Sandbox browser"));
    let shot = std::fs::read(shot.unwrap()["path"].as_str().unwrap()).unwrap();
    assert!(shot.starts_with(PNG));

    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let executable = std::fs::Permissions::from_mode(0o755);
        // A newer revision whose helper is not set up: refused only where user
        // namespaces are restricted, and never saved then.
        let fresh = root.path().join("fresh-cache");
        let broken = fresh.join("chromium-999999").join("chrome-linux64");
        std::fs::create_dir_all(broken.parent().unwrap()).unwrap();
        let copied = std::process::Command::new("cp")
            .arg("-r")
            .arg(Path::new(&chrome).parent().unwrap())
            .arg(&broken)
            .status();
        assert!(copied.unwrap().success());
        let helper = broken.join("chrome-sandbox");
        let body = std::fs::read(broken.join("chrome_sandbox"))
            .or_else(|_| std::fs::read(&helper))
            .unwrap();
        let _ = std::fs::remove_file(&helper);
        std::fs::write(&helper, body).unwrap();
        std::fs::set_permissions(&helper, executable.clone()).unwrap();
        let host = CacheOnly::new(&fresh);
        let settings = root.path().join("fresh-settings");
        match resolve(&settings, &host) {
            Ok(found) => {
                let path = broken.join("chrome").to_string_lossy().into_owned();
                assert_eq!(found.path, Some(path));
            }
            Err(error) => {
                assert!(error.contains("chrome-sandbox"), "{error}");
                assert_eq!(detected(&settings), None);
            }
        }
        // One that cannot start at all falls through to the older revision.
        std::fs::write(broken.join("chrome"), "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(broken.join("chrome"), executable).unwrap();
        let working = fresh.join("chromium-1").join("chrome-linux64");
        std::fs::create_dir_all(&working).unwrap();
        symlink(&chrome, working.join("chrome")).unwrap();
        let settings = root.path().join("fallback-settings");
        let found = resolve(&settings, &host).unwrap().path.unwrap();
        assert_eq!(Path::new(&found), working.join("chrome"));
        assert_eq!(detected(&settings), Some(found));
    }
}

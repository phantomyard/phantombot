//! The live Chrome behind [`crate::browser_session`]: what `Bun.WebView`'s
//! chrome backend does for the TypeScript engine (`src/browser/session.ts`),
//! R7.
//!
//! One worker process owns one Chrome, launched on the first tab and driven
//! over `--remote-debugging-pipe` (NUL-terminated JSON on fds 3 and 4). A pipe,
//! never a debugging port: a port is reachable by every local process,
//! including a sandboxed turn, and would hand it the persona's cookies.
//!
//! The launch argv, the CDP methods and parameters, the in-page wait scripts,
//! the key table and the error texts were recorded from Bun 1.4.2's own
//! traffic, so a page sees the same requests from either engine.
//!
//! Recorded divergences:
//!   - A navigation inside the current document (`#fragment`) has no load event.
//!     Bun waits for one until the operation times out and the tab is closed;
//!     here it resolves at once.
//!   - A second Chrome may be launched after the first one is gone. Bun refuses
//!     that within one process; the worker still exits on `chrome_gone`.

use std::cell::Cell;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{json, Map, Value};

use crate::browser_session::{
    BrowserSessionHost, BrowserView, RunOutcome, SessionClock, ViewOptions,
};

/// Chrome exited, or never started: its end of the pipe closed.
pub const PIPE_CLOSED: &str = "Chrome process closed the pipe";
pub const VIEW_CLOSED: &str = "WebView is closed";
/// Raised inside an operation whose deadline passed; the session reports the
/// timeout itself ([`RunOutcome::TimedOut`]).
const DEADLINE_PASSED: &str = "Browser operation deadline passed";

/// `view.scrollTo(selector, { timeout })`.
const SCROLL_SCRIPT: &str = r#"(async (sel, timeout, block) => {
const deadline = performance.now() + timeout;
for (;;) {
  const el = document.querySelector(sel);
  if (el) { el.scrollIntoView({ block, behavior: 'instant' }); return; }
  if (performance.now() > deadline) throw "timeout waiting for '" + sel + "'";
  await new Promise(f => requestAnimationFrame(f));
}
})"#;

/// `view.click(selector, { timeout })`: wait for a visible, stable, topmost box
/// and return its center.
const CLICK_SCRIPT: &str = r#"(async (sel, timeout) => {
const deadline = performance.now() + timeout;
let last;
for (;;) {
  const el = document.querySelector(sel);
  if (el) {
    const r = el.getBoundingClientRect();
    const cx = r.left + r.width / 2, cy = r.top + r.height / 2;
    if (r.width > 0 && r.height > 0 && cx >= 0 && cy >= 0 && cx < innerWidth && cy < innerHeight) {
      if (last && last.l === r.left && last.t === r.top && last.w === r.width && last.h === r.height) {
        const hit = document.elementFromPoint(cx, cy);
        if (hit === el || el.contains(hit)) return [cx, cy];
      }
      last = { l: r.left, t: r.top, w: r.width, h: r.height };
    } else last = undefined;
  } else last = undefined;
  if (performance.now() > deadline) throw "timeout waiting for '" + sel + "' to be actionable";
  await new Promise(f => requestAnimationFrame(f));
}
})"#;

/// Bun's launch argv, then the caller's (`chromeArgv()`).
pub fn launch_args(data_directory: &Path, extra: &[String]) -> Vec<String> {
    let mut args = vec![format!("--user-data-dir={}", data_directory.display())];
    args.extend(
        [
            "--remote-debugging-pipe",
            "--headless",
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-gpu",
            "--disable-extensions",
            "--disable-background-networking",
            "--disable-background-timer-throttling",
            "--disable-backgrounding-occluded-windows",
            "--disable-renderer-backgrounding",
            "--disable-ipc-flooding-protection",
            "--no-startup-window",
        ]
        .map(String::from),
    );
    args.extend(extra.iter().cloned());
    args
}

/// One step of a tab's main-frame navigation.
#[derive(Debug, PartialEq)]
enum NavStep {
    Commit(String),
    Load,
}

/// More commits than this in one navigation is a redirect loop.
const MAX_NAV_STEPS: usize = 256;

struct Watch {
    frame: String,
    navigating: bool,
    stopped: bool,
}

/// What the pipe reader keeps per tab. Bounded: a page cannot grow it.
struct Tab {
    main_frame: String,
    url: String,
    steps: Vec<NavStep>,
    watch: Option<Watch>,
    detached: bool,
}

impl Tab {
    fn new(main_frame: String) -> Self {
        Tab {
            main_frame,
            url: String::new(),
            steps: Vec::new(),
            watch: None,
            detached: false,
        }
    }

    fn event(&mut self, method: &str, params: &Value) {
        let frame = params.get("frameId").and_then(Value::as_str);
        match method {
            "Page.frameNavigated" => {
                let f = &params["frame"];
                if f["id"].as_str() != Some(self.main_frame.as_str()) {
                    return;
                }
                self.url = f["url"].as_str().unwrap_or("").to_string();
                if self.steps.len() < MAX_NAV_STEPS {
                    let loader = f["loaderId"].as_str().unwrap_or("").to_string();
                    self.steps.push(NavStep::Commit(loader));
                }
            }
            "Page.navigatedWithinDocument" if frame == Some(self.main_frame.as_str()) => {
                self.url = params["url"].as_str().unwrap_or("").to_string();
            }
            "Page.loadEventFired" if self.steps.last() != Some(&NavStep::Load) => {
                self.steps.push(NavStep::Load);
            }
            "Page.frameRequestedNavigation" | "Page.frameStartedLoading" => {
                if let Some(w) = self.watch.as_mut() {
                    w.navigating |= frame == Some(w.frame.as_str());
                }
            }
            "Page.frameStoppedLoading" => {
                if let Some(w) = self.watch.as_mut() {
                    w.stopped |= w.navigating && frame == Some(w.frame.as_str());
                }
            }
            _ => {}
        }
    }

    /// The document `loader` committed and a load event followed it.
    fn loaded(&self, loader: &str) -> bool {
        self.steps
            .iter()
            .position(|s| matches!(s, NavStep::Commit(l) if l == loader))
            .is_some_and(|i| self.steps[i..].contains(&NavStep::Load))
    }
}

#[derive(Default)]
struct State {
    closed: bool,
    /// Calls waiting for a reply; the reader fills in only ids listed here.
    replies: HashMap<u64, Option<Value>>,
    /// By CDP session id.
    tabs: HashMap<String, Tab>,
}

impl State {
    fn message(&mut self, message: Value) {
        if let Some(id) = message.get("id").and_then(Value::as_u64) {
            if let Some(slot) = self.replies.get_mut(&id) {
                *slot = Some(message);
            }
            return;
        }
        let method = message["method"].as_str().unwrap_or("");
        let params = &message["params"];
        if method == "Target.detachedFromTarget" {
            if let Some(tab) = params["sessionId"]
                .as_str()
                .and_then(|s| self.tabs.get_mut(s))
            {
                tab.detached = true;
            }
            return;
        }
        if let Some(tab) = message["sessionId"]
            .as_str()
            .and_then(|s| self.tabs.get_mut(s))
        {
            tab.event(method, params);
        }
    }
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn read(&self, pipe: impl std::io::Read) {
        let mut pipe = BufReader::new(pipe);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match pipe.read_until(0, &mut buf) {
                Ok(n) if n > 0 && buf.last() == Some(&0) => {
                    if let Ok(message) = serde_json::from_slice(&buf[..n - 1]) {
                        self.lock().message(message);
                        self.wake.notify_all();
                    }
                }
                _ => break,
            }
        }
        self.lock().closed = true;
        self.wake.notify_all();
    }
}

/// One running Chrome and its debugging pipe.
pub struct Chrome {
    shared: Arc<Shared>,
    writer: Mutex<Option<File>>,
    child: Mutex<Option<Child>>,
    next_id: AtomicU64,
}

impl Chrome {
    /// Launch `executable` on `data_directory`. A program that starts and exits
    /// is reported by the first call ([`PIPE_CLOSED`]).
    pub fn launch(
        executable: &str,
        data_directory: &Path,
        argv: &[String],
    ) -> Result<Arc<Chrome>, String> {
        let mut command = Command::new(executable);
        command
            .args(launch_args(data_directory, argv))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        let (child, writer, reader) = pipe::spawn(command).map_err(|e| {
            format!(
                "Failed to spawn Chrome at {executable}: {e} (set BUN_CHROME_PATH, or install Chrome/Chromium)"
            )
        })?;
        let shared = Arc::new(Shared::default());
        let events = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("chrome-pipe".into())
            .spawn(move || events.read(reader))
            .map_err(|e| e.to_string())?;
        Ok(Arc::new(Chrome {
            shared,
            writer: Mutex::new(Some(writer)),
            child: Mutex::new(Some(child)),
            next_id: AtomicU64::new(1),
        }))
    }

    pub fn is_closed(&self) -> bool {
        self.shared.lock().closed
    }

    fn send(&self, id: u64, session: Option<&str>, method: &str, params: Value) -> bool {
        let mut message = Map::new();
        message.insert("id".into(), json!(id));
        message.insert("method".into(), json!(method));
        if let Some(session) = session {
            message.insert("sessionId".into(), json!(session));
        }
        message.insert("params".into(), params);
        let mut bytes = Value::Object(message).to_string().into_bytes();
        bytes.push(0);
        let mut writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        writer
            .as_mut()
            .is_some_and(|w| w.write_all(&bytes).and_then(|()| w.flush()).is_ok())
    }

    /// Block until `ready` yields, Chrome dies, or `until` passes (`None`).
    fn wait<T>(
        &self,
        until: Option<Instant>,
        mut ready: impl FnMut(&mut State) -> Option<T>,
    ) -> Result<Option<T>, String> {
        let mut state = self.shared.lock();
        loop {
            if let Some(value) = ready(&mut state) {
                return Ok(Some(value));
            }
            if state.closed {
                return Err(PIPE_CLOSED.into());
            }
            let left = match until {
                Some(until) => match until.checked_duration_since(Instant::now()) {
                    Some(left) if !left.is_zero() => left,
                    _ => return Ok(None),
                },
                None => Duration::from_secs(60),
            };
            state = self
                .shared
                .wake
                .wait_timeout(state, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// One CDP call: its `result`, or the protocol error's message.
    pub fn call(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
        deadline: Option<Instant>,
    ) -> Result<Value, String> {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(DEADLINE_PASSED.into());
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.shared.lock().replies.insert(id, None);
        let reply = if self.send(id, session, method, params) {
            self.wait(deadline, |state| {
                if let Some(reply) = state.replies.get_mut(&id).and_then(Option::take) {
                    return Some(Ok(reply));
                }
                let detached = session
                    .and_then(|s| state.tabs.get(s))
                    .is_some_and(|tab| tab.detached);
                detached.then(|| Err(VIEW_CLOSED.to_string()))
            })
        } else {
            Err(PIPE_CLOSED.into())
        };
        self.shared.lock().replies.remove(&id);
        let mut reply = reply?.ok_or(DEADLINE_PASSED)??;
        if let Some(error) = reply.get("error") {
            return Err(error["message"].as_str().unwrap_or("CDP error").to_string());
        }
        Ok(reply["result"].take())
    }

    /// `closeAll()`: kill Chrome and close the pipe, which also ends a Chrome
    /// that a wrapper script started as its own child.
    pub fn kill(&self) {
        let child = self.child.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(mut child) = child {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.writer.lock().unwrap_or_else(|e| e.into_inner()).take();
        self.shared.lock().closed = true;
        self.shared.wake.notify_all();
    }
}

impl Drop for Chrome {
    fn drop(&mut self) {
        self.kill();
    }
}

/// The worker's single Chrome: launched by the first tab, and killable from
/// another thread while a tab operation is waiting on it.
pub struct ChromeSlot {
    executable: Option<String>,
    chrome: Mutex<Option<Arc<Chrome>>>,
    ended: AtomicBool,
}

impl ChromeSlot {
    pub fn new(executable: Option<String>) -> Arc<Self> {
        Arc::new(ChromeSlot {
            executable,
            chrome: Mutex::new(None),
            ended: AtomicBool::new(false),
        })
    }

    fn get(&self, options: &ViewOptions) -> Result<Arc<Chrome>, String> {
        let mut slot = self.chrome.lock().unwrap_or_else(|e| e.into_inner());
        if self.ended.load(Ordering::SeqCst) {
            return Err(VIEW_CLOSED.into());
        }
        if let Some(chrome) = slot.as_ref().filter(|c| !c.is_closed()) {
            return Ok(Arc::clone(chrome));
        }
        let executable = self
            .executable
            .as_deref()
            .ok_or("Failed to spawn Chrome (set BUN_CHROME_PATH, or install Chrome/Chromium)")?;
        let chrome = Chrome::launch(executable, &options.data_directory, &options.argv)?;
        *slot = Some(Arc::clone(&chrome));
        Ok(chrome)
    }

    pub fn kill(&self) {
        let chrome = self.chrome.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(chrome) = chrome {
            chrome.kill();
        }
    }

    /// Kill Chrome and refuse to launch another: the worker is going away.
    pub fn end(&self) {
        self.ended.store(true, Ordering::SeqCst);
        self.kill();
    }
}

/// The current operation's deadline, shared by the host and its tabs: the
/// synchronous stand-in for `Promise.race([op, timeout])`.
type Deadline = Rc<Cell<Option<Instant>>>;

/// `Bun.WebView` for [`crate::browser_session::BrowserSessions`].
pub struct LiveSessionHost {
    slot: Arc<ChromeSlot>,
    deadline: Deadline,
}

impl LiveSessionHost {
    pub fn new(slot: Arc<ChromeSlot>) -> Self {
        LiveSessionHost {
            slot,
            deadline: Rc::default(),
        }
    }
}

impl SessionClock for LiveSessionHost {
    fn sleep_ms(&mut self, ms: u64) {
        let mut time = Duration::from_millis(ms);
        if let Some(deadline) = self.deadline.get() {
            time = time.min(deadline.saturating_duration_since(Instant::now()));
        }
        std::thread::sleep(time);
    }
    fn now_ms(&mut self) -> f64 {
        crate::js::now_ms()
    }
    fn random_uuid(&mut self) -> String {
        crate::memory::store::random_uuid()
    }
}

impl BrowserSessionHost for LiveSessionHost {
    fn chrome_argv(&mut self) -> Vec<String> {
        crate::browser_discovery::chrome_argv(crate::browser_discovery::js_platform())
            .into_iter()
            .map(String::from)
            .collect()
    }

    /// Chrome starts with the first navigation, so a launch failure is reported
    /// as `Chrome failed to start`, inside the operation's timeout.
    fn create_view(&mut self, options: &ViewOptions) -> Result<Box<dyn BrowserView>, String> {
        Ok(Box::new(ChromeView {
            slot: Arc::clone(&self.slot),
            deadline: Rc::clone(&self.deadline),
            size: (options.width, options.height),
            options: options.clone(),
            tab: None,
            title: String::new(),
            closed: false,
        }))
    }

    fn close_all_browsers(&mut self) {
        self.slot.kill();
    }

    fn run_with_timeout(
        &mut self,
        timeout_ms: u64,
        op: &mut dyn FnMut(&mut dyn SessionClock) -> Result<Value, String>,
    ) -> RunOutcome {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let outer = self.deadline.replace(Some(deadline));
        let result = op(self);
        self.deadline.set(outer);
        if result.is_err() && Instant::now() >= deadline {
            return RunOutcome::TimedOut;
        }
        RunOutcome::Done(result)
    }
}

struct TabHandle {
    chrome: Arc<Chrome>,
    session: String,
    target: String,
}

/// One tab.
pub struct ChromeView {
    slot: Arc<ChromeSlot>,
    deadline: Deadline,
    options: ViewOptions,
    size: (f64, f64),
    tab: Option<TabHandle>,
    title: String,
    closed: bool,
}

/// `event.key`, the text it types, and `windowsVirtualKeyCode`. Bun knows these
/// names and any single character.
fn key_event(key: &str) -> Option<(&str, &str, u32)> {
    Some(match key {
        "Enter" => ("Enter", "\r", 13),
        "Tab" => ("Tab", "\t", 9),
        "Space" => (" ", " ", 32),
        "Backspace" => ("Backspace", "", 8),
        "Delete" => ("Delete", "", 46),
        "Escape" => ("Escape", "", 27),
        "ArrowLeft" => ("ArrowLeft", "", 37),
        "ArrowUp" => ("ArrowUp", "", 38),
        "ArrowRight" => ("ArrowRight", "", 39),
        "ArrowDown" => ("ArrowDown", "", 40),
        "PageUp" => ("PageUp", "", 33),
        "PageDown" => ("PageDown", "", 34),
        "End" => ("End", "", 35),
        "Home" => ("Home", "", 36),
        _ if key.chars().count() == 1 => (key, key, 0),
        _ => return None,
    })
}

/// `error.message` of a thrown page value: the `Error`'s own message without
/// its class name and stack, or the primitive as text.
fn exception_message(details: &Value) -> String {
    let exception = &details["exception"];
    if exception["subtype"] == "error" {
        let text = exception["description"].as_str().unwrap_or("");
        let text = text.split("\n    at ").next().unwrap_or(text);
        return match text.split_once(": ") {
            Some((class, message)) if class.chars().all(|c| c.is_ascii_alphanumeric()) => {
                message.to_string()
            }
            _ => text.to_string(),
        };
    }
    if let Some(text) = exception["value"].as_str() {
        return text.to_string();
    }
    exception["description"]
        .as_str()
        .or(details["text"].as_str())
        .unwrap_or("Uncaught")
        .to_string()
}

impl ChromeView {
    fn tab(&mut self) -> Result<&TabHandle, String> {
        if self.closed {
            return Err(VIEW_CLOSED.into());
        }
        if self.tab.is_none() {
            let deadline = self.deadline.get();
            let chrome = self.slot.get(&self.options)?;
            let created = chrome.call(
                None,
                "Target.createTarget",
                json!({
                    "url": "about:blank",
                    "newWindow": true,
                    "width": self.options.width as u32,
                    "height": self.options.height as u32,
                }),
                deadline,
            )?;
            let target = created["targetId"].as_str().unwrap_or("").to_string();
            let attached = chrome.call(
                None,
                "Target.attachToTarget",
                json!({ "targetId": target, "flatten": true }),
                deadline,
            )?;
            let session = attached["sessionId"].as_str().unwrap_or("").to_string();
            // A page target's main frame has the target's own id.
            chrome
                .shared
                .lock()
                .tabs
                .insert(session.clone(), Tab::new(target.clone()));
            // Kept before the enables, so a failure here still closes it.
            self.tab = Some(TabHandle {
                chrome,
                session,
                target,
            });
            self.send("Page.enable", json!({}))?;
            self.send("Runtime.enable", json!({}))?;
        }
        self.tab.as_ref().ok_or_else(|| VIEW_CLOSED.into())
    }

    fn send(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let deadline = self.deadline.get();
        let tab = self.tab()?;
        tab.chrome
            .call(Some(&tab.session), method, params, deadline)
    }

    fn run(&mut self, expression: String, promise: bool) -> Result<Value, String> {
        let mut params = json!({ "expression": expression, "returnByValue": true });
        if promise {
            params["awaitPromise"] = json!(true);
        }
        let mut reply = self.send("Runtime.evaluate", params)?;
        if let Some(details) = reply.get("exceptionDetails") {
            return Err(exception_message(details));
        }
        Ok(reply["result"]["value"].take())
    }

    /// Wait on this tab's page events for at most `ms`; true when `ready` held.
    fn wait_tab(&self, ms: Option<u64>, ready: impl Fn(&Tab) -> bool) -> Result<bool, String> {
        let Some(tab) = &self.tab else {
            return Ok(false);
        };
        let limit = ms.map(|ms| Instant::now() + Duration::from_millis(ms));
        let until = match (limit, self.deadline.get()) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let found = tab.chrome.wait(until, |state| {
            let t = state.tabs.get(&tab.session)?;
            if t.detached {
                return Some(false);
            }
            ready(t).then_some(true)
        })?;
        Ok(found == Some(true))
    }

    fn with_tab(&self, f: impl FnOnce(&mut Tab)) {
        if let Some(tab) = &self.tab {
            if let Some(t) = tab.chrome.shared.lock().tabs.get_mut(&tab.session) {
                f(t);
            }
        }
    }

    fn mouse(&mut self, kind: &str, x: f64, y: f64) -> Result<(), String> {
        self.send(
            "Input.dispatchMouseEvent",
            json!({ "type": kind, "x": x, "y": y, "button": "left", "clickCount": 1, "modifiers": 0 }),
        )?;
        Ok(())
    }
}

impl BrowserView for ChromeView {
    fn url(&self) -> String {
        let mut url = String::new();
        self.with_tab(|t| url.clone_from(&t.url));
        url
    }

    fn title(&self) -> String {
        self.title.clone()
    }

    fn navigate(&mut self, url: &str) -> Result<Value, String> {
        self.tab()?;
        self.with_tab(|t| t.steps.clear());
        let reply = self.send("Page.navigate", json!({ "url": url }))?;
        if let Some(error) = reply["errorText"].as_str().filter(|e| !e.is_empty()) {
            return Err(error.to_string());
        }
        // No loader: a navigation within the document, already done.
        if let Some(loader) = reply["loaderId"].as_str().filter(|l| !l.is_empty()) {
            if !self.wait_tab(None, |t| t.loaded(loader))? {
                return Err(DEADLINE_PASSED.into());
            }
        }
        if let Ok(title) = self.run("document.title".into(), false) {
            self.title = title.as_str().unwrap_or("").to_string();
        }
        Ok(Value::Null)
    }

    fn evaluate(&mut self, script: &str) -> Result<Value, String> {
        self.run(format!("(async()=>{{return await ({script})}})()"), true)
    }

    fn cdp(&mut self, method: &str, params: Option<Value>) -> Result<Value, String> {
        self.send(method, params.unwrap_or_else(|| json!({})))
    }

    fn screenshot(&mut self) -> Result<Vec<u8>, String> {
        let reply = self.send(
            "Page.captureScreenshot",
            json!({ "format": "png", "quality": 80 }),
        )?;
        base64::engine::general_purpose::STANDARD
            .decode(reply["data"].as_str().unwrap_or(""))
            .map_err(|e| e.to_string())
    }

    fn click_selector(&mut self, selector: &str, timeout_ms: u64) -> Result<(), String> {
        let point = self.run(
            format!("{CLICK_SCRIPT}({},{timeout_ms})", json!(selector)),
            true,
        )?;
        match (point[0].as_f64(), point[1].as_f64()) {
            (Some(x), Some(y)) => self.click_point(x, y),
            _ => Err(format!("no click point for '{selector}'")),
        }
    }

    fn click_point(&mut self, x: f64, y: f64) -> Result<(), String> {
        self.mouse("mousePressed", x, y)?;
        self.mouse("mouseReleased", x, y)
    }

    fn type_text(&mut self, text: &str) -> Result<(), String> {
        self.send("Input.insertText", json!({ "text": text }))?;
        Ok(())
    }

    fn press(&mut self, key: &str) -> Result<(), String> {
        let (name, text, code) = key_event(key).ok_or_else(|| {
            format!("The argument 'key' must be a virtual key name (Enter, Tab, Escape, Arrow*, etc.) or a single character. Received '{key}'")
        })?;
        let kind = if text.is_empty() {
            "rawKeyDown"
        } else {
            "keyDown"
        };
        self.send(
            "Input.dispatchKeyEvent",
            json!({ "type": kind, "key": name, "text": text, "windowsVirtualKeyCode": code, "modifiers": 0 }),
        )?;
        self.send(
            "Input.dispatchKeyEvent",
            json!({ "type": "keyUp", "key": name, "windowsVirtualKeyCode": code, "modifiers": 0 }),
        )?;
        Ok(())
    }

    fn scroll(&mut self, dx: f64, dy: f64) -> Result<(), String> {
        let (width, height) = self.size;
        self.send(
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseWheel", "x": width / 2.0, "y": height / 2.0, "deltaX": dx, "deltaY": dy }),
        )?;
        Ok(())
    }

    fn scroll_to(&mut self, selector: &str, timeout_ms: u64) -> Result<(), String> {
        self.run(
            format!(
                "{SCROLL_SCRIPT}({},{timeout_ms},\"center\")",
                json!(selector)
            ),
            true,
        )?;
        Ok(())
    }

    fn resize(&mut self, width: f64, height: f64) -> Result<(), String> {
        self.send(
            "Emulation.setDeviceMetricsOverride",
            json!({ "width": width as u32, "height": height as u32, "deviceScaleFactor": 1, "mobile": false }),
        )?;
        self.size = (width, height);
        Ok(())
    }

    fn close(&mut self) {
        self.closed = true;
        if let Some(tab) = self.tab.take() {
            tab.chrome.shared.lock().tabs.remove(&tab.session);
            let id = tab.chrome.next_id.fetch_add(1, Ordering::Relaxed);
            tab.chrome.send(
                id,
                None,
                "Target.closeTarget",
                json!({ "targetId": tab.target }),
            );
        }
    }

    fn event_listeners(&self) -> bool {
        true
    }

    fn arm_navigation(&mut self, frame: &str) {
        let watch = Watch {
            frame: frame.to_string(),
            navigating: false,
            stopped: false,
        };
        self.with_tab(|t| t.watch = Some(watch));
    }

    fn navigation_started(&mut self, grace_ms: u64) -> bool {
        self.wait_tab(Some(grace_ms), |t| {
            t.watch.as_ref().is_some_and(|w| w.navigating)
        })
        .unwrap_or(false)
    }

    fn wait_navigation_stop(&mut self, wait_ms: u64) {
        let _ = self.wait_tab(Some(wait_ms), |t| {
            t.watch.as_ref().is_some_and(|w| w.stopped)
        });
    }

    fn disarm_navigation(&mut self) {
        self.with_tab(|t| t.watch = None);
    }
}

/// `runBrowserProbe(executable, dir)`: launch, evaluate one script, ask Chrome
/// to exit. The parent (`probe_browser`) bounds it in time.
pub fn run_browser_probe(executable: &str, dir: &str) -> Result<(), String> {
    let slot = ChromeSlot::new(Some(executable.to_string()));
    let mut host = LiveSessionHost::new(Arc::clone(&slot));
    let options = ViewOptions {
        argv: host.chrome_argv(),
        data_directory: PathBuf::from(dir),
        width: 320.0,
        height: 240.0,
    };
    let mut view = host.create_view(&options)?;
    let result = (|| {
        view.navigate("about:blank")?;
        if view.evaluate("1 + 1")?.as_f64() != Some(2.0) {
            return Err("Chrome did not evaluate a script".to_string());
        }
        println!("phantombot-browser-probe-ok");
        Ok(())
    })();
    // Ask Chrome to exit itself (a wrapper script would survive the kill of its
    // direct child), bounded, then force-clean.
    if result.is_ok() {
        let _ = host.run_with_timeout(3_000, &mut |_| view.cdp("Browser.close", None));
    }
    slot.end();
    result
}

/// Bun's own search, used when discovery knows no installed browser: `chrome`
/// on PATH, then the newest headless shell in Playwright's cache.
pub fn fallback_executable(host: &dyn crate::browser_discovery::DiscoveryHost) -> Option<String> {
    if let Some(path) = host.which("chrome") {
        return Some(path);
    }
    let home = PathBuf::from(host.env("HOME")?);
    let cache = home.join(if host.platform() == "darwin" {
        "Library/Caches/ms-playwright"
    } else {
        ".cache/ms-playwright"
    });
    let mut builds: Vec<(u64, String)> = host
        .directories(&cache.to_string_lossy())
        .into_iter()
        .filter_map(|name| {
            let revision = name.strip_prefix("chromium_headless_shell-")?;
            Some((revision.parse().ok()?, name))
        })
        .collect();
    builds.sort_by_key(|b| std::cmp::Reverse(b.0));
    for (_, build) in builds {
        let build = cache.join(build);
        for dir in host.directories(&build.to_string_lossy()) {
            for name in ["chrome-headless-shell", "headless_shell"] {
                let path = build.join(&dir).join(name).to_string_lossy().into_owned();
                if host.is_file(&path) {
                    return Some(path);
                }
            }
        }
    }
    None
}

/// Spawning with the debugging pipe on fds 3 (Chrome reads) and 4 (it writes).
#[cfg(unix)]
mod pipe {
    use std::fs::File;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command};

    /// A close-on-exec pipe (reader, writer).
    fn pair() -> io::Result<(OwnedFd, OwnedFd)> {
        let mut fds = [0; 2];
        // SAFETY: `fds` is a valid two-element array; both fds are owned below.
        unsafe {
            if libc::pipe(fds.as_mut_ptr()) != 0 {
                return Err(io::Error::last_os_error());
            }
            for fd in fds {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            Ok((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])))
        }
    }

    /// The same open file on a descriptor of 10 or more, clear of 3 and 4.
    fn high(fd: OwnedFd) -> io::Result<OwnedFd> {
        // SAFETY: `fd` is open; the duplicate is owned by the returned value.
        unsafe {
            let copy = libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 10);
            if copy < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(OwnedFd::from_raw_fd(copy))
        }
    }

    pub fn spawn(mut command: Command) -> io::Result<(Child, File, File)> {
        // Occupy 3 and 4 so the standard library's exec-error pipe cannot land
        // there and be replaced by the dup2 below.
        let mut reserved = Vec::new();
        while reserved.last().is_none_or(|f: &File| f.as_raw_fd() < 5) {
            reserved.push(File::open("/dev/null")?);
        }
        let (their_read, our_write) = pair()?;
        let (our_read, their_write) = pair()?;
        let (their_read, their_write) = (high(their_read)?, high(their_write)?);
        let (read_fd, write_fd) = (their_read.as_raw_fd(), their_write.as_raw_fd());
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            command.pre_exec(move || {
                if libc::dup2(read_fd, 3) < 0 || libc::dup2(write_fd, 4) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn()?;
        Ok((child, File::from(our_write), File::from(our_read)))
    }
}

/// Windows has no fd 3 and 4: Chrome takes two inherited handles by number.
#[cfg(windows)]
mod pipe {
    use std::fs::File;
    use std::io;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
    use std::os::windows::process::CommandExt;
    use std::process::{Child, Command};

    const HANDLE_FLAG_INHERIT: u32 = 1;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreatePipe(
            read: *mut RawHandle,
            write: *mut RawHandle,
            attributes: *const std::ffi::c_void,
            size: u32,
        ) -> i32;
        fn SetHandleInformation(handle: RawHandle, mask: u32, flags: u32) -> i32;
    }

    fn pair() -> io::Result<(OwnedHandle, OwnedHandle)> {
        let mut read: RawHandle = std::ptr::null_mut();
        let mut write: RawHandle = std::ptr::null_mut();
        // SAFETY: both out-pointers are valid; the handles are owned below.
        unsafe {
            if CreatePipe(&mut read, &mut write, std::ptr::null(), 0) == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok((
                OwnedHandle::from_raw_handle(read),
                OwnedHandle::from_raw_handle(write),
            ))
        }
    }

    pub fn spawn(mut command: Command) -> io::Result<(Child, File, File)> {
        let (their_read, our_write) = pair()?;
        let (our_read, their_write) = pair()?;
        for handle in [&their_read, &their_write] {
            // SAFETY: the handle is open for the duration of the call.
            let ok = unsafe {
                SetHandleInformation(
                    handle.as_raw_handle(),
                    HANDLE_FLAG_INHERIT,
                    HANDLE_FLAG_INHERIT,
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        command.arg(format!(
            "--remote-debugging-io-pipes={},{}",
            their_read.as_raw_handle() as usize,
            their_write.as_raw_handle() as usize
        ));
        command.creation_flags(CREATE_NO_WINDOW);
        let child = command.spawn()?;
        Ok((child, File::from(our_write), File::from(our_read)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(id: &str, loader: &str) -> Value {
        json!({ "frame": { "id": id, "loaderId": loader, "url": format!("http://x/{loader}") } })
    }

    #[test]
    fn launch_args_match_bun_and_end_with_the_callers() {
        let args = launch_args(Path::new("/p"), &["--use-mock-keychain".into()]);
        assert_eq!(args[0], "--user-data-dir=/p");
        assert_eq!(args[1], "--remote-debugging-pipe");
        assert_eq!(args.last().unwrap(), "--use-mock-keychain");
        assert_eq!(args.len(), 14);
        // Never a port: any local process could drive the persona's Chrome.
        assert!(!args.iter().any(|a| a.contains("debugging-port")));
        assert!(!args.iter().any(|a| a.contains("no-sandbox")));
    }

    #[test]
    fn a_navigation_is_loaded_only_by_a_load_after_its_own_commit() {
        let mut tab = Tab::new("main".into());
        // The previous page finishing late, and a frame of the new one.
        tab.event("Page.loadEventFired", &json!({}));
        tab.event("Page.frameNavigated", &frame("child", "new"));
        assert!(!tab.loaded("new"));
        tab.event("Page.frameNavigated", &frame("main", "new"));
        assert!(!tab.loaded("new"));
        assert_eq!(tab.url, "http://x/new");
        // A client redirect before load: the next document's load counts.
        tab.event("Page.frameNavigated", &frame("main", "next"));
        tab.event("Page.loadEventFired", &json!({}));
        assert!(tab.loaded("new") && tab.loaded("next"));
    }

    #[test]
    fn a_redirect_loop_cannot_grow_the_tab() {
        let mut tab = Tab::new("main".into());
        for i in 0..5_000 {
            tab.event("Page.frameNavigated", &frame("main", &i.to_string()));
            tab.event("Page.loadEventFired", &json!({}));
        }
        assert!(tab.steps.len() <= MAX_NAV_STEPS + 1);
    }

    #[test]
    fn the_watch_follows_the_main_frame_only_and_stops_after_it_started() {
        let mut tab = Tab::new("main".into());
        tab.watch = Some(Watch {
            frame: "main".into(),
            navigating: false,
            stopped: false,
        });
        tab.event("Page.frameStoppedLoading", &json!({ "frameId": "main" }));
        tab.event("Page.frameStartedLoading", &json!({ "frameId": "ad" }));
        let w = tab.watch.as_ref().unwrap();
        assert!(!w.navigating && !w.stopped);
        tab.event(
            "Page.frameRequestedNavigation",
            &json!({ "frameId": "main" }),
        );
        tab.event("Page.frameStoppedLoading", &json!({ "frameId": "ad" }));
        assert!(!tab.watch.as_ref().unwrap().stopped);
        tab.event("Page.frameStoppedLoading", &json!({ "frameId": "main" }));
        assert!(tab.watch.as_ref().unwrap().stopped);
    }

    #[test]
    fn keys_match_the_recorded_table() {
        assert_eq!(key_event("Enter"), Some(("Enter", "\r", 13)));
        assert_eq!(key_event("Space"), Some((" ", " ", 32)));
        assert_eq!(key_event(" "), Some((" ", " ", 0)));
        assert_eq!(key_event("é"), Some(("é", "é", 0)));
        assert_eq!(key_event("PageDown"), Some(("PageDown", "", 34)));
        assert_eq!(key_event("F5"), None);
        assert_eq!(key_event("Control+a"), None);
    }

    #[test]
    fn exceptions_read_like_bun_reports_them() {
        let error = |d: &str| {
            exception_message(&json!({ "exception": { "subtype": "error", "description": d } }))
        };
        assert_eq!(error("Error: boom\n    at <anonymous>:1:38"), "boom");
        assert_eq!(
            error("SyntaxError: Unexpected token ')'"),
            "Unexpected token ')'"
        );
        assert_eq!(error("Error: a: b"), "a: b");
        let thrown =
            json!({ "exception": { "type": "string", "value": "timeout waiting for '#z'" } });
        assert_eq!(exception_message(&thrown), "timeout waiting for '#z'");
        let five = json!({ "text": "Uncaught", "exception": { "type": "number", "value": 5, "description": "5" } });
        assert_eq!(exception_message(&five), "5");
    }

    #[test]
    fn a_missing_browser_fails_to_start_instead_of_hanging() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("no-chrome").to_string_lossy().into_owned();
        for (exe, want) in [
            (Some(missing), "Failed to spawn Chrome"),
            (None, "Failed to spawn"),
        ] {
            let mut host = LiveSessionHost::new(ChromeSlot::new(exe));
            let options = ViewOptions {
                argv: vec![],
                data_directory: dir.path().into(),
                width: 1.0,
                height: 1.0,
            };
            let mut view = host.create_view(&options).unwrap();
            assert!(view.navigate("about:blank").unwrap_err().starts_with(want));
        }
    }

    #[cfg(unix)]
    fn script(dir: &Path, body: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("chrome");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().into_owned()
    }

    #[cfg(unix)]
    fn call(chrome: &Chrome, ms: u64) -> Result<Value, String> {
        let deadline = Instant::now() + Duration::from_millis(ms);
        chrome.call(None, "Target.createTarget", json!({}), Some(deadline))
    }

    #[cfg(unix)]
    #[test]
    fn the_pipe_carries_replies_errors_exit_and_deadlines() {
        let dir = tempfile::tempdir().unwrap();
        // Answers on fd 4 only once the request has arrived on fd 3.
        let first = r#"{"id":1,"method":"Target.createTarget","params":{}}"#.len() + 1;
        let body = format!(
            r#"head -c {first} <&3 >/dev/null; printf '{{"id":1,"result":{{"ok":7}}}}\0' >&4
head -c {first} <&3 >/dev/null; printf '{{"id":2,"error":{{"message":"nope"}}}}\0' >&4; exec sleep 30"#
        );
        let chrome = Chrome::launch(&script(dir.path(), &body), dir.path(), &[]).unwrap();
        assert_eq!(call(&chrome, 5_000).unwrap(), json!({ "ok": 7 }));
        assert_eq!(call(&chrome, 5_000).unwrap_err(), "nope");
        assert!(!chrome.is_closed());
        assert_eq!(call(&chrome, 100).unwrap_err(), DEADLINE_PASSED);
        chrome.kill();
        assert_eq!(call(&chrome, 5_000).unwrap_err(), PIPE_CLOSED);

        let exits = Chrome::launch(&script(dir.path(), "exit 0"), dir.path(), &[]).unwrap();
        assert_eq!(call(&exits, 5_000).unwrap_err(), PIPE_CLOSED);
    }

    #[test]
    fn an_operation_past_its_deadline_times_out_and_a_finished_one_does_not() {
        let mut host = LiveSessionHost::new(ChromeSlot::new(None));
        let started = Instant::now();
        let slow = host.run_with_timeout(30, &mut |clock| {
            clock.sleep_ms(60_000);
            Err("late".into())
        });
        assert!(matches!(slow, RunOutcome::TimedOut));
        assert!(started.elapsed() < Duration::from_secs(10));
        let failed = host.run_with_timeout(60_000, &mut |_| Err("no".into()));
        assert!(matches!(failed, RunOutcome::Done(Err(e)) if e == "no"));
        assert!(host.deadline.get().is_none());
    }
}

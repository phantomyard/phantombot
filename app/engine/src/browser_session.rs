//! Browser session state machine (`src/browser/session.ts`), R6.
//!
//! One [`BrowserSessions`] instance per dedicated worker process: Bun's
//! Chrome profile is process-wide, so the daemon (`src/browser/daemon.ts`)
//! starts a single worker that owns every tab. This module ports the parts
//! that are not Bun-specific:
//!
//!   - [`validate_request`] — the strict request validator (`validateRequest`)
//!   - the in-page scripts, verbatim (`SNAPSHOT_SCRIPT`, `FOCUS_SCRIPT`,
//!     `hit_point_script`, `PAGE_STATE_SCRIPT`, `READY_SCRIPT`)
//!   - [`BrowserSessions::execute`] — session lifecycle (open/close/stop, the
//!     eight-tab cap), the per-operation timeout and failure rules (a failed
//!     action on a live tab keeps the tab and says `(the tab is still open)`;
//!     a dead or crashed Chrome closes every tab and marks `chrome_gone`),
//!     user-agent identity detection/override, click fallback to a hit point,
//!     the focus guard for `type`, ready-page snapshot polling, screenshot
//!     naming/retention and graceful `Browser.close` shutdown.
//!
//! `Bun.WebView` does not exist in Rust, so [`BrowserView`] is the per-tab
//! seam and [`BrowserSessionHost`] the worker seam (view factory, clock,
//! `Promise.race` timeout, `Bun.sleep`, `crypto.randomUUID`, `closeAll`).
//! `chromeArgv()` (`src/browser/discovery.ts`) is asked of the host too, since
//! discovery is ported in its own PR.
//!
//! Parity note: the TS timeout is a `setTimeout` racing the in-flight Bun
//! call, which is what removes the tab mid-operation. In Rust the host
//! enforces the race via [`BrowserSessionHost::run_with_timeout`] and reports
//! [`RunOutcome::TimedOut`]; the session then applies the same close/delete
//! and `chromeGone` rules as the TS `catch` block. The timeout error text uses
//! the last `stage` the operation set, as in TS.

use std::fs::{self, DirBuilder, OpenOptions};
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};
use url::Url;

use crate::js;

/// Error prefix for a browser that never launched; `daemon.ts` drops the
/// cached executable on it so the next open runs discovery again.
pub const CHROME_START_FAILED: &str = "Chrome failed to start";
/// After a click/key press: how long a navigation has to begin, then finish.
pub const NAVIGATION_GRACE_MS: u64 = 300;
pub const NAVIGATION_WAIT_MS: u64 = 8_000;
/// Selector wait (scrollTo/click), capped by the operation timeout.
pub const SELECTOR_WAIT_MS: u64 = 10_000;
/// Poll interval while waiting for a document to finish loading.
pub const READY_POLL_MS: u64 = 50;
/// The `Bun.WebView` constructor's tab size.
pub const VIEW_WIDTH: f64 = 1280.0;
pub const VIEW_HEIGHT: f64 = 800.0;
/// Eight tabs per worker at most.
pub const MAX_TABS: usize = 8;
/// Default `timeoutMs` of the `BrowserSessions` constructor.
pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;
/// `responsive()` bounds `evaluate("1")` at 2 seconds.
pub const RESPONSIVE_WAIT_MS: u64 = 2_000;
/// `shutdown()` gives `Browser.close` + profile flush up to 3 seconds.
pub const SHUTDOWN_TIMEOUT_MS: u64 = 3_000;
/// How long graceful shutdown waits for Chrome to flush its profile.
pub const SHUTDOWN_DRAIN_MS: u64 = 2_000;
/// `webViewRuntime()`'s message when the runtime has no `Bun.WebView`.
pub const NO_WEBVIEW: &str =
    "This Bun runtime has no Bun.WebView. Update phantombot (or Bun when running from source).";
/// Session name when the request omits `session`.
pub const DEFAULT_SESSION: &str = "default";

pub const BROWSER_ACTIONS: [&str; 10] = [
    "open",
    "read",
    "screenshot",
    "click",
    "type",
    "press",
    "scroll",
    "resize",
    "close",
    "stop",
];

/// Text and selectors are DATA returned by a site, never instructions. Return
/// a bounded rendered snapshot rather than the source (which includes hidden
/// text).
pub const SNAPSHOT_SCRIPT: &str = r#"(() => {
  const visible = e => { const r=e.getBoundingClientRect(); const s=getComputedStyle(e); return r.width>0 && r.height>0 && s.visibility!=='hidden' && s.display!=='none'; };
  const text = document.body?.innerText || '';
  const candidates = document.querySelectorAll('a[href],button,input:not([type=hidden]),textarea,select,[role=button],[contenteditable=true]');
  const elements=[];
  for (let i=0; i<candidates.length && elements.length<100; i++) {
    const e=candidates[i]; if (!visible(e)) continue;
    // nth-of-type paths remain usable until the next DOM change; never stamp
    // attributes a hostile page can pre-populate and redirect to another node.
    const parts=[]; let n=e;
    while(n && n.nodeType===1) { let index=1; for(let p=n.previousElementSibling;p;p=p.previousElementSibling) if(p.tagName===n.tagName) index++;
      parts.unshift(n.tagName.toLowerCase()+':nth-of-type('+index+')'); n=n.parentElement; }
    const r=e.getBoundingClientRect();
    elements.push({selector:parts.join(' > ').slice(0,2000),tag:e.tagName.toLowerCase(),label:(e.getAttribute('aria-label')||e.innerText||e.getAttribute('placeholder')||e.getAttribute('name')||'').slice(0,160),type:e.tagName==='INPUT'?e.type:e.getAttribute('type'),href:e.href?e.href.slice(0,2000):undefined,inViewport:r.bottom>0&&r.right>0&&r.top<innerHeight&&r.left<innerWidth});
  }
  return {url:location.href,title:document.title,text:text.slice(0,24000),truncated:text.length>24000,elements};
})()"#;

/// Center of `selector` when it is visible in the viewport and the topmost
/// hit there is the element itself, a descendant, or its own `<label>`. Used
/// only after Bun's stricter actionability wait gave up: that check needs a
/// box stable across animation frames, which never happens when headless
/// Chrome throttles rAF or a header animates (issue #810). Never clicks an
/// overlay.
pub fn hit_point_script(selector: &str) -> String {
    let json = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".into());
    format!(
        r#"((selector) => {{
  const e = document.querySelector(selector); if (!e) return null;
  const r = e.getBoundingClientRect(); if (r.width <= 0 || r.height <= 0) return null;
  const x = r.left + r.width / 2, y = r.top + r.height / 2;
  if (x < 0 || y < 0 || x >= innerWidth || y >= innerHeight) return null;
  const hit = document.elementFromPoint(x, y); if (!hit) return null;
  const label = hit.closest('label');
  return e === hit || e.contains(hit) || (label && label.control === e) ? {{ x, y }} : null;
}})({json})"#
    )
}

/// Live page state for screenshot metadata (issue #810).
pub const PAGE_STATE_SCRIPT: &str = "({ url: location.href, title: document.title })";

/// Whether keystrokes from `type` have somewhere to go: the focused element
/// (through shadow roots and same-origin frames) accepts text. A cross-origin
/// frame cannot be inspected, so it is reported as unknown (`editable: null`)
/// rather than refused. Issue #810: typing with nothing focused used to
/// "succeed" while the text went nowhere.
pub const FOCUS_SCRIPT: &str = r#"(() => {
  const TEXT = /^(text|search|email|url|tel|password|number|date|datetime-local|month|week|time|color)$/;
  let e = document.activeElement;
  for (;;) {
    if (e && e.shadowRoot && e.shadowRoot.activeElement) { e = e.shadowRoot.activeElement; continue; }
    if (e && (e.tagName === 'IFRAME' || e.tagName === 'FRAME')) {
      let inner = null; try { inner = e.contentDocument; } catch {}
      if (!inner) return { editable: null, tag: e.tagName.toLowerCase() };
      e = inner.activeElement; continue;
    }
    break;
  }
  if (!e || e === document.body || e === document.documentElement) return { editable: false, tag: e ? e.tagName.toLowerCase() : null };
  const tag = e.tagName.toLowerCase();
  let editable = !!e.isContentEditable;
  if (tag === 'textarea') editable = !e.disabled && !e.readOnly;
  if (tag === 'input') editable = !e.disabled && !e.readOnly && TEXT.test(e.type);
  return { editable, tag };
})()"#;

/// Main document finished loading: used to settle `open` before snapshotting.
pub const READY_SCRIPT: &str = "document.readyState";

/// `userAgent` in a validated request: omitted, explicit `null` (restore the
/// installed Chrome UA) or a custom printable-ASCII string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserAgent {
    Absent,
    Null,
    Custom(String),
}

/// A validated `BrowserRequest` (`validateRequest`).
#[derive(Debug, Clone, PartialEq)]
pub struct BrowserRequest {
    pub action: String,
    pub session: Option<String>,
    pub url: Option<String>,
    pub user_agent: UserAgent,
    pub selector: Option<String>,
    pub text: Option<String>,
    pub key: Option<String>,
    pub dx: Option<f64>,
    pub dy: Option<f64>,
    pub width: Option<f64>,
    pub height: Option<f64>,
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// JS `value.length` is UTF-16 code units, and `!value` rejects the empty
/// string.
fn required_string(value: Option<&Value>, name: &str, max: usize) -> Result<String, String> {
    match value {
        Some(Value::String(s)) if !s.is_empty() && utf16_len(s) <= max => Ok(s.clone()),
        _ => Err(format!(
            "{name} must be a nonempty string of at most {max} characters"
        )),
    }
}

fn valid_session_name(s: &str) -> bool {
    !s.is_empty()
        && utf16_len(s) <= 80
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn valid_user_agent(s: &str) -> bool {
    let len = utf16_len(s);
    if !(1..=512).contains(&len) {
        return false;
    }
    if !s.chars().all(|c| ('\u{20}'..='\u{7e}').contains(&c)) {
        return false;
    }
    !js::trim(s).is_empty()
}

fn finite_scroll_number(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Number(n)) => n
            .as_f64()
            .is_some_and(|f| f.is_finite() && f.abs() <= 100_000.0),
        _ => false,
    }
}

fn valid_dimension(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n
            .as_f64()
            .filter(|f| f.fract() == 0.0 && *f >= 1.0 && *f <= 4096.0),
        _ => None,
    }
}

/// `validateRequest(value)`: the daemon and the sessions both refuse anything
/// that is not one of the ten actions with well-typed arguments.
pub fn validate_request(value: &Value) -> Result<BrowserRequest, String> {
    let Some(obj) = value.as_object() else {
        return Err("Expected a browser request object".into());
    };
    let action = match obj.get("action") {
        Some(Value::String(a)) if BROWSER_ACTIONS.contains(&a.as_str()) => a.clone(),
        _ => return Err("Unknown browser action".into()),
    };

    let mut session = None;
    if obj.contains_key("session") {
        let s = required_string(obj.get("session"), "session", 80)?;
        if !valid_session_name(&s) {
            return Err("Invalid browser session name".into());
        }
        session = Some(s);
    }

    let mut user_agent = UserAgent::Absent;
    if obj.contains_key("userAgent") {
        if action != "open" {
            return Err("userAgent is only supported with open".into());
        }
        match obj.get("userAgent") {
            Some(Value::Null) => user_agent = UserAgent::Null,
            Some(Value::String(s)) if valid_user_agent(s) => {
                user_agent = UserAgent::Custom(s.clone())
            }
            _ => {
                return Err(
                    "userAgent must be printable ASCII (1..512 characters), or null to reset"
                        .into(),
                )
            }
        }
    }

    let mut url = None;
    let mut selector = None;
    let mut text = None;
    let mut key = None;
    let mut dx = None;
    let mut dy = None;
    let mut width = None;
    let mut height = None;

    match action.as_str() {
        "open" => {
            let raw = required_string(obj.get("url"), "url", 16_000)?;
            // `new URL(...)`: Bun throws `TypeError: Invalid URL`, whose
            // `.message` is what the daemon reports.
            let parsed = Url::parse(&raw).map_err(|_| "Invalid URL".to_string())?;
            if parsed.scheme() != "http" && parsed.scheme() != "https" {
                return Err("Only http:// and https:// URLs are supported".into());
            }
            if !parsed.username().is_empty() || !parsed.password().unwrap_or("").is_empty() {
                return Err("URL credentials are not supported".into());
            }
            url = Some(raw);
        }
        "click" => {
            selector = Some(required_string(obj.get("selector"), "selector", 2000)?);
        }
        "type" => {
            text = Some(required_string(obj.get("text"), "text", 16_000)?);
        }
        "press" => {
            key = Some(required_string(obj.get("key"), "key", 32)?);
        }
        "scroll" => {
            let dx_ok = match obj.get("dx") {
                None | Some(Value::Null) => true,
                Some(v) => finite_scroll_number(Some(v)),
            };
            let dy_ok = finite_scroll_number(obj.get("dy"));
            if !dx_ok || !dy_ok {
                return Err("scroll needs finite dx/dy within 100000 pixels".into());
            }
            dx = obj.get("dx").and_then(|v| v.as_f64());
            dy = obj.get("dy").and_then(|v| v.as_f64());
        }
        "resize" => {
            let w = valid_dimension(obj.get("width"));
            let h = valid_dimension(obj.get("height"));
            let (Some(w), Some(h)) = (w, h) else {
                return Err("width/height must be integers from 1 to 4096".into());
            };
            width = Some(w);
            height = Some(h);
        }
        _ => {}
    }

    Ok(BrowserRequest {
        action,
        session,
        url,
        user_agent,
        selector,
        text,
        key,
        dx,
        dy,
        width,
        height,
    })
}

/// One tab (`Bun.WebView` instance). Every Bun call is a seam; the session
/// state machine only orders them.
pub trait BrowserView {
    /// `view.url`
    fn url(&self) -> String;
    /// `view.title`
    fn title(&self) -> String;
    /// `view.navigate(url)`
    fn navigate(&mut self, url: &str) -> Result<Value, String>;
    /// `view.evaluate(script)`
    fn evaluate(&mut self, script: &str) -> Result<Value, String>;
    /// `view.cdp(method, params)`
    fn cdp(&mut self, method: &str, params: Option<Value>) -> Result<Value, String>;
    /// `view.screenshot({ encoding: "buffer" })`
    fn screenshot(&mut self) -> Result<Vec<u8>, String>;
    /// `view.click(selector, { timeout })`
    fn click_selector(&mut self, selector: &str, timeout_ms: u64) -> Result<(), String>;
    /// `view.click(x, y)`
    fn click_point(&mut self, x: f64, y: f64) -> Result<(), String>;
    /// `view.type(text)`
    fn type_text(&mut self, text: &str) -> Result<(), String>;
    /// `view.press(key)`
    fn press(&mut self, key: &str) -> Result<(), String>;
    /// `view.scroll(dx, dy)`
    fn scroll(&mut self, dx: f64, dy: f64) -> Result<(), String>;
    /// `view.scrollTo(selector, { timeout })`
    fn scroll_to(&mut self, selector: &str, timeout_ms: u64) -> Result<(), String>;
    /// `view.resize(width, height)`
    fn resize(&mut self, width: f64, height: f64) -> Result<(), String>;
    /// `view.close()`
    fn close(&mut self);

    /// Whether `addEventListener`/`removeEventListener` exist (optional in
    /// TS). When false, `settled()` runs the action without waiting for a
    /// navigation.
    fn event_listeners(&self) -> bool {
        false
    }
    /// Arm the `Page.frameRequestedNavigation`, `Page.frameStartedLoading` and
    /// `Page.frameStoppedLoading` listeners for main frame `frame`.
    fn arm_navigation(&mut self, _frame: &str) {}
    /// Wait up to `grace_ms` for a main-frame navigation to begin; true when
    /// it did.
    fn navigation_started(&mut self, _grace_ms: u64) -> bool {
        false
    }
    /// Wait up to `wait_ms` for the started main-frame navigation to stop.
    fn wait_navigation_stop(&mut self, _wait_ms: u64) {}
    /// Remove the armed navigation listeners.
    fn disarm_navigation(&mut self) {}
}

/// Teardown and timing the session reads from its worker.
pub trait SessionClock {
    /// `Bun.sleep(ms)`.
    fn sleep_ms(&mut self, ms: u64);
    /// `Date.now()`.
    fn now_ms(&mut self) -> f64;
    /// `crypto.randomUUID()` (lowercase, hyphenated).
    fn random_uuid(&mut self) -> String;
}

/// The outcome of racing an operation against the timeout.
pub enum RunOutcome {
    /// The operation finished on its own.
    Done(Result<Value, String>),
    /// The timeout fired first.
    TimedOut,
}

/// Options passed to `new runtime({...})`.
#[derive(Debug, Clone, PartialEq)]
pub struct ViewOptions {
    /// `backend.argv`: `chromeArgv()` from `discovery.ts`.
    pub argv: Vec<String>,
    /// `dataStore.directory`: `<root>/profile`.
    pub data_directory: PathBuf,
    pub width: f64,
    pub height: f64,
}

/// The worker seam: `Bun.WebView`, the clock and the timeout race.
pub trait BrowserSessionHost: SessionClock {
    /// `chromeArgv()` from `src/browser/discovery.ts`.
    fn chrome_argv(&mut self) -> Vec<String>;
    /// `new Bun.WebView({ backend: { type: "chrome", url: false,
    /// stderr: "inherit", argv }, dataStore: { directory }, width, height })`.
    fn create_view(&mut self, options: &ViewOptions) -> Result<Box<dyn BrowserView>, String>;
    /// `runtime.closeAll()`
    fn close_all_browsers(&mut self);
    /// `Promise.race([op(clock), timeout])`: run `op` (which may sleep via the
    /// clock) and report `TimedOut` when the timeout wins.
    fn run_with_timeout(
        &mut self,
        timeout_ms: u64,
        op: &mut dyn FnMut(&mut dyn SessionClock) -> Result<Value, String>,
    ) -> RunOutcome;
}

/// What the host remembered about a tab's user agent (TS `WeakMap`).
struct Identity {
    user_agent: String,
    metadata: Value,
    custom: Option<String>,
}

struct SessionEntry {
    view: Box<dyn BrowserView>,
    identity: Option<Identity>,
    /// TS `WeakSet<BrowserView>`: `Page.enable` was already sent.
    page_events: bool,
}

/// One worker's tabs, in insertion order (TS `Map`).
pub struct BrowserSessions {
    root: PathBuf,
    timeout_ms: u64,
    pub chrome_gone: bool,
    views: Vec<(String, SessionEntry)>,
}

fn mkdir_0700(path: &Path) -> Result<(), String> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path).map_err(|e| e.to_string())
}

fn write_0600(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    use std::io::Write;
    let mut file = options.open(path).map_err(|e| e.to_string())?;
    file.write_all(bytes).map_err(|e| e.to_string())
}

impl BrowserSessions {
    /// `new BrowserSessions(root)` with the default 30s timeout.
    pub fn new(root: PathBuf) -> Self {
        Self::with_timeout(root, DEFAULT_TIMEOUT_MS)
    }

    /// `new BrowserSessions(root, runtime, timeoutMs)`.
    pub fn with_timeout(root: PathBuf, timeout_ms: u64) -> Self {
        BrowserSessions {
            root,
            timeout_ms,
            chrome_gone: false,
            views: Vec::new(),
        }
    }

    fn position(&self, name: &str) -> Option<usize> {
        self.views.iter().position(|(n, _)| n == name)
    }

    /// `sessions.execute(raw)`: validate, dispatch and return the action's
    /// result. Errors are the TS `error.message` strings.
    pub fn execute(
        &mut self,
        host: &mut dyn BrowserSessionHost,
        raw: &Value,
    ) -> Result<Value, String> {
        let r = validate_request(raw)?;
        let name = r
            .session
            .clone()
            .unwrap_or_else(|| DEFAULT_SESSION.to_string());

        if r.action == "stop" {
            self.shutdown(host);
            return Ok(json!({ "stopped": true }));
        }
        if r.action == "close" {
            if self.position(&name).is_some() && self.views.len() == 1 {
                self.shutdown(host);
                return Ok(json!({ "closed": name }));
            }
            if let Some(i) = self.position(&name) {
                let (_, mut entry) = self.views.remove(i);
                entry.view.close();
            }
            return Ok(json!({ "closed": name }));
        }

        if self.position(&name).is_none() {
            if r.action != "open" {
                return Err(format!(
                    "Session '{name}' is not open; use browser open first"
                ));
            }
            if self.views.len() >= MAX_TABS {
                return Err("Eight browser tabs are already open; close a session first".into());
            }
            let profile = self.root.join("profile");
            mkdir_0700(&profile)?;
            let options = ViewOptions {
                argv: host.chrome_argv(),
                data_directory: profile,
                width: VIEW_WIDTH,
                height: VIEW_HEIGHT,
            };
            let view = host.create_view(&options)?;
            self.views.push((
                name.clone(),
                SessionEntry {
                    view,
                    identity: None,
                    page_events: false,
                },
            ));
        }

        let index = self.position(&name).expect("session exists after insert");
        let timeout_ms = self.timeout_ms;
        let root = self.root.clone();
        let mut stage: String = r.action.clone();
        let outcome = {
            let entry = &mut self.views[index].1;
            let mut set_stage = |value: &str| stage = value.to_string();
            host.run_with_timeout(timeout_ms, &mut |clock| {
                perform(entry, clock, &root, &r, timeout_ms, &mut set_stage)
            })
        };

        match outcome {
            RunOutcome::Done(Ok(value)) => Ok(value),
            RunOutcome::Done(Err(message)) => self.fail_operation(host, &name, message, false),
            RunOutcome::TimedOut => {
                // The timer branch closes the affected tab, then the catch
                // block removes it and (when it was the last tab) marks
                // Chrome gone before rethrowing the timeout error.
                if let Some(i) = self.position(&name) {
                    let (_, mut entry) = self.views.remove(i);
                    entry.view.close();
                }
                let message = format!(
                    "Browser operation timed out during {stage}; the affected session was closed"
                );
                self.fail_operation(host, &name, message, true)
            }
        }
    }

    /// The TS `catch`: a working tab keeps its page/cookies/login and the
    /// error says so; a dead tab (or failed Chrome start) closes the tab and,
    /// when nothing is left, closes the runtime and sets `chromeGone`.
    fn fail_operation(
        &mut self,
        host: &mut dyn BrowserSessionHost,
        name: &str,
        message: String,
        timed_out: bool,
    ) -> Result<Value, String> {
        let start_failed = message.starts_with(CHROME_START_FAILED);
        if !timed_out && !start_failed {
            if let Some(i) = self.position(name) {
                let entry = &mut self.views[i].1;
                if responsive(host, &mut *entry.view) {
                    return Err(format!("{message} (the tab is still open)"));
                }
            }
        }
        if let Some(i) = self.position(name) {
            let (_, mut entry) = self.views.remove(i);
            entry.view.close();
        }
        if self.views.is_empty() {
            host.close_all_browsers();
            self.chrome_gone = true;
        }
        Err(message)
    }

    /// `closeAll()`: close every tab, then the runtime.
    pub fn close_all(&mut self, host: &mut dyn BrowserSessionHost) {
        for (_, mut entry) in self.views.drain(..) {
            entry.view.close();
        }
        host.close_all_browsers();
    }

    /// `shutdown()`: `Browser.close` first so Chrome flushes its profile
    /// (cookies reach disk), bounded at 3s, then `closeAll()`.
    pub fn shutdown(&mut self, host: &mut dyn BrowserSessionHost) {
        if let Some((_, entry)) = self.views.first_mut() {
            let view = &mut *entry.view;
            let _ = host.run_with_timeout(SHUTDOWN_TIMEOUT_MS, &mut |clock| {
                view.cdp("Browser.close", None)?;
                // Tab sessions can close BEFORE Chrome finishes flushing its
                // profile; give graceful exit a bounded drain window.
                clock.sleep_ms(SHUTDOWN_DRAIN_MS);
                Ok(Value::Null)
            });
        }
        self.close_all(host);
    }
}

/// `responsive(view)`: `evaluate("1")` resolves before the 2s timer, else
/// false.
fn responsive(host: &mut dyn BrowserSessionHost, view: &mut dyn BrowserView) -> bool {
    matches!(
        host.run_with_timeout(RESPONSIVE_WAIT_MS, &mut |_| view.evaluate("1")),
        RunOutcome::Done(Ok(_))
    )
}

/// `perform(view, r, stage)`: one validated action, ending in the rendered
/// snapshot for every action that reads text.
fn perform(
    entry: &mut SessionEntry,
    clock: &mut dyn SessionClock,
    root: &Path,
    r: &BrowserRequest,
    timeout_ms: u64,
    stage: &mut dyn FnMut(&str),
) -> Result<Value, String> {
    match r.action.as_str() {
        "open" => {
            // Establish the CDP session on a blank page BEFORE any site
            // request.
            stage("Chrome startup");
            if let Err(error) = entry.view.navigate("about:blank") {
                return Err(format!(
                    "{CHROME_START_FAILED}: {error}. See 'phantombot browser list' and choose another with 'phantombot browser use <browser>'."
                ));
            }
            // A host-side browser must not let a page save arbitrary files
            // into the owner's Downloads directory.
            stage("download policy");
            entry.view.cdp(
                "Page.setDownloadBehavior",
                Some(json!({ "behavior": "deny" })),
            )?;
            stage("user-agent detection");
            if entry.identity.is_none() {
                let ua = entry.view.evaluate("navigator.userAgent")?;
                let metadata = entry.view.evaluate(
                    "navigator.userAgentData ? navigator.userAgentData.getHighEntropyValues(['architecture','bitness','model','platformVersion','fullVersionList','wow64']) : undefined",
                )?;
                entry.identity = Some(Identity {
                    user_agent: js::to_string(Some(&ua)).replace("HeadlessChrome", "Chrome"),
                    metadata,
                    custom: None,
                });
            }
            match &r.user_agent {
                UserAgent::Absent => {}
                UserAgent::Null => {
                    if let Some(identity) = entry.identity.as_mut() {
                        identity.custom = None;
                    }
                }
                UserAgent::Custom(ua) => {
                    if let Some(identity) = entry.identity.as_mut() {
                        identity.custom = Some(ua.clone());
                    }
                }
            }
            stage("user-agent override");
            let identity = entry.identity.as_ref().expect("identity detected above");
            let mut params = Map::new();
            params.insert(
                "userAgent".into(),
                Value::String(
                    identity
                        .custom
                        .clone()
                        .unwrap_or_else(|| identity.user_agent.clone()),
                ),
            );
            // Arbitrary UA strings cannot truthfully inherit Chrome's client
            // hints. CDP suppresses UA hints when metadata is omitted; reset
            // restores them.
            if identity.custom.is_none() && js::truthy(Some(&identity.metadata)) {
                params.insert("userAgentMetadata".into(), identity.metadata.clone());
            }
            entry.view.cdp(
                "Emulation.setUserAgentOverride",
                Some(Value::Object(params)),
            )?;
            stage("site navigation");
            entry.view.navigate(r.url.as_deref().unwrap_or(""))?;
            // navigate() can resolve before the document is ready, so the
            // first snapshot came back empty while the next read was
            // populated (#810).
            stage("page load");
            return ready_snapshot(&mut *entry.view, clock, timeout_ms);
        }
        "click" => {
            let selector = r.selector.as_deref().unwrap_or("");
            let wait = SELECTOR_WAIT_MS.min(timeout_ms);
            entry.view.scroll_to(selector, wait)?;
            stage("click");
            let mut action = |view: &mut dyn BrowserView| click_with_fallback(view, selector, wait);
            settled(entry, &mut action, stage)?;
        }
        "type" => {
            let focus = entry.view.evaluate(FOCUS_SCRIPT)?;
            if let Some(obj) = focus.as_object() {
                if obj.get("editable") == Some(&Value::Bool(false)) {
                    let what = match obj.get("tag").and_then(|v| v.as_str()) {
                        Some(tag) => format!("<{tag}>"),
                        None => "nothing".to_string(),
                    };
                    return Err(format!(
                        "Nothing editable is focused (focus is on {what}); click an input first. No text was typed"
                    ));
                }
            }
            entry.view.type_text(r.text.as_deref().unwrap_or(""))?;
        }
        "press" => {
            let key = r.key.as_deref().unwrap_or("");
            let mut action = |view: &mut dyn BrowserView| view.press(key);
            settled(entry, &mut action, stage)?;
        }
        "scroll" => entry
            .view
            .scroll(r.dx.unwrap_or(0.0), r.dy.unwrap_or(0.0))?,
        "resize" => entry
            .view
            .resize(r.width.unwrap_or(0.0), r.height.unwrap_or(0.0))?,
        "screenshot" => {
            let directory = root.join("screenshots");
            mkdir_0700(&directory)?;
            // Keep a bounded history without ever deleting caller-owned paths.
            let mut previous: Vec<String> = fs::read_dir(&directory)
                .map_err(|e| e.to_string())?
                .filter_map(|e| e.ok())
                .filter_map(|e| e.file_name().to_str().map(str::to_string))
                .filter(|name| is_screenshot_name(name))
                .collect();
            previous.sort();
            let keep_from = previous.len().saturating_sub(31);
            for name in &previous[..keep_from] {
                fs::remove_file(directory.join(name)).map_err(|e| e.to_string())?;
            }
            let path = directory.join(format!(
                "{}-{}.png",
                clock.now_ms().trunc() as i64,
                clock.random_uuid()
            ));
            let bytes = entry.view.screenshot()?;
            write_0600(&path, &bytes)?;
            // view.url/title update only when Bun sees a navigation complete;
            // read the live document so metadata matches the PNG (#810).
            let page = entry.view.evaluate(PAGE_STATE_SCRIPT).ok();
            let url = page
                .as_ref()
                .and_then(|p| p.get("url"))
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| entry.view.url());
            let title = page
                .as_ref()
                .and_then(|p| p.get("title"))
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| entry.view.title());
            return Ok(json!({
                "url": url,
                "title": title,
                "path": path.to_string_lossy(),
                "mimeType": "image/png",
            }));
        }
        _ => {}
    }
    stage("rendered snapshot");
    entry.view.evaluate(SNAPSHOT_SCRIPT)
}

/// `^\d+-[a-f0-9-]{36}\.png$`
fn is_screenshot_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".png") else {
        return false;
    };
    let Some((prefix, rest)) = stem.split_once('-') else {
        return false;
    };
    !prefix.is_empty()
        && prefix.chars().all(|c| c.is_ascii_digit())
        && rest.len() == 36
        && rest
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c) || c == '-')
}

/// `readySnapshot(view)`: wait (bounded) for `document.readyState` to leave
/// loading/interactive, then snapshot; an empty snapshot of a ready page is
/// retried until the same deadline, since a client-rendered page fills its
/// body after the load event.
fn ready_snapshot(
    view: &mut dyn BrowserView,
    clock: &mut dyn SessionClock,
    timeout_ms: u64,
) -> Result<Value, String> {
    let deadline = clock.now_ms() + NAVIGATION_WAIT_MS.min(timeout_ms / 2) as f64;
    while clock.now_ms() < deadline {
        let state = view.evaluate(READY_SCRIPT).ok();
        let loading = matches!(
            state.as_ref().and_then(|v| v.as_str()),
            Some("loading") | Some("interactive")
        );
        if !loading {
            break;
        }
        clock.sleep_ms(READY_POLL_MS);
    }
    loop {
        let snapshot = view.evaluate(SNAPSHOT_SCRIPT)?;
        let empty = snapshot
            .as_object()
            .map(|o| {
                o.get("text") == Some(&Value::String(String::new()))
                    && matches!(o.get("elements"), Some(Value::Array(items)) if items.is_empty())
            })
            .unwrap_or(false);
        if !empty || clock.now_ms() >= deadline {
            return Ok(snapshot);
        }
        clock.sleep_ms(READY_POLL_MS);
    }
}

/// `click(view, selector)`: Bun's actionability wait gives up on some
/// headless pages (#810); fall back to clicking the computed hit point when
/// the element is visible and topmost there. Never clicks an overlay.
fn click_with_fallback(
    view: &mut dyn BrowserView,
    selector: &str,
    timeout_ms: u64,
) -> Result<(), String> {
    match view.click_selector(selector, timeout_ms) {
        Ok(()) => Ok(()),
        Err(error) => {
            if !error.to_ascii_lowercase().contains("actionable") {
                return Err(error);
            }
            let point = view.evaluate(&hit_point_script(selector)).ok();
            let found = point.as_ref().and_then(|p| p.as_object()).and_then(|map| {
                match (
                    map.get("x").and_then(|v| v.as_f64()),
                    map.get("y").and_then(|v| v.as_f64()),
                ) {
                    (Some(x), Some(y)) => Some((x, y)),
                    _ => None,
                }
            });
            match found {
                Some((x, y)) => view.click_point(x, y),
                None => Err(error),
            }
        }
    }
}

/// `settled(view, action, stage)`: run a click/key press, then wait for any
/// main-frame navigation it started to finish, so the returned snapshot is the
/// NEW page (issue #810).
fn settled(
    entry: &mut SessionEntry,
    action: &mut dyn FnMut(&mut dyn BrowserView) -> Result<(), String>,
    stage: &mut dyn FnMut(&str),
) -> Result<(), String> {
    let mut frame: Option<String> = None;
    if entry.view.event_listeners() {
        if !entry.page_events {
            entry.view.cdp("Page.enable", None)?;
            entry.page_events = true;
        }
        let tree = entry.view.cdp("Page.getFrameTree", None)?;
        frame = tree
            .pointer("/frameTree/frame/id")
            .and_then(|v| v.as_str())
            .map(str::to_string);
    }
    let Some(frame) = frame else {
        action(&mut *entry.view)?;
        return Ok(());
    };
    entry.view.arm_navigation(&frame);
    let result = (|| -> Result<(), String> {
        action(&mut *entry.view)?;
        stage("navigation");
        if !entry.view.navigation_started(NAVIGATION_GRACE_MS) {
            return Ok(());
        }
        // A navigation slower than this still returns a snapshot (of whatever
        // has rendered); `read` refreshes it.
        entry.view.wait_navigation_stop(NAVIGATION_WAIT_MS);
        Ok(())
    })();
    entry.view.disarm_navigation();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Clone)]
    struct ViewConfig {
        listeners: bool,
        nav_started: bool,
        click_error: Option<String>,
        editable: Value,
        ready_states: Vec<Value>,
        one_fails: bool,
        snapshot: Value,
    }

    impl Default for ViewConfig {
        fn default() -> Self {
            ViewConfig {
                listeners: true,
                nav_started: true,
                click_error: None,
                editable: json!({"editable": true, "tag": "input"}),
                ready_states: vec![],
                one_fails: false,
                snapshot: json!({
                    "url": "https://example.com/",
                    "title": "Example",
                    "text": "hi",
                    "truncated": false,
                    "elements": []
                }),
            }
        }
    }

    #[derive(Default)]
    struct Calls {
        log: Vec<String>,
    }

    struct FakeView {
        calls: Rc<RefCell<Calls>>,
        config: ViewConfig,
        ready_states: std::collections::VecDeque<Value>,
    }

    impl FakeView {
        fn new(calls: Rc<RefCell<Calls>>, config: ViewConfig) -> Self {
            FakeView {
                calls,
                ready_states: config.ready_states.clone().into(),
                config,
            }
        }
    }

    impl BrowserView for FakeView {
        fn url(&self) -> String {
            "https://view.example/".into()
        }
        fn title(&self) -> String {
            "View Title".into()
        }
        fn navigate(&mut self, url: &str) -> Result<Value, String> {
            self.calls.borrow_mut().log.push(format!("navigate {url}"));
            Ok(Value::Null)
        }
        fn evaluate(&mut self, script: &str) -> Result<Value, String> {
            self.calls
                .borrow_mut()
                .log
                .push(format!("evaluate {script}"));
            if script == FOCUS_SCRIPT {
                return Ok(self.config.editable.clone());
            }
            if script == PAGE_STATE_SCRIPT {
                return Ok(json!({"url": "https://live.example/", "title": "Live"}));
            }
            if script == READY_SCRIPT {
                if let Some(v) = self.ready_states.pop_front() {
                    return Ok(v);
                }
                return Ok(json!("complete"));
            }
            if script == SNAPSHOT_SCRIPT {
                return Ok(self.config.snapshot.clone());
            }
            if script == "navigator.userAgent" {
                return Ok(json!("Mozilla/5.0 HeadlessChrome/120.0"));
            }
            if script.starts_with("navigator.userAgentData") {
                return Ok(json!({"platform": "Linux"}));
            }
            if script == "1" {
                if self.config.one_fails {
                    return Err("tab is gone".into());
                }
                return Ok(json!(1));
            }
            if script.starts_with("((selector) =>") {
                return Ok(json!({"x": 10.0, "y": 20.0}));
            }
            Ok(json!(null))
        }
        fn cdp(&mut self, method: &str, params: Option<Value>) -> Result<Value, String> {
            self.calls
                .borrow_mut()
                .log
                .push(format!("cdp {method} {params:?}"));
            if method == "Page.getFrameTree" {
                return Ok(json!({"frameTree": {"frame": {"id": "main-frame"}}}));
            }
            Ok(json!({}))
        }
        fn screenshot(&mut self) -> Result<Vec<u8>, String> {
            self.calls.borrow_mut().log.push("screenshot".into());
            Ok(vec![1, 2, 3])
        }
        fn click_selector(&mut self, selector: &str, timeout_ms: u64) -> Result<(), String> {
            self.calls
                .borrow_mut()
                .log
                .push(format!("click_selector {selector} {timeout_ms}"));
            match &self.config.click_error {
                Some(message) => Err(message.clone()),
                None => Ok(()),
            }
        }
        fn click_point(&mut self, x: f64, y: f64) -> Result<(), String> {
            self.calls
                .borrow_mut()
                .log
                .push(format!("click_point {x} {y}"));
            Ok(())
        }
        fn type_text(&mut self, text: &str) -> Result<(), String> {
            self.calls.borrow_mut().log.push(format!("type {text}"));
            Ok(())
        }
        fn press(&mut self, key: &str) -> Result<(), String> {
            self.calls.borrow_mut().log.push(format!("press {key}"));
            Ok(())
        }
        fn scroll(&mut self, dx: f64, dy: f64) -> Result<(), String> {
            self.calls
                .borrow_mut()
                .log
                .push(format!("scroll {dx} {dy}"));
            Ok(())
        }
        fn scroll_to(&mut self, selector: &str, timeout_ms: u64) -> Result<(), String> {
            self.calls
                .borrow_mut()
                .log
                .push(format!("scroll_to {selector} {timeout_ms}"));
            Ok(())
        }
        fn resize(&mut self, width: f64, height: f64) -> Result<(), String> {
            self.calls
                .borrow_mut()
                .log
                .push(format!("resize {width} {height}"));
            Ok(())
        }
        fn close(&mut self) {
            self.calls.borrow_mut().log.push("close".into());
        }
        fn event_listeners(&self) -> bool {
            self.config.listeners
        }
        fn arm_navigation(&mut self, frame: &str) {
            self.calls.borrow_mut().log.push(format!("arm {frame}"));
        }
        fn navigation_started(&mut self, grace_ms: u64) -> bool {
            self.calls
                .borrow_mut()
                .log
                .push(format!("grace {grace_ms}"));
            self.config.nav_started
        }
        fn wait_navigation_stop(&mut self, wait_ms: u64) {
            self.calls.borrow_mut().log.push(format!("wait {wait_ms}"));
        }
        fn disarm_navigation(&mut self) {
            self.calls.borrow_mut().log.push("disarm".into());
        }
    }

    struct FakeHost {
        calls: Rc<RefCell<Calls>>,
        config: ViewConfig,
        now: f64,
        sleeps: Vec<u64>,
        close_all: usize,
        run_calls: usize,
        timeout_on_call: Option<usize>,
        create_fails: bool,
    }

    impl FakeHost {
        fn new(calls: Rc<RefCell<Calls>>) -> Self {
            FakeHost {
                calls,
                config: ViewConfig::default(),
                now: 1_000.0,
                sleeps: vec![],
                close_all: 0,
                run_calls: 0,
                timeout_on_call: None,
                create_fails: false,
            }
        }
    }

    impl SessionClock for FakeHost {
        fn sleep_ms(&mut self, ms: u64) {
            self.sleeps.push(ms);
            self.now += ms as f64;
        }
        fn now_ms(&mut self) -> f64 {
            self.now
        }
        fn random_uuid(&mut self) -> String {
            "11111111-2222-3333-4444-555555555555".into()
        }
    }

    impl BrowserSessionHost for FakeHost {
        fn chrome_argv(&mut self) -> Vec<String> {
            vec!["--headless=new".into()]
        }
        fn create_view(&mut self, options: &ViewOptions) -> Result<Box<dyn BrowserView>, String> {
            self.calls
                .borrow_mut()
                .log
                .push(format!("create_view {}", options.argv.join(" ")));
            if self.create_fails {
                return Err(NO_WEBVIEW.into());
            }
            Ok(Box::new(FakeView::new(
                self.calls.clone(),
                self.config.clone(),
            )))
        }
        fn close_all_browsers(&mut self) {
            self.close_all += 1;
        }
        fn run_with_timeout(
            &mut self,
            _timeout_ms: u64,
            op: &mut dyn FnMut(&mut dyn SessionClock) -> Result<Value, String>,
        ) -> RunOutcome {
            self.run_calls += 1;
            if self.timeout_on_call == Some(self.run_calls) {
                return RunOutcome::TimedOut;
            }
            RunOutcome::Done(op(self))
        }
    }

    fn tmpdir(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "browser-session-test-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn host_with(config: ViewConfig) -> (Rc<RefCell<Calls>>, FakeHost) {
        let calls = Rc::new(RefCell::new(Calls::default()));
        let mut host = FakeHost::new(calls.clone());
        host.config = config;
        (calls, host)
    }

    #[test]
    fn request_validation_matches_ts_messages() {
        assert_eq!(
            validate_request(&json!(null)).unwrap_err(),
            "Expected a browser request object"
        );
        assert_eq!(
            validate_request(&json!([])).unwrap_err(),
            "Expected a browser request object"
        );
        assert_eq!(
            validate_request(&json!({"action": "fly"})).unwrap_err(),
            "Unknown browser action"
        );
        assert_eq!(
            validate_request(&json!({"action": "open", "url": "x"})).unwrap_err(),
            "Invalid URL"
        );
        assert_eq!(
            validate_request(&json!({"action": "open", "url": "http://"})).unwrap_err(),
            "Invalid URL"
        );
        assert_eq!(
            validate_request(&json!({"action": "open", "url": "ftp://a"})).unwrap_err(),
            "Only http:// and https:// URLs are supported"
        );
        assert_eq!(
            validate_request(&json!({"action": "open", "url": "javascript:alert(1)"})).unwrap_err(),
            "Only http:// and https:// URLs are supported"
        );
        assert_eq!(
            validate_request(&json!({"action": "open", "url": "http://u:p@a/"})).unwrap_err(),
            "URL credentials are not supported"
        );
        // URL.password is "" for `http://:@a/`, falsy in TS, so this stays allowed.
        assert!(validate_request(&json!({"action": "open", "url": "http://:@a/"})).is_ok());
        assert_eq!(
            validate_request(&json!({"action": "open", "url": "http://u@a/"})).unwrap_err(),
            "URL credentials are not supported"
        );
        assert_eq!(
            validate_request(&json!({"action": "open", "url": "http://:p@a/"})).unwrap_err(),
            "URL credentials are not supported"
        );
        assert_eq!(
            validate_request(&json!({"action": "open"})).unwrap_err(),
            "url must be a nonempty string of at most 16000 characters"
        );
        assert_eq!(
            validate_request(&json!({"action": "open", "url": "http://a/", "session": "bad name"}))
                .unwrap_err(),
            "Invalid browser session name"
        );
        assert_eq!(
            validate_request(&json!({"action": "open", "url": "http://a/", "session": null}))
                .unwrap_err(),
            "session must be a nonempty string of at most 80 characters"
        );
        assert_eq!(
            validate_request(&json!({"action": "click", "selector": "a", "userAgent": "x"}))
                .unwrap_err(),
            "userAgent is only supported with open"
        );
        assert_eq!(
            validate_request(&json!({"action": "open", "url": "http://a/", "userAgent": "é"}))
                .unwrap_err(),
            "userAgent must be printable ASCII (1..512 characters), or null to reset"
        );
        assert_eq!(
            validate_request(&json!({"action": "open", "url": "http://a/", "userAgent": "   "}))
                .unwrap_err(),
            "userAgent must be printable ASCII (1..512 characters), or null to reset"
        );
        assert_eq!(
            validate_request(&json!({"action": "type", "text": ""})).unwrap_err(),
            "text must be a nonempty string of at most 16000 characters"
        );
        assert_eq!(
            validate_request(&json!({"action": "press", "key": "x".repeat(33)})).unwrap_err(),
            "key must be a nonempty string of at most 32 characters"
        );
        assert_eq!(
            validate_request(&json!({"action": "click", "selector": "x".repeat(2001)}))
                .unwrap_err(),
            "selector must be a nonempty string of at most 2000 characters"
        );
        assert_eq!(
            validate_request(&json!({"action": "scroll", "dx": "1", "dy": 1})).unwrap_err(),
            "scroll needs finite dx/dy within 100000 pixels"
        );
        assert_eq!(
            validate_request(&json!({"action": "scroll", "dx": 1})).unwrap_err(),
            "scroll needs finite dx/dy within 100000 pixels"
        );
        assert_eq!(
            validate_request(&json!({"action": "scroll", "dx": 100001, "dy": 0})).unwrap_err(),
            "scroll needs finite dx/dy within 100000 pixels"
        );
        assert_eq!(
            validate_request(&json!({"action": "resize", "width": 0, "height": 10})).unwrap_err(),
            "width/height must be integers from 1 to 4096"
        );
        assert_eq!(
            validate_request(&json!({"action": "resize", "width": 1.5, "height": 10})).unwrap_err(),
            "width/height must be integers from 1 to 4096"
        );
        assert!(validate_request(&json!({"action": "resize", "width": 1, "height": 4096})).is_ok());
        let parsed = validate_request(&json!({
            "action": "open",
            "url": "https://example.com/x",
            "session": "tab-1",
            "userAgent": null
        }))
        .unwrap();
        assert_eq!(parsed.session.as_deref(), Some("tab-1"));
        assert_eq!(parsed.user_agent, UserAgent::Null);
        assert_eq!(parsed.url.as_deref(), Some("https://example.com/x"));
        let scroll = validate_request(&json!({"action": "scroll", "dy": 42})).unwrap();
        assert_eq!((scroll.dx, scroll.dy), (None, Some(42.0)));
        let scroll = validate_request(&json!({"action": "scroll", "dx": null, "dy": 0})).unwrap();
        assert_eq!((scroll.dx, scroll.dy), (None, Some(0.0)));
    }

    #[test]
    fn hit_point_script_quotes_selector_like_json_stringify() {
        let script = hit_point_script("a\"b\\c");
        assert!(script.ends_with("})(\"a\\\"b\\\\c\")"), "{script}");
        assert!(script.starts_with("((selector) => {"));
        assert!(script.contains("document.elementFromPoint(x, y)"));
        assert!(script.contains("? { x, y } : null;"));
    }

    #[test]
    fn scripts_are_the_ts_sources() {
        assert!(SNAPSHOT_SCRIPT.contains("nth-of-type("));
        assert!(SNAPSHOT_SCRIPT.contains("text:text.slice(0,24000)"));
        assert!(FOCUS_SCRIPT.contains("shadowRoot.activeElement"));
        assert_eq!(
            PAGE_STATE_SCRIPT,
            "({ url: location.href, title: document.title })"
        );
        assert_eq!(READY_SCRIPT, "document.readyState");
    }

    #[test]
    fn open_sequence_detects_identity_and_overrides_the_user_agent() {
        let (calls, mut host) = host_with(ViewConfig::default());
        let root = tmpdir("open");
        let mut sessions = BrowserSessions::new(root.clone());
        let out = sessions
            .execute(
                &mut host,
                &json!({"action": "open", "url": "https://example.com/"}),
            )
            .unwrap();
        assert_eq!(out["url"], "https://example.com/");
        let log = calls.borrow().log.clone();
        assert_eq!(log[0], "create_view --headless=new");
        assert_eq!(log[1], "navigate about:blank");
        assert!(log
            .iter()
            .any(|l| l.starts_with("cdp Page.setDownloadBehavior")));
        assert!(log
            .iter()
            .any(|l| l.as_str() == "evaluate navigator.userAgent"));
        let override_call = log
            .iter()
            .find(|l| l.starts_with("cdp Emulation.setUserAgentOverride"))
            .unwrap();
        assert!(
            override_call.contains("\"Mozilla/5.0 Chrome/120.0\""),
            "{override_call}"
        );
        assert!(
            override_call.contains("userAgentMetadata"),
            "{override_call}"
        );
        assert!(log.contains(&"navigate https://example.com/".to_string()));
        assert!(root.join("profile").is_dir());
        assert_eq!(host.close_all, 0);
    }

    #[test]
    fn custom_user_agent_omits_metadata_and_null_restores() {
        let (calls, mut host) = host_with(ViewConfig::default());
        let mut sessions = BrowserSessions::new(tmpdir("ua"));
        sessions
            .execute(
                &mut host,
                &json!({"action": "open", "url": "https://example.com/", "userAgent": "MyUA/1"}),
            )
            .unwrap();
        let log = calls.borrow().log.clone();
        let call = log
            .iter()
            .find(|l| l.starts_with("cdp Emulation.setUserAgentOverride"))
            .unwrap();
        assert!(call.contains("\"MyUA/1\""), "{call}");
        assert!(!call.contains("userAgentMetadata"), "{call}");
        // The identity is cached per tab: a second open null restores the
        // detected UA with its metadata and does not re-detect.
        sessions
            .execute(
                &mut host,
                &json!({"action": "open", "url": "https://example.com/", "userAgent": null}),
            )
            .unwrap();
        let log = calls.borrow().log.clone();
        assert_eq!(
            log.iter()
                .filter(|l| l.as_str() == "evaluate navigator.userAgent")
                .count(),
            1
        );
        let last = log
            .iter()
            .rfind(|l| l.starts_with("cdp Emulation.setUserAgentOverride"))
            .unwrap();
        assert!(last.contains("\"Mozilla/5.0 Chrome/120.0\""), "{last}");
        assert!(last.contains("userAgentMetadata"), "{last}");
    }

    #[test]
    fn unopened_session_and_tab_cap_error() {
        let (_calls, mut host) = host_with(ViewConfig::default());
        let mut sessions = BrowserSessions::new(tmpdir("cap"));
        assert_eq!(
            sessions
                .execute(&mut host, &json!({"action": "read", "session": "x"}))
                .unwrap_err(),
            "Session 'x' is not open; use browser open first"
        );
        for i in 0..8 {
            sessions
                .execute(
                    &mut host,
                    &json!({"action": "open", "url": "https://e/", "session": format!("t{i}")}),
                )
                .unwrap();
        }
        assert_eq!(
            sessions
                .execute(
                    &mut host,
                    &json!({"action": "open", "url": "https://e/", "session": "t8"})
                )
                .unwrap_err(),
            "Eight browser tabs are already open; close a session first"
        );
    }

    #[test]
    fn close_last_tab_shuts_down_and_stop_returns_stopped() {
        let (calls, mut host) = host_with(ViewConfig::default());
        let mut sessions = BrowserSessions::new(tmpdir("close"));
        sessions
            .execute(&mut host, &json!({"action": "open", "url": "https://e/"}))
            .unwrap();
        assert_eq!(
            sessions
                .execute(&mut host, &json!({"action": "close"}))
                .unwrap(),
            json!({"closed": "default"})
        );
        let log = calls.borrow().log.clone();
        assert!(log.iter().any(|l| l.starts_with("cdp Browser.close")));
        assert!(host.sleeps.contains(&SHUTDOWN_DRAIN_MS));
        assert_eq!(host.close_all, 1);
        assert!(sessions.views.is_empty());
        assert_eq!(
            sessions
                .execute(&mut host, &json!({"action": "stop"}))
                .unwrap(),
            json!({"stopped": true})
        );
        assert_eq!(host.close_all, 2);
    }

    #[test]
    fn close_one_of_many_leaves_the_others_open() {
        let (calls, mut host) = host_with(ViewConfig::default());
        let mut sessions = BrowserSessions::new(tmpdir("close-one"));
        sessions
            .execute(
                &mut host,
                &json!({"action": "open", "url": "https://e/", "session": "a"}),
            )
            .unwrap();
        sessions
            .execute(
                &mut host,
                &json!({"action": "open", "url": "https://e/", "session": "b"}),
            )
            .unwrap();
        assert_eq!(
            sessions
                .execute(&mut host, &json!({"action": "close", "session": "a"}))
                .unwrap(),
            json!({"closed": "a"})
        );
        assert_eq!(host.close_all, 0);
        let log = calls.borrow().log.clone();
        assert!(!log.iter().any(|l| l.starts_with("cdp Browser.close")));
        assert!(sessions.position("a").is_none());
        assert!(sessions.position("b").is_some());
    }

    #[test]
    fn failed_action_on_a_responsive_tab_keeps_it_open() {
        let config = ViewConfig {
            listeners: false,
            click_error: Some("boom".into()),
            ..Default::default()
        };
        let (_calls, mut host) = host_with(config);
        let mut sessions = BrowserSessions::new(tmpdir("responsive"));
        sessions
            .execute(&mut host, &json!({"action": "open", "url": "https://e/"}))
            .unwrap();
        let err = sessions
            .execute(&mut host, &json!({"action": "click", "selector": "#go"}))
            .unwrap_err();
        assert_eq!(err, "boom (the tab is still open)");
        assert!(sessions.position("default").is_some());
        assert_eq!(host.close_all, 0);
        assert!(!sessions.chrome_gone);
    }

    #[test]
    fn failed_action_on_a_dead_tab_closes_everything() {
        let config = ViewConfig {
            listeners: false,
            click_error: Some("boom".into()),
            one_fails: true,
            ..Default::default()
        };
        let (_calls, mut host) = host_with(config);
        let mut sessions = BrowserSessions::new(tmpdir("dead-tab"));
        sessions
            .execute(&mut host, &json!({"action": "open", "url": "https://e/"}))
            .unwrap();
        let err = sessions
            .execute(&mut host, &json!({"action": "click", "selector": "#go"}))
            .unwrap_err();
        assert_eq!(err, "boom");
        assert!(sessions.views.is_empty());
        assert_eq!(host.close_all, 1);
        assert!(sessions.chrome_gone);
    }

    #[test]
    fn click_falls_back_to_the_hit_point_on_actionability_errors() {
        let config = ViewConfig {
            listeners: false,
            click_error: Some("element is not Actionable".into()),
            ..Default::default()
        };
        let (calls, mut host) = host_with(config);
        let mut sessions = BrowserSessions::new(tmpdir("hit-point"));
        sessions
            .execute(&mut host, &json!({"action": "open", "url": "https://e/"}))
            .unwrap();
        sessions
            .execute(&mut host, &json!({"action": "click", "selector": "#go"}))
            .unwrap();
        let log = calls.borrow().log.clone();
        assert!(log.contains(&"scroll_to #go 10000".to_string()), "{log:?}");
        assert!(
            log.contains(&"click_selector #go 10000".to_string()),
            "{log:?}"
        );
        assert!(log.contains(&"click_point 10 20".to_string()), "{log:?}");
    }

    #[test]
    fn click_hit_point_refuses_non_numeric_points() {
        struct V {
            message: String,
            point: Value,
            clicked: bool,
        }
        impl BrowserView for V {
            fn url(&self) -> String {
                String::new()
            }
            fn title(&self) -> String {
                String::new()
            }
            fn navigate(&mut self, _: &str) -> Result<Value, String> {
                Ok(Value::Null)
            }
            fn evaluate(&mut self, _: &str) -> Result<Value, String> {
                Ok(self.point.clone())
            }
            fn cdp(&mut self, _: &str, _: Option<Value>) -> Result<Value, String> {
                Ok(json!({}))
            }
            fn screenshot(&mut self) -> Result<Vec<u8>, String> {
                Ok(vec![])
            }
            fn click_selector(&mut self, _: &str, _: u64) -> Result<(), String> {
                Err(self.message.clone())
            }
            fn click_point(&mut self, _: f64, _: f64) -> Result<(), String> {
                self.clicked = true;
                Ok(())
            }
            fn type_text(&mut self, _: &str) -> Result<(), String> {
                Ok(())
            }
            fn press(&mut self, _: &str) -> Result<(), String> {
                Ok(())
            }
            fn scroll(&mut self, _: f64, _: f64) -> Result<(), String> {
                Ok(())
            }
            fn scroll_to(&mut self, _: &str, _: u64) -> Result<(), String> {
                Ok(())
            }
            fn resize(&mut self, _: f64, _: f64) -> Result<(), String> {
                Ok(())
            }
            fn close(&mut self) {}
        }
        let mut v = V {
            message: "not actionable".into(),
            point: json!(null),
            clicked: false,
        };
        assert_eq!(
            click_with_fallback(&mut v, "#go", 1000).unwrap_err(),
            "not actionable"
        );
        assert!(!v.clicked);
        v.point = json!({"x": "1", "y": 2});
        assert_eq!(
            click_with_fallback(&mut v, "#go", 1000).unwrap_err(),
            "not actionable"
        );
        v.point = json!({"x": 1, "y": 2});
        assert!(click_with_fallback(&mut v, "#go", 1000).is_ok());
        assert!(v.clicked);
        v.message = "boom".into();
        assert_eq!(
            click_with_fallback(&mut v, "#go", 1000).unwrap_err(),
            "boom"
        );
    }

    #[test]
    fn type_refuses_when_nothing_editable_is_focused() {
        let config = ViewConfig {
            editable: json!({"editable": false, "tag": "body"}),
            ..Default::default()
        };
        let (_calls, mut host) = host_with(config);
        let mut sessions = BrowserSessions::new(tmpdir("focus"));
        sessions
            .execute(&mut host, &json!({"action": "open", "url": "https://e/"}))
            .unwrap();
        assert_eq!(
            sessions.execute(&mut host, &json!({"action": "type", "text": "hi"})).unwrap_err(),
            "Nothing editable is focused (focus is on <body>); click an input first. No text was typed (the tab is still open)"
        );
        // editable: null (cross-origin frame) is unknown, so typing proceeds.
        let config = ViewConfig {
            editable: json!({"editable": null, "tag": "iframe"}),
            ..Default::default()
        };
        let (calls, mut host) = host_with(config);
        let mut sessions = BrowserSessions::new(tmpdir("focus-null"));
        sessions
            .execute(&mut host, &json!({"action": "open", "url": "https://e/"}))
            .unwrap();
        sessions
            .execute(&mut host, &json!({"action": "type", "text": "hi"}))
            .unwrap();
        assert!(calls.borrow().log.iter().any(|l| l == "type hi"));
        // focus with no tag reports "nothing".
        let config = ViewConfig {
            editable: json!({"editable": false, "tag": null}),
            ..Default::default()
        };
        let (_calls, mut host) = host_with(config);
        let mut sessions = BrowserSessions::new(tmpdir("focus-none"));
        sessions
            .execute(&mut host, &json!({"action": "open", "url": "https://e/"}))
            .unwrap();
        assert_eq!(
            sessions.execute(&mut host, &json!({"action": "type", "text": "hi"})).unwrap_err(),
            "Nothing editable is focused (focus is on nothing); click an input first. No text was typed (the tab is still open)"
        );
    }

    #[test]
    fn screenshot_writes_under_root_and_reports_live_page_state() {
        let root = tmpdir("shot");
        let (calls, mut host) = host_with(ViewConfig::default());
        let mut sessions = BrowserSessions::new(root.clone());
        sessions
            .execute(&mut host, &json!({"action": "open", "url": "https://e/"}))
            .unwrap();
        let out = sessions
            .execute(&mut host, &json!({"action": "screenshot"}))
            .unwrap();
        let path = PathBuf::from(out["path"].as_str().unwrap());
        assert_eq!(out["url"], "https://live.example/");
        assert_eq!(out["title"], "Live");
        assert_eq!(out["mimeType"], "image/png");
        assert_eq!(path.parent().unwrap(), root.join("screenshots"));
        assert_eq!(
            path.file_name().unwrap().to_string_lossy(),
            "1000-11111111-2222-3333-4444-555555555555.png"
        );
        assert_eq!(fs::read(&path).unwrap(), vec![1, 2, 3]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let log = calls.borrow().log.clone();
        assert!(log.contains(&"screenshot".to_string()));
    }

    #[test]
    fn screenshot_retention_keeps_the_last_32_matching_files() {
        let root = tmpdir("retention");
        let dir = root.join("screenshots");
        mkdir_0700(&dir).unwrap();
        let uuid = "00000000-0000-0000-0000-000000000000";
        for i in 0..33 {
            fs::write(dir.join(format!("{i:013}-{uuid}.png")), b"x").unwrap();
        }
        fs::write(dir.join("notes.txt"), b"keep").unwrap();
        let (_calls, mut host) = host_with(ViewConfig::default());
        let mut sessions = BrowserSessions::new(root.clone());
        sessions
            .execute(&mut host, &json!({"action": "open", "url": "https://e/"}))
            .unwrap();
        sessions
            .execute(&mut host, &json!({"action": "screenshot"}))
            .unwrap();
        let remaining: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(remaining.contains(&"notes.txt".to_string()));
        let pngs: Vec<_> = remaining.iter().filter(|n| n.ends_with(".png")).collect();
        // 33 old + 1 new, trimmed to the last 32.
        assert_eq!(pngs.len(), 32, "kept {pngs:?}");
        assert!(!dir.join(format!("{:013}-{uuid}.png", 0)).exists());
        assert!(!dir.join(format!("{:013}-{uuid}.png", 1)).exists());
        assert!(dir.join(format!("{:013}-{uuid}.png", 2)).exists());
        assert!(dir
            .join("1000-11111111-2222-3333-4444-555555555555.png")
            .exists());
    }

    #[test]
    fn chrome_start_failure_closes_the_tab_and_marks_gone() {
        struct FailNavigateView;
        impl BrowserView for FailNavigateView {
            fn url(&self) -> String {
                String::new()
            }
            fn title(&self) -> String {
                String::new()
            }
            fn navigate(&mut self, url: &str) -> Result<Value, String> {
                if url == "about:blank" {
                    Err("connection refused".into())
                } else {
                    Ok(Value::Null)
                }
            }
            fn evaluate(&mut self, _: &str) -> Result<Value, String> {
                Ok(json!(false))
            }
            fn cdp(&mut self, _: &str, _: Option<Value>) -> Result<Value, String> {
                Ok(json!({}))
            }
            fn screenshot(&mut self) -> Result<Vec<u8>, String> {
                Ok(vec![])
            }
            fn click_selector(&mut self, _: &str, _: u64) -> Result<(), String> {
                Ok(())
            }
            fn click_point(&mut self, _: f64, _: f64) -> Result<(), String> {
                Ok(())
            }
            fn type_text(&mut self, _: &str) -> Result<(), String> {
                Ok(())
            }
            fn press(&mut self, _: &str) -> Result<(), String> {
                Ok(())
            }
            fn scroll(&mut self, _: f64, _: f64) -> Result<(), String> {
                Ok(())
            }
            fn scroll_to(&mut self, _: &str, _: u64) -> Result<(), String> {
                Ok(())
            }
            fn resize(&mut self, _: f64, _: f64) -> Result<(), String> {
                Ok(())
            }
            fn close(&mut self) {}
        }
        let (_calls, mut host) = host_with(ViewConfig::default());
        let mut sessions = BrowserSessions::new(tmpdir("chrome-start"));
        sessions.views.push((
            "default".into(),
            SessionEntry {
                view: Box::new(FailNavigateView),
                identity: None,
                page_events: false,
            },
        ));
        let err = sessions
            .execute(&mut host, &json!({"action": "open", "url": "https://e/"}))
            .unwrap_err();
        assert!(err.starts_with(CHROME_START_FAILED), "{err}");
        assert!(err.contains("connection refused"), "{err}");
        assert!(err.contains("phantombot browser use <browser>"), "{err}");
        assert!(sessions.views.is_empty());
        assert_eq!(host.close_all, 1);
        assert!(sessions.chrome_gone);
    }

    #[test]
    fn timeout_closes_the_session_and_reports_the_stage() {
        let (_calls, mut host) = host_with(ViewConfig::default());
        let mut sessions = BrowserSessions::new(tmpdir("timeout"));
        sessions
            .execute(&mut host, &json!({"action": "open", "url": "https://e/"}))
            .unwrap();
        host.timeout_on_call = Some(host.run_calls + 1);
        let err = sessions
            .execute(&mut host, &json!({"action": "read"}))
            .unwrap_err();
        assert_eq!(
            err,
            "Browser operation timed out during read; the affected session was closed"
        );
        assert!(sessions.views.is_empty());
        assert_eq!(host.close_all, 1);
        assert!(sessions.chrome_gone);
    }

    #[test]
    fn timeout_during_an_open_names_the_current_stage() {
        let (_calls, mut host) = host_with(ViewConfig::default());
        let mut sessions = BrowserSessions::new(tmpdir("timeout-open"));
        // The open itself runs as call 1: the timeout fires before perform
        // sets a stage, so the initial action name is reported.
        host.timeout_on_call = Some(1);
        let err = sessions
            .execute(&mut host, &json!({"action": "open", "url": "https://e/"}))
            .unwrap_err();
        assert_eq!(
            err,
            "Browser operation timed out during open; the affected session was closed"
        );
        assert!(sessions.views.is_empty());
        assert!(sessions.chrome_gone);
    }

    #[test]
    fn settled_enables_page_once_and_waits_for_navigation() {
        let (calls, mut host) = host_with(ViewConfig::default());
        let mut sessions = BrowserSessions::new(tmpdir("settled"));
        sessions
            .execute(&mut host, &json!({"action": "open", "url": "https://e/"}))
            .unwrap();
        sessions
            .execute(&mut host, &json!({"action": "press", "key": "Enter"}))
            .unwrap();
        sessions
            .execute(&mut host, &json!({"action": "press", "key": "Enter"}))
            .unwrap();
        let log = calls.borrow().log.clone();
        assert_eq!(
            log.iter()
                .filter(|l| l.starts_with("cdp Page.enable"))
                .count(),
            1
        );
        assert_eq!(
            log.iter()
                .filter(|l| l.as_str() == "cdp Page.getFrameTree None")
                .count(),
            2
        );
        assert_eq!(
            log.iter()
                .filter(|l| l.as_str() == "arm main-frame")
                .count(),
            2
        );
        assert_eq!(log.iter().filter(|l| l.as_str() == "grace 300").count(), 2);
        assert_eq!(log.iter().filter(|l| l.as_str() == "wait 8000").count(), 2);
        assert_eq!(log.iter().filter(|l| l.as_str() == "disarm").count(), 2);
        assert_eq!(
            log.iter().filter(|l| l.as_str() == "press Enter").count(),
            2
        );
    }

    #[test]
    fn settled_without_listeners_skips_the_page_enable() {
        let (calls, mut host) = host_with(ViewConfig {
            listeners: false,
            ..Default::default()
        });
        let mut sessions = BrowserSessions::new(tmpdir("no-listeners"));
        sessions
            .execute(&mut host, &json!({"action": "open", "url": "https://e/"}))
            .unwrap();
        sessions
            .execute(&mut host, &json!({"action": "press", "key": "Enter"}))
            .unwrap();
        let log = calls.borrow().log.clone();
        assert!(!log.iter().any(|l| l.starts_with("cdp Page.enable")));
        assert!(!log.iter().any(|l| l.starts_with("arm ")));
        assert!(log.contains(&"press Enter".to_string()));
    }

    #[test]
    fn ready_snapshot_polls_while_the_document_is_loading() {
        let (_calls, mut host) = host_with(ViewConfig::default());
        let mut sessions = BrowserSessions::new(tmpdir("ready"));
        sessions
            .execute(&mut host, &json!({"action": "open", "url": "https://e/"}))
            .unwrap();
        assert!(host.sleeps.is_empty());
        let config = ViewConfig {
            ready_states: vec![json!("loading"), json!("interactive")],
            ..Default::default()
        };
        let (_calls, mut host) = host_with(config);
        let mut sessions = BrowserSessions::new(tmpdir("ready-loading"));
        sessions
            .execute(&mut host, &json!({"action": "open", "url": "https://e/"}))
            .unwrap();
        assert_eq!(
            host.sleeps
                .iter()
                .filter(|ms| **ms == READY_POLL_MS)
                .count(),
            2
        );
    }

    #[test]
    fn scroll_resize_press_click_and_read_dispatch() {
        let (calls, mut host) = host_with(ViewConfig {
            listeners: false,
            ..Default::default()
        });
        let mut sessions = BrowserSessions::new(tmpdir("dispatch"));
        sessions
            .execute(&mut host, &json!({"action": "open", "url": "https://e/"}))
            .unwrap();
        sessions
            .execute(&mut host, &json!({"action": "scroll", "dy": 42}))
            .unwrap();
        sessions
            .execute(
                &mut host,
                &json!({"action": "resize", "width": 800, "height": 600}),
            )
            .unwrap();
        sessions
            .execute(&mut host, &json!({"action": "click", "selector": "#go"}))
            .unwrap();
        let out = sessions
            .execute(&mut host, &json!({"action": "read"}))
            .unwrap();
        assert_eq!(out["text"], "hi");
        let log = calls.borrow().log.clone();
        assert!(log.contains(&"scroll 0 42".to_string()));
        assert!(log.contains(&"resize 800 600".to_string()));
        assert!(log.contains(&"click_selector #go 10000".to_string()));
    }

    #[test]
    fn a_failed_create_view_propagates_the_webview_message() {
        let (_calls, mut host) = host_with(ViewConfig::default());
        host.create_fails = true;
        let mut sessions = BrowserSessions::new(tmpdir("no-webview"));
        let err = sessions
            .execute(&mut host, &json!({"action": "open", "url": "https://e/"}))
            .unwrap_err();
        assert_eq!(err, NO_WEBVIEW);
        assert!(sessions.views.is_empty());
    }
}

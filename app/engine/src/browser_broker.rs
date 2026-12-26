//! Host-side browser broker for untrusted turns (`src/browser/broker.ts`), R6.
//!
//! An untrusted turn's browser lives on the host, behind the existing daemon.
//! Its profile/endpoint are NEVER inside the model-writable workspace: a
//! symlink there must not redirect a privileged browser write into an
//! arbitrary host path. Each session gets
//! `<persona-dir>/browser-turns/turn-*` (0700) with an `owner.pid`, reaps
//! abandoned profiles older than an hour whose owner is gone, and hands the
//! persona's browser choice (`<persona-dir>/browser`) to the daemon.
//!
//! A screenshot comes back into the workspace as a fresh exclusive file
//! (`browser-<uuid>.png`, 0600); only the last 32 are kept. The returned
//! payload carries the path/url/title plus the image bytes as base64.
//!
//! `validateRequest` (`src/browser/session.ts`) and `browserCall`
//! (`src/browser/daemon.ts`) are seams: both modules are ported separately, so
//! the broker only orders their calls and enforces its own invariants.

use std::fs::{self, DirBuilder, OpenOptions};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::js;
use crate::liveness::is_alive;
use crate::memory::store::random_uuid;

/// Subdirectory of the persona dir that holds per-turn browser profiles.
pub const BROWSER_TURNS_DIR: &str = "browser-turns";
/// Atomic owner marker inside a turn profile directory.
pub const OWNER_PID_FILE: &str = "owner.pid";
/// `<persona-dir>/browser`: where the persona's browser choice lives.
pub const BROWSER_SETTINGS_DIR: &str = "browser";
/// Subdirectory the daemon writes screenshots into (relative to the profile).
pub const SCREENSHOTS_DIR: &str = "screenshots";
/// Profiles younger than this are never reaped.
pub const TURN_BROWSER_MAX_AGE_MS: f64 = 60.0 * 60.0 * 1_000.0;
/// Largest screenshot copied into the untrusted workspace.
pub const MAX_SCREENSHOT_BYTES: usize = 10 * 1024 * 1024;
/// How many recent screenshots stay in the workspace.
pub const SCREENSHOT_RETAIN: usize = 32;
/// `rm(..., { maxRetries: 5, retryDelay: 200 })`.
const RM_RETRIES: u32 = 5;
const RM_RETRY_DELAY_MS: u64 = 200;

/// The host functions the broker talks to. `validate_request` and
/// `browser_call` stand in for the unported `session.ts` / `daemon.ts`;
/// `check_aborted` is `signal.throwIfAborted()`, `sleep_ms` is `Bun.sleep`,
/// `pid` is `process.pid`, and `now_ms` is `Date.now()`.
pub trait BrowserBrokerHost {
    /// `validateRequest(raw)` from `src/browser/session.ts`.
    fn validate_request(&mut self, raw: Value) -> Result<Value, String>;
    /// `browserCall(root, request, signal, { settings })` from
    /// `src/browser/daemon.ts`. `settings` is `None` when the TS call omits
    /// the options object (`close`), which defaults settings to `root`.
    fn browser_call(
        &mut self,
        root: &Path,
        request: &Value,
        settings: Option<&Path>,
    ) -> Result<Value, String>;
    /// `signal.throwIfAborted()`.
    fn check_aborted(&self) -> Result<(), String>;
    /// `process.pid`, written to `owner.pid`.
    fn pid(&self) -> u32;
    /// `Bun.sleep(ms)`.
    fn sleep_ms(&mut self, ms: u64);
    /// `Date.now()`.
    fn now_ms(&self) -> f64;
}

/// `reapTurnBrowsers(parent, now)`: remove aged `turn-*` profile directories
/// whose recorded owner is gone. The parent is host-only, and `lstat` never
/// follows a planted symlink.
pub fn reap_turn_browsers(parent: &Path, now_ms: f64) -> io::Result<()> {
    let entries = fs::read_dir(parent)?;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with("turn-") || !entry.file_type()?.is_dir() {
            continue;
        }
        let path = entry.path();
        match reap_one(&path, now_ms) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn reap_one(path: &Path, now_ms: f64) -> io::Result<()> {
    let info = fs::symlink_metadata(path)?;
    if !info.file_type().is_dir() {
        return Ok(());
    }
    let mtime_ms = info.modified().map(js::ms_of).unwrap_or(now_ms);
    if now_ms - mtime_ms < TURN_BROWSER_MAX_AGE_MS {
        return Ok(());
    }
    let owner = fs::read_to_string(path.join(OWNER_PID_FILE)).unwrap_or_default();
    let pid = js_number(&owner);
    if pid.fract() == 0.0 && pid > 0.0 && pid.abs() <= 9_007_199_254_740_991.0 {
        if pid > i32::MAX as f64 {
            // Node's `process.kill` throws ERR_OUT_OF_RANGE (not ESRCH), which
            // the TS catch keeps: such an owner is treated as still holding it.
            return Ok(());
        }
        if is_alive(pid as i32) {
            return Ok(());
        }
    }
    remove_dir_all_retry(path, RM_RETRIES, RM_RETRY_DELAY_MS)
}

/// A turn's host-side browser session (`TurnBrowser`).
pub struct TurnBrowser<H: BrowserBrokerHost> {
    host: H,
    persona_dir: PathBuf,
    workspace: PathBuf,
    conversation: Option<String>,
    root: Option<PathBuf>,
    closed: bool,
    screenshots: Vec<PathBuf>,
}

impl<H: BrowserBrokerHost> TurnBrowser<H> {
    pub fn new(
        host: H,
        persona_dir: impl Into<PathBuf>,
        workspace: impl Into<PathBuf>,
        conversation: Option<String>,
    ) -> Self {
        Self {
            host,
            persona_dir: persona_dir.into(),
            workspace: workspace.into(),
            conversation,
            root: None,
            closed: false,
            screenshots: Vec::new(),
        }
    }

    /// The allocated profile root, once a mutating action created it.
    pub fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    pub fn closed(&self) -> bool {
        self.closed
    }

    /// Borrow the host seam (tests/embedding only).
    pub fn host(&self) -> &H {
        &self.host
    }

    pub fn host_mut(&mut self) -> &mut H {
        &mut self.host
    }

    /// `execute(raw)`: run one validated browser request for this turn.
    pub fn execute(&mut self, raw: Value) -> Result<Value, String> {
        self.host.check_aborted()?;
        if self.closed {
            return Err("Browser session is closed".into());
        }
        let mut request = self.host.validate_request(raw)?;
        if !js::truthy(request.get("session")) {
            if let Some(conversation) = &self.conversation {
                if let Some(object) = request.as_object_mut() {
                    object.insert(
                        "session".into(),
                        Value::String(sha256_hex(conversation.as_bytes())),
                    );
                }
            }
        }
        let action = request
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if self.root.is_none() && (action == "close" || action == "stop") {
            return Ok(json!({"result": {"running": false}}));
        }
        if self.root.is_none() {
            let root = self.create_root()?;
            self.root = Some(root);
        }
        let root = self.root.clone().expect("root set above");
        // The persona's browser choice applies to its sandboxed turns too.
        let settings = self.persona_dir.join(BROWSER_SETTINGS_DIR);
        let result = self.host.browser_call(&root, &request, Some(&settings))?;
        self.host.check_aborted()?;
        if action != "screenshot" {
            return Ok(json!({"result": result}));
        }
        let shot = result
            .as_object()
            .ok_or("Invalid browser screenshot path")?;
        let shot_path = shot
            .get("path")
            .and_then(Value::as_str)
            .ok_or("Invalid browser screenshot path")?;
        let expected = resolve_lexical(&root.join(SCREENSHOTS_DIR));
        let actual = resolve_lexical(Path::new(shot_path));
        if actual.parent() != Some(expected.as_path()) {
            return Err("Invalid browser screenshot path".into());
        }
        let bytes = fs::read(shot_path).map_err(|error| error.to_string())?;
        self.host.check_aborted()?;
        if bytes.len() > MAX_SCREENSHOT_BYTES {
            return Err("Screenshot exceeds 10 MB; reduce the viewport size".into());
        }
        // The only host write into untrusted scratch is a new random image at
        // its root. Exclusive creation refuses existing files AND symlinks.
        let path = self
            .workspace
            .join(format!("browser-{}.png", random_uuid()));
        write_exclusive(&path, &bytes, 0o600).map_err(|error| error.to_string())?;
        self.screenshots.push(path.clone());
        if self.screenshots.len() > SCREENSHOT_RETAIN {
            let excess = self.screenshots.len() - SCREENSHOT_RETAIN;
            for old in self.screenshots.drain(..excess) {
                let _ = fs::remove_file(old);
            }
        }
        let mut payload = Map::new();
        payload.insert(
            "path".into(),
            Value::String(path.to_string_lossy().into_owned()),
        );
        if let Some(url) = shot.get("url") {
            payload.insert("url".into(), url.clone());
        }
        if let Some(title) = shot.get("title") {
            payload.insert("title".into(), title.clone());
        }
        payload.insert("mimeType".into(), Value::String("image/png".into()));
        Ok(json!({
            "result": Value::Object(payload),
            "image": {"data": base64_encode(&bytes), "mimeType": "image/png"},
        }))
    }

    /// `close()`: stop the daemon worker (best effort), let it release its
    /// lock, then remove the disposable profile directory.
    pub fn close(&mut self) -> Result<(), String> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        let Some(root) = self.root.clone() else {
            return Ok(());
        };
        let _ = self
            .host
            .browser_call(&root, &json!({"action": "stop"}), None);
        // /shutdown acknowledges after Chrome cleanup; give the worker itself
        // time to release its lock before removing this host-only directory.
        self.host.sleep_ms(100);
        remove_dir_all_retry(&root, RM_RETRIES, RM_RETRY_DELAY_MS)
            .map_err(|error| error.to_string())
    }

    fn create_root(&mut self) -> Result<PathBuf, String> {
        let parent = self.persona_dir.join(BROWSER_TURNS_DIR);
        create_dir_all_mode(&parent, 0o700).map_err(|error| error.to_string())?;
        reap_turn_browsers(&parent, self.host.now_ms()).map_err(|error| error.to_string())?;
        let root = make_temp_dir(&parent).map_err(|error| error.to_string())?;
        let owner = self.host.pid().to_string();
        write_mode(&root.join(OWNER_PID_FILE), owner.as_bytes(), 0o600)
            .map_err(|error| error.to_string())?;
        Ok(root)
    }
}

/// `mkdtemp(join(parent, "turn-"))`: six random alphanumerics, mode 0700.
fn make_temp_dir(parent: &Path) -> io::Result<PathBuf> {
    const ALPHABET: &[u8; 62] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut last = io::Error::new(io::ErrorKind::AlreadyExists, "mkdtemp exhausted");
    for _ in 0..100 {
        let bytes: [u8; 6] = rand::random();
        let suffix: String = bytes
            .iter()
            .map(|b| ALPHABET[*b as usize % ALPHABET.len()] as char)
            .collect();
        let dir = parent.join(format!("turn-{suffix}"));
        let mut builder = DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&dir) {
            Ok(()) => return Ok(dir),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => last = error,
            Err(error) => return Err(error),
        }
    }
    Err(last)
}

fn create_dir_all_mode(dir: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let _ = mode;
        DirBuilder::new().recursive(true).mode(mode).create(dir)
    }
    #[cfg(not(unix))]
    {
        let _ = mode;
        fs::create_dir_all(dir)
    }
}

fn write_mode(path: &Path, contents: &[u8], mode: u32) -> io::Result<()> {
    use std::io::Write;
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(mode);
    }
    #[cfg(not(unix))]
    {
        let _ = mode;
    }
    let mut file = options.open(path)?;
    file.write_all(contents)
}

/// `writeFile(path, bytes, { flag: "wx", mode: 0o600 })`.
fn write_exclusive(path: &Path, contents: &[u8], mode: u32) -> io::Result<()> {
    use std::io::Write;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(mode);
    }
    #[cfg(not(unix))]
    {
        let _ = mode;
    }
    let mut file = options.open(path)?;
    file.write_all(contents)
}

/// `rm(path, { recursive: true, force: true, maxRetries, retryDelay })`.
fn remove_dir_all_retry(path: &Path, max_retries: u32, delay_ms: u64) -> io::Result<()> {
    let mut last = Ok(());
    for attempt in 0..=max_retries {
        match fs::remove_dir_all(path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                last = Err(error);
                if attempt < max_retries {
                    std::thread::sleep(Duration::from_millis(delay_ms));
                }
            }
        }
    }
    last
}

/// `path.resolve`: absolute, `.` skipped, `..` popped lexically.
fn resolve_lexical(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `Number(text)` for an owner file: JS whitespace trim, "" -> 0, decimal /
/// 0x / 0b / 0o / Infinity, anything else NaN.
fn js_number(raw: &str) -> f64 {
    let s = js::trim(raw);
    if s.is_empty() {
        return 0.0;
    }
    for (prefix, radix) in [
        ("0x", 16),
        ("0X", 16),
        ("0b", 2),
        ("0B", 2),
        ("0o", 8),
        ("0O", 8),
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            if rest.is_empty() {
                return f64::NAN;
            }
            return u128::from_str_radix(rest, radix)
                .map(|n| n as f64)
                .unwrap_or(f64::NAN);
        }
    }
    match s {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        "NaN" => return f64::NAN,
        _ => {}
    }
    // Rust's f64 parser accepts `inf`/`infinity`/`nan` in any case; JS Number
    // only accepts digit/exponent syntax here.
    let unsigned = s.trim_start_matches(['+', '-']);
    if unsigned.is_empty()
        || !unsigned
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '+' | '-'))
    {
        return f64::NAN;
    }
    s.parse::<f64>().unwrap_or(f64::NAN)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied();
        let b2 = chunk.get(2).copied();
        out.push(TABLE[(b0 >> 2) as usize] as char);
        let high = (b0 & 0x03) << 4;
        match (b1, b2) {
            (Some(b1), Some(b2)) => {
                out.push(TABLE[(high | (b1 >> 4)) as usize] as char);
                out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
                out.push(TABLE[(b2 & 0x3f) as usize] as char);
            }
            (Some(b1), None) => {
                out.push(TABLE[(high | (b1 >> 4)) as usize] as char);
                out.push(TABLE[((b1 & 0x0f) << 2) as usize] as char);
                out.push('=');
            }
            _ => {
                out.push(TABLE[high as usize] as char);
                out.push('=');
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;
    use std::time::{SystemTime, UNIX_EPOCH};

    type CallFn = Box<dyn FnMut(&Path, &Value, Option<&Path>) -> Result<Value, String>>;

    struct FakeHost {
        calls: Vec<(Value, Option<PathBuf>)>,
        validate_errors: Vec<String>,
        aborted: Rc<Cell<bool>>,
        sleep: Vec<u64>,
        pid: u32,
        now_ms: f64,
        call: CallFn,
    }

    impl FakeHost {
        fn new() -> Self {
            Self {
                calls: Vec::new(),
                validate_errors: Vec::new(),
                aborted: Rc::new(Cell::new(false)),
                sleep: Vec::new(),
                pid: std::process::id(),
                now_ms: now(),
                call: Box::new(|_, request, _| Ok(json!({"ok": request["action"]}))),
            }
        }

        fn with_call(
            mut self,
            call: impl FnMut(&Path, &Value, Option<&Path>) -> Result<Value, String> + 'static,
        ) -> Self {
            self.call = Box::new(call);
            self
        }

        fn aborted_flag(&self) -> Rc<Cell<bool>> {
            self.aborted.clone()
        }
    }

    impl BrowserBrokerHost for FakeHost {
        fn validate_request(&mut self, raw: Value) -> Result<Value, String> {
            if let Some(error) = self.validate_errors.pop() {
                return Err(error);
            }
            Ok(raw)
        }

        fn browser_call(
            &mut self,
            root: &Path,
            request: &Value,
            settings: Option<&Path>,
        ) -> Result<Value, String> {
            self.calls
                .push((request.clone(), settings.map(Path::to_path_buf)));
            (self.call)(root, request, settings)
        }

        fn check_aborted(&self) -> Result<(), String> {
            if self.aborted.get() {
                Err("This operation was aborted".into())
            } else {
                Ok(())
            }
        }

        fn pid(&self) -> u32 {
            self.pid
        }

        fn sleep_ms(&mut self, ms: u64) {
            self.sleep.push(ms);
        }

        fn now_ms(&self) -> f64 {
            self.now_ms
        }
    }

    fn now() -> f64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as f64
    }

    fn set_mtime(path: &Path, ms: f64) {
        let secs = (ms / 1000.0).floor();
        let nanos = ((ms - secs * 1000.0) * 1_000_000.0).max(0.0) as u32;
        let stamp = UNIX_EPOCH + Duration::new(secs as u64, nanos);
        let file = fs::File::open(path).unwrap();
        file.set_times(fs::FileTimes::new().set_modified(stamp))
            .unwrap();
    }

    fn temp_root() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let persona = dir.path().join("persona");
        fs::create_dir_all(&persona).unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        (dir, persona)
    }

    #[test]
    fn reap_removes_abandoned_profiles_but_preserves_recent_and_live_turns() {
        let (_dir, persona) = temp_root();
        let parent = persona.join(BROWSER_TURNS_DIR);
        fs::create_dir_all(&parent).unwrap();
        let old = now() - 2.0 * 60.0 * 60.0 * 1000.0;
        for name in [
            "turn-stale",
            "turn-crashed",
            "turn-recent",
            "turn-live",
            "unrelated",
        ] {
            let path = parent.join(name);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("profile-data"), "fixture").unwrap();
            if name == "turn-crashed" {
                fs::write(path.join(OWNER_PID_FILE), "2147483647").unwrap();
            }
            if name == "turn-live" {
                fs::write(path.join(OWNER_PID_FILE), std::process::id().to_string()).unwrap();
            }
            if name != "turn-recent" {
                set_mtime(&path, old);
            }
        }
        reap_turn_browsers(&parent, now()).unwrap();
        let mut names: Vec<String> = fs::read_dir(&parent)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["turn-live", "turn-recent", "unrelated"]);
        // Idempotent.
        reap_turn_browsers(&parent, now()).unwrap();
        reap_turn_browsers(&parent, now()).unwrap();
        assert_eq!(
            fs::read_to_string(parent.join("turn-live/profile-data")).unwrap(),
            "fixture"
        );
        assert_eq!(
            fs::read_to_string(parent.join("unrelated/profile-data")).unwrap(),
            "fixture"
        );
    }

    #[cfg(unix)]
    #[test]
    fn reap_never_follows_a_symlinked_turn_profile() {
        use std::os::unix::fs::symlink;
        let (_dir, persona) = temp_root();
        let parent = persona.join(BROWSER_TURNS_DIR);
        fs::create_dir_all(parent.join("unrelated")).unwrap();
        fs::write(parent.join("unrelated/profile-data"), "fixture").unwrap();
        symlink(parent.join("unrelated"), parent.join("turn-link")).unwrap();
        let old = now() - 2.0 * 60.0 * 60.0 * 1000.0;
        set_mtime(&parent.join("unrelated"), old);
        reap_turn_browsers(&parent, now()).unwrap();
        assert_eq!(
            fs::read_to_string(parent.join("turn-link/profile-data")).unwrap(),
            "fixture"
        );
    }

    #[test]
    fn reap_retains_profiles_whose_owner_file_has_a_non_esrch_kill_outcome() {
        let (_dir, persona) = temp_root();
        let parent = persona.join(BROWSER_TURNS_DIR);
        for name in ["turn-huge-pid", "turn-nan-pid", "turn-empty-pid"] {
            let path = parent.join(name);
            fs::create_dir_all(&path).unwrap();
            let owner = match name {
                "turn-huge-pid" => "9007199254740991",
                "turn-nan-pid" => "abc",
                _ => "",
            };
            fs::write(path.join(OWNER_PID_FILE), owner).unwrap();
            set_mtime(&path, now() - 2.0 * 60.0 * 60.0 * 1000.0);
        }
        reap_turn_browsers(&parent, now()).unwrap();
        // Huge pid is out of process.kill's int32 range (kept); NaN and empty
        // are not safe positive integers (reaped).
        assert!(parent.join("turn-huge-pid").exists());
        assert!(!parent.join("turn-nan-pid").exists());
        assert!(!parent.join("turn-empty-pid").exists());
    }

    #[test]
    fn execute_validates_and_rejects_a_closed_or_aborted_session() {
        let (_dir, persona) = temp_root();
        let host = FakeHost::new();
        let abort = host.aborted_flag();
        let mut browser = TurnBrowser::new(host, &persona, "/tmp/ws", None);
        abort.set(true);
        assert_eq!(
            browser.execute(json!({"action": "open"})).unwrap_err(),
            "This operation was aborted"
        );
        abort.set(false);
        browser
            .host_mut()
            .validate_errors
            .push("Unknown browser action".into());
        assert_eq!(
            browser.execute(json!({"action": "bogus"})).unwrap_err(),
            "Unknown browser action"
        );
        browser.closed = true;
        assert_eq!(
            browser.execute(json!({"action": "open"})).unwrap_err(),
            "Browser session is closed"
        );
        assert!(browser.host().calls.is_empty());
    }

    #[test]
    fn close_or_stop_before_a_root_exists_is_a_no_op_without_creating_profiles() {
        let (_dir, persona) = temp_root();
        for action in ["close", "stop"] {
            let host = FakeHost::new();
            let mut browser = TurnBrowser::new(host, &persona, "/tmp/ws", None);
            let out = browser.execute(json!({"action": action})).unwrap();
            assert_eq!(out, json!({"result": {"running": false}}));
            assert!(browser.root().is_none());
            assert!(browser.host().calls.is_empty());
            assert!(!persona.join(BROWSER_TURNS_DIR).exists());
        }
    }

    #[test]
    fn first_mutation_creates_a_private_turn_profile_with_owner_pid() {
        let (_dir, persona) = temp_root();
        let workspace = persona.parent().unwrap().join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let host = FakeHost::new();
        let mut browser = TurnBrowser::new(host, &persona, &workspace, None);
        let out = browser
            .execute(json!({"action": "open", "url": "http://127.0.0.1:1"}))
            .unwrap();
        assert_eq!(out, json!({"result": {"ok": "open"}}));
        let root = browser.root().unwrap().to_path_buf();
        assert_eq!(root.parent().unwrap(), persona.join(BROWSER_TURNS_DIR));
        assert!(root
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("turn-"));
        assert_eq!(
            fs::read_to_string(root.join(OWNER_PID_FILE)).unwrap(),
            std::process::id().to_string()
        );
        let calls = &browser.host().calls;
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].0,
            json!({"action": "open", "url": "http://127.0.0.1:1"})
        );
        assert_eq!(calls[0].1, Some(persona.join(BROWSER_SETTINGS_DIR)));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&root).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                fs::metadata(root.join(OWNER_PID_FILE))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn conversation_defaults_the_browser_session_to_its_sha256() {
        let (_dir, persona) = temp_root();
        let host = FakeHost::new();
        let mut browser = TurnBrowser::new(host, &persona, "/tmp/ws", Some("chat:42".into()));
        browser.execute(json!({"action": "open"})).unwrap();
        let expected = sha256_hex(b"chat:42");
        assert_eq!(browser.host().calls[0].0["session"], json!(expected));
        // An explicit session wins; falsy session (absent) gets the hash.
        browser
            .execute(json!({"action": "read", "session": "mine"}))
            .unwrap();
        assert_eq!(browser.host().calls[1].0["session"], json!("mine"));
        let host = FakeHost::new();
        let mut plain = TurnBrowser::new(host, &persona, "/tmp/ws", None);
        plain.execute(json!({"action": "open"})).unwrap();
        assert!(plain.host().calls[0].0.get("session").is_none());
    }

    fn screenshot_host() -> FakeHost {
        FakeHost::new().with_call(|root, request, _| {
            if request["action"] == "screenshot" {
                let shots = root.join(SCREENSHOTS_DIR);
                fs::create_dir_all(&shots).unwrap();
                let path = shots.join("shot.png");
                fs::write(&path, [0x89, b'P', b'N', b'G', 1, 2, 3]).unwrap();
                Ok(json!({
                    "path": path.to_string_lossy(),
                    "url": "http://example.test/",
                    "title": "Example",
                }))
            } else {
                Ok(json!({"ok": request["action"]}))
            }
        })
    }

    #[test]
    fn screenshot_is_written_exclusively_into_the_workspace_with_base64_image() {
        let (_dir, persona) = temp_root();
        let workspace = persona.parent().unwrap().join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let mut browser = TurnBrowser::new(screenshot_host(), &persona, &workspace, None);
        let out = browser.execute(json!({"action": "screenshot"})).unwrap();
        let path = out["result"]["path"].as_str().unwrap().to_string();
        assert!(path.starts_with(workspace.to_str().unwrap()));
        let name = Path::new(&path).file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("browser-") && name.ends_with(".png"));
        assert_eq!(out["result"]["url"], "http://example.test/");
        assert_eq!(out["result"]["title"], "Example");
        assert_eq!(out["result"]["mimeType"], "image/png");
        assert_eq!(out["image"]["mimeType"], "image/png");
        let bytes = [0x89, b'P', b'N', b'G', 1, 2, 3];
        assert_eq!(out["image"]["data"], "iVBORwECAw==");
        assert_eq!(fs::read(&path).unwrap(), bytes);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn screenshot_outside_the_profiles_screenshots_dir_is_refused() {
        let (_dir, persona) = temp_root();
        let workspace = persona.parent().unwrap().join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let host = FakeHost::new().with_call(|_, _request, _| {
            Ok(json!({"path": "/etc/passwd", "url": "http://x", "title": "x"}))
        });
        let mut browser = TurnBrowser::new(host, &persona, &workspace, None);
        assert_eq!(
            browser
                .execute(json!({"action": "screenshot"}))
                .unwrap_err(),
            "Invalid browser screenshot path"
        );
        // Sibling with a screenshots-looking name is still outside.
        let host = FakeHost::new().with_call(|root, _, _| {
            Ok(json!({"path": root.join("screenshots-other/x.png").to_string_lossy(), "url": "u", "title": "t"}))
        });
        let mut browser = TurnBrowser::new(host, &persona, &workspace, None);
        assert_eq!(
            browser
                .execute(json!({"action": "screenshot"}))
                .unwrap_err(),
            "Invalid browser screenshot path"
        );
        assert!(fs::read_dir(&workspace).unwrap().next().is_none());
    }

    #[test]
    fn screenshot_over_ten_megabytes_is_refused_before_touching_the_workspace() {
        let (_dir, persona) = temp_root();
        let workspace = persona.parent().unwrap().join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let host = FakeHost::new().with_call(|root, _, _| {
            let shots = root.join(SCREENSHOTS_DIR);
            fs::create_dir_all(&shots).unwrap();
            let path = shots.join("big.png");
            fs::write(&path, vec![0u8; MAX_SCREENSHOT_BYTES + 1]).unwrap();
            Ok(json!({"path": path.to_string_lossy(), "url": "u", "title": "t"}))
        });
        let mut browser = TurnBrowser::new(host, &persona, &workspace, None);
        assert_eq!(
            browser
                .execute(json!({"action": "screenshot"}))
                .unwrap_err(),
            "Screenshot exceeds 10 MB; reduce the viewport size"
        );
        assert!(fs::read_dir(&workspace).unwrap().next().is_none());
    }

    #[test]
    fn abort_after_the_browser_call_is_honoured_before_the_reply() {
        let (_dir, persona) = temp_root();
        let host = FakeHost::new();
        let abort = host.aborted_flag();
        let abort_in_call = abort.clone();
        let host = host.with_call(move |_, _, _| {
            abort_in_call.set(true);
            Ok(json!({"ok": true}))
        });
        let mut browser = TurnBrowser::new(host, &persona, "/tmp/ws", None);
        assert_eq!(
            browser.execute(json!({"action": "open"})).unwrap_err(),
            "This operation was aborted"
        );
    }

    #[test]
    fn only_the_last_32_screenshots_are_retained() {
        let (_dir, persona) = temp_root();
        let workspace = persona.parent().unwrap().join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let mut browser = TurnBrowser::new(screenshot_host(), &persona, &workspace, None);
        let mut paths = Vec::new();
        for _ in 0..34 {
            let out = browser.execute(json!({"action": "screenshot"})).unwrap();
            paths.push(PathBuf::from(out["result"]["path"].as_str().unwrap()));
        }
        assert!(!paths[0].exists());
        assert!(!paths[1].exists());
        for path in &paths[2..] {
            assert!(path.exists(), "{} missing", path.display());
        }
        let count = fs::read_dir(&workspace).unwrap().count();
        assert_eq!(count, SCREENSHOT_RETAIN);
    }

    #[test]
    fn close_stops_the_worker_waits_and_removes_the_profile_once() {
        let (_dir, persona) = temp_root();
        let workspace = persona.parent().unwrap().join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let host = FakeHost::new().with_call(|_, request, _| {
            if request["action"] == "stop" {
                Err("worker already gone".into())
            } else {
                Ok(json!({"ok": request["action"]}))
            }
        });
        let mut browser = TurnBrowser::new(host, &persona, &workspace, None);
        browser.execute(json!({"action": "open"})).unwrap();
        let root = browser.root().unwrap().to_path_buf();
        browser.close().unwrap();
        assert!(browser.closed());
        assert!(!root.exists());
        let calls = &browser.host().calls;
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1].0, json!({"action": "stop"}));
        assert_eq!(calls[1].1, None);
        assert_eq!(browser.host().sleep, vec![100]);
        // Second close is a no-op; a closed session executes nothing.
        browser.close().unwrap();
        assert_eq!(browser.host().calls.len(), 2);
        assert_eq!(
            browser.execute(json!({"action": "open"})).unwrap_err(),
            "Browser session is closed"
        );
    }

    #[test]
    fn close_without_a_root_never_calls_the_worker_or_sleeps() {
        let (_dir, persona) = temp_root();
        let mut browser = TurnBrowser::new(FakeHost::new(), &persona, "/tmp/ws", None);
        browser.close().unwrap();
        assert!(browser.closed());
        assert!(browser.host().calls.is_empty());
        assert!(browser.host().sleep.is_empty());
    }

    #[test]
    fn exclusive_write_refuses_an_existing_file_or_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("browser.png");
        write_exclusive(&path, b"one", 0o600).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"one");
        let err = write_exclusive(&path, b"two", 0o600).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&path).unwrap(), b"one");
    }

    #[test]
    fn js_number_matches_number_semantics_for_owner_files() {
        assert_eq!(js_number(" 42\n"), 42.0);
        assert_eq!(js_number(""), 0.0);
        assert_eq!(js_number("   "), 0.0);
        assert_eq!(js_number("0x10"), 16.0);
        assert_eq!(js_number("0b101"), 5.0);
        assert_eq!(js_number("0o17"), 15.0);
        assert_eq!(js_number("1e3"), 1000.0);
        assert!(js_number("abc").is_nan());
        assert!(js_number("0x").is_nan());
        assert!(js_number("Infinity").is_infinite());
        assert!(js_number("nan").is_nan());
    }

    #[test]
    fn base64_matches_rfc4648_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn resolve_lexical_matches_path_resolve_for_relative_segments() {
        let base = if cfg!(windows) { "C:\\work" } else { "/work" };
        let joined = resolve_lexical(Path::new(base).join("a/../b/./c").as_path());
        assert_eq!(joined, Path::new(base).join("b/c"));
    }
}

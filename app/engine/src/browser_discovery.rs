//! Launch-tested browser discovery and the persona's browser choice
//! (`src/browser/discovery.ts`, issue #810).
//!
//! Which Chrome-family executable a browser worker launches. Bun.WebView
//! takes the first executable it finds and never checks that it starts. On
//! Ubuntu that is often the Snap Chromium wrapper, whose confinement cannot
//! open a profile under a hidden `$HOME` directory such as
//! `~/.local/share/phantombot/...`, so every launch dies with "Chrome process
//! closed the pipe". Bun also refuses a second launch in the same process
//! after a failed one, so a fallback must be decided BEFORE the worker starts.
//!
//! Order of precedence:
//!   1. the persona's own choice (`phantombot browser use <browser|path>`)
//!   2. `BUN_CHROME_PATH` from the host environment (operator override)
//!   3. the last executable that launched for this persona (cached)
//!   4. a launch-tested cascade over installed browsers, Snap wrappers last
//!   5. Bun's own discovery, only when no known install exists at all
//!
//! Ported here: candidate discovery (native installs, Playwright's full
//! Chromium cache, Snap detection), the persona preference/detected cache
//! files, `resolveBrowserExecutable`, `chooseBrowser`, `browserStatus`, the
//! child environment whitelist and the parent side of the probe
//! (`probeBrowser`). The probe's CHILD (`__browser_probe` →
//! `runBrowserProbe`) drives the Bun.WebView runtime and stays in the
//! TypeScript entrypoint until the browser worker is ported; every other
//! function in the module lives here. `__browser_probe` is still handed over
//! by the root (R7) exactly like the rest of the unrouted surface.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

/// The internal subcommand the probe process is launched with.
pub const BROWSER_PROBE_SUBCOMMAND: &str = "__browser_probe";
/// The browser ids a preference may name, in browser order.
pub const BROWSER_IDS: [&str; 4] = ["chrome", "chromium", "brave", "edge"];
const PREFERENCE_FILE: &str = "preference.json";
const DETECTED_FILE: &str = "detected.json";
/// How long the probe process may take to prove a browser starts.
pub const PROBE_TIMEOUT_MS: u64 = 20_000;

/// Display name of one browser id (`BROWSER_NAMES`).
pub fn browser_name(id: &str) -> Option<&'static str> {
    match id {
        "chrome" => Some("Google Chrome"),
        "chromium" => Some("Chromium"),
        "brave" => Some("Brave"),
        "edge" => Some("Microsoft Edge"),
        _ => None,
    }
}

/// One installed Chrome-family executable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub id: String,
    pub path: String,
    pub snap: bool,
}

/// The host the discovery runs against. The TypeScript side takes this
/// interface as an option so tests can inject a fake filesystem; the live
/// implementation is `SystemHost`.
pub trait DiscoveryHost {
    /// `process.platform`: "linux", "darwin" or "win32" (other: no cache).
    fn platform(&self) -> &str;
    /// One environment variable (undefined → `None`).
    fn env(&self, name: &str) -> Option<String>;
    /// `statSync(path).isFile()`, following symlinks.
    fn is_file(&self, path: &str) -> bool;
    /// `Bun.which(name, { PATH })`.
    fn which(&self, name: &str) -> Option<String>;
    /// Directory entries that are directories (not followed).
    fn directories(&self, path: &str) -> Vec<String>;
    /// `realpathSync(path)`, or the input when unreadable.
    fn realpath(&self, path: &str) -> String;
    /// First bytes of a file decoded as latin1 ("" when unreadable).
    fn head(&self, path: &str) -> String;
}

/// Outcome of launch-testing one executable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeResult {
    Ok,
    Failed(String),
}

/// Test-launches one executable in a child process, exactly as the worker
/// would. `Err` is the TypeScript promise rejection.
pub trait ProbeFn {
    fn probe(&self, executable: &str, root: &str) -> Result<ProbeResult, String>;
}

/// Where the resolved executable came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserSource {
    Preference,
    Env,
    Detected,
    Probed,
    Bun,
}

impl BrowserSource {
    pub fn as_str(self) -> &'static str {
        match self {
            BrowserSource::Preference => "preference",
            BrowserSource::Env => "env",
            BrowserSource::Detected => "detected",
            BrowserSource::Probed => "probed",
            BrowserSource::Bun => "bun",
        }
    }
}

/// The executable the next worker launches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolution {
    pub path: Option<String>,
    pub source: BrowserSource,
    /// Set when a persona preference chose this browser id.
    pub choice: Option<String>,
}

impl Resolution {
    /// The JS object shape (`{ path?, source, choice? }`).
    pub fn to_json(&self) -> Value {
        let mut obj = serde_json::Map::new();
        if let Some(p) = &self.path {
            obj.insert("path".into(), json!(p));
        }
        obj.insert("source".into(), json!(self.source.as_str()));
        if let Some(c) = &self.choice {
            obj.insert("choice".into(), json!(c));
        }
        Value::Object(obj)
    }
}

/// `phantombot browser use` result: the saved browser and (except for `auto`)
/// the executable it starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChosenBrowser {
    pub browser: String,
    pub path: Option<String>,
}

impl ChosenBrowser {
    pub fn to_json(&self) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert("browser".into(), json!(self.browser));
        if let Some(p) = &self.path {
            obj.insert("path".into(), json!(p));
        }
        Value::Object(obj)
    }
}

/// The real host: process platform, `std::env`, and the standard filesystem.
pub struct SystemHost {
    env: HashMap<String, String>,
}

impl SystemHost {
    pub fn new() -> Self {
        Self::with_env(std::env::vars().collect())
    }

    pub fn with_env(env: HashMap<String, String>) -> Self {
        Self { env }
    }
}

impl Default for SystemHost {
    fn default() -> Self {
        Self::new()
    }
}

/// JS `process.platform` for the current build.
pub fn js_platform() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    }
}

impl DiscoveryHost for SystemHost {
    fn platform(&self) -> &str {
        js_platform()
    }

    fn env(&self, name: &str) -> Option<String> {
        self.env.get(name).cloned()
    }

    fn is_file(&self, path: &str) -> bool {
        std::fs::metadata(path)
            .map(|m| m.is_file())
            .unwrap_or(false)
    }

    fn which(&self, name: &str) -> Option<String> {
        let platform = self.platform();
        let path = match self.env.get("PATH") {
            Some(p) => p.clone(),
            None => self.env.get("Path").cloned().unwrap_or_default(),
        };
        let sep = if platform == "win32" { ';' } else { ':' };
        for dir in path.split(sep) {
            if dir.is_empty() {
                continue;
            }
            let candidate = join_path(platform, &[dir, name]);
            if self.is_file(&candidate) && is_executable(&candidate) {
                return Some(candidate);
            }
        }
        None
    }

    fn directories(&self, path: &str) -> Vec<String> {
        let mut out = Vec::new();
        if let Ok(rd) = std::fs::read_dir(path) {
            for entry in rd.flatten() {
                if let Ok(ft) = entry.file_type() {
                    if ft.is_dir() {
                        out.push(entry.file_name().to_string_lossy().into_owned());
                    }
                }
            }
        }
        out
    }

    fn realpath(&self, path: &str) -> String {
        std::fs::canonicalize(path)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| path.to_string())
    }

    fn head(&self, path: &str) -> String {
        let Ok(mut file) = std::fs::File::open(path) else {
            return String::new();
        };
        let mut buf = [0u8; 4096];
        let Ok(n) = file.read(&mut buf) else {
            return String::new();
        };
        buf[..n].iter().map(|&b| b as char).collect()
    }
}

fn is_executable(path: &str) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        true
    }
}

/// `path.isAbsolute` for the given platform.
fn is_absolute(platform: &str, path: &str) -> bool {
    if platform == "win32" {
        let bytes = path.as_bytes();
        path.starts_with('/')
            || path.starts_with('\\')
            || (bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic())
    } else {
        path.starts_with('/')
    }
}

/// `path.join(...)` for the given platform. Parts are known-clean constants
/// and environment roots, so redundant separators only need trimming at the
/// boundary, matching Node's join for the shapes used here.
fn join_path(platform: &str, parts: &[&str]) -> String {
    let sep = if platform == "win32" { '\\' } else { '/' };
    let mut out = String::new();
    for part in parts {
        if part.is_empty() {
            continue;
        }
        if out.is_empty() {
            out.push_str(part);
        } else if out.ends_with(sep) {
            out.push_str(part.trim_start_matches(sep));
        } else {
            out.push(sep);
            out.push_str(part.trim_start_matches(sep));
        }
    }
    out
}

fn platform_candidates(host: &dyn DiscoveryHost) -> Vec<Candidate> {
    let platform = host.platform();
    let mut out = Vec::new();
    if platform == "darwin" {
        let apps = [
            ("chrome", "Google Chrome.app/Contents/MacOS/Google Chrome"),
            ("chromium", "Chromium.app/Contents/MacOS/Chromium"),
            ("brave", "Brave Browser.app/Contents/MacOS/Brave Browser"),
            ("edge", "Microsoft Edge.app/Contents/MacOS/Microsoft Edge"),
        ];
        let mut roots: Vec<String> = vec!["/Applications".to_string()];
        if let Some(home) = host.env("HOME") {
            if !home.is_empty() {
                roots.push(join_path("darwin", &[&home, "Applications"]));
            }
        }
        for (id, app) in apps {
            for root in &roots {
                out.push(Candidate {
                    id: id.into(),
                    path: join_path("darwin", &[root, app]),
                    snap: false,
                });
            }
        }
    } else if platform == "win32" {
        let pf = match host.env("PROGRAMFILES") {
            Some(v) => Some(v),
            None => host.env("ProgramFiles"),
        };
        let mut roots: Vec<String> = Vec::new();
        for r in [pf, host.env("ProgramFiles(x86)"), host.env("LOCALAPPDATA")]
            .into_iter()
            .flatten()
        {
            if !r.is_empty() {
                roots.push(r);
            }
        }
        let apps = [
            ("chrome", "Google\\Chrome\\Application\\chrome.exe"),
            ("chromium", "Chromium\\Application\\chrome.exe"),
            (
                "brave",
                "BraveSoftware\\Brave-Browser\\Application\\brave.exe",
            ),
            ("edge", "Microsoft\\Edge\\Application\\msedge.exe"),
        ];
        for (id, app) in apps {
            for root in &roots {
                let trimmed = root.trim_end_matches(['\\', '/']);
                out.push(Candidate {
                    id: id.into(),
                    path: format!("{trimmed}\\{app}"),
                    snap: false,
                });
            }
        }
    } else {
        let on_path = |id: &str, names: &[&str], out: &mut Vec<Candidate>| {
            for name in names {
                if let Some(found) = host.which(name) {
                    out.push(Candidate {
                        id: id.into(),
                        path: found,
                        snap: false,
                    });
                }
            }
        };
        on_path(
            "chrome",
            &["google-chrome-stable", "google-chrome"],
            &mut out,
        );
        out.push(Candidate {
            id: "chrome".into(),
            path: "/opt/google/chrome/chrome".into(),
            snap: false,
        });
        on_path("chromium", &["chromium", "chromium-browser"], &mut out);
        out.push(Candidate {
            id: "chromium".into(),
            path: "/usr/lib/chromium/chromium".into(),
            snap: false,
        });
        out.push(Candidate {
            id: "chromium".into(),
            path: "/snap/bin/chromium".into(),
            snap: false,
        });
        on_path("brave", &["brave-browser", "brave"], &mut out);
        out.push(Candidate {
            id: "brave".into(),
            path: "/opt/brave.com/brave/brave-browser".into(),
            snap: false,
        });
        out.push(Candidate {
            id: "brave".into(),
            path: "/snap/bin/brave".into(),
            snap: false,
        });
        on_path(
            "edge",
            &["microsoft-edge-stable", "microsoft-edge"],
            &mut out,
        );
        out.push(Candidate {
            id: "edge".into(),
            path: "/opt/microsoft/msedge/msedge".into(),
            snap: false,
        });
    }
    out
}

fn is_chromium_revision(name: &str) -> bool {
    match name.strip_prefix("chromium-") {
        Some(rest) => !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()),
        None => false,
    }
}

/// Only the user's known Playwright cache, never a recursive/cwd search.
/// Full Chromium builds only: headless-shell is not a WebView browser.
/// Layouts cover both the older Chromium archives and newer Chrome for
/// Testing archives.
fn cached_candidates(host: &dyn DiscoveryHost) -> Vec<Candidate> {
    let platform = host.platform();
    // TS `if (env.PLAYWRIGHT_BROWSERS_PATH)` is a truthiness test: an empty
    // value falls through to the platform cache roots.
    let configured = host
        .env("PLAYWRIGHT_BROWSERS_PATH")
        .filter(|p| !p.is_empty());
    let root: Option<String> = if let Some(p) = configured {
        // Playwright's "0" means project-local storage; relative paths
        // likewise depend on cwd and must never become implicit host
        // executable choices.
        if !is_absolute(platform, &p) {
            return Vec::new();
        }
        Some(p)
    } else if platform == "win32" {
        host.env("LOCALAPPDATA")
            .filter(|p| !p.is_empty() && is_absolute(platform, p))
            .map(|p| join_path(platform, &[&p, "ms-playwright"]))
    } else if platform == "darwin" {
        host.env("HOME")
            .filter(|p| !p.is_empty() && is_absolute(platform, p))
            .map(|p| join_path(platform, &[&p, "Library", "Caches", "ms-playwright"]))
    } else if platform == "linux" {
        let cache = match host.env("XDG_CACHE_HOME") {
            Some(x) if !x.is_empty() && is_absolute(platform, &x) => Some(x),
            _ => host
                .env("HOME")
                .filter(|h| !h.is_empty() && is_absolute(platform, h))
                .map(|h| join_path(platform, &[&h, ".cache"])),
        };
        cache.map(|c| join_path(platform, &[&c, "ms-playwright"]))
    } else {
        None
    };
    let Some(root) = root else {
        return Vec::new();
    };
    let layouts: Vec<Vec<&str>> = match platform {
        "win32" => vec![
            vec!["chrome-win64", "chrome.exe"],
            vec!["chrome-win", "chrome.exe"],
        ],
        "darwin" => vec![
            vec![
                "chrome-mac-arm64",
                "Google Chrome for Testing.app",
                "Contents",
                "MacOS",
                "Google Chrome for Testing",
            ],
            vec![
                "chrome-mac-x64",
                "Google Chrome for Testing.app",
                "Contents",
                "MacOS",
                "Google Chrome for Testing",
            ],
            vec![
                "chrome-mac",
                "Chromium.app",
                "Contents",
                "MacOS",
                "Chromium",
            ],
        ],
        _ => vec![
            vec!["chrome-linux64", "chrome"],
            vec!["chrome-linux-arm64", "chrome"],
            vec!["chrome-linux", "chrome"],
        ],
    };
    let mut revisions: Vec<String> = host
        .directories(&root)
        .into_iter()
        .filter(|name| is_chromium_revision(name))
        .collect();
    let revision_number = |name: &str| -> f64 { name[9..].parse::<f64>().unwrap_or(-1.0) };
    revisions.sort_by(|a, b| {
        revision_number(b)
            .partial_cmp(&revision_number(a))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut out = Vec::new();
    for revision in revisions {
        for layout in &layouts {
            let mut parts: Vec<&str> = vec![&root, &revision];
            parts.extend(layout.iter().copied());
            out.push(Candidate {
                id: "chromium".into(),
                path: join_path(platform, &parts),
                snap: false,
            });
        }
    }
    out
}

fn is_snap_launcher(real: &str) -> bool {
    real.ends_with("/sbin/snap") || real.ends_with("/bin/snap")
}

/// A Snap, or Ubuntu's `chromium-browser` shell wrapper that execs one.
pub fn is_snap(host: &dyn DiscoveryHost, path: &str) -> bool {
    if host.platform() != "linux" {
        return false;
    }
    // /snap/bin/<app> is a symlink to the shared `snap` launcher (/usr/bin/snap).
    let real = host.realpath(path);
    if path.starts_with("/snap/") || real.starts_with("/snap/") || is_snap_launcher(&real) {
        return true;
    }
    let head = host.head(path);
    head.starts_with("#!") && head.contains("/snap/")
}

/// Installed Chrome-family executables in launch-preference order: Chrome,
/// Chromium, Brave, Edge, then cached Chromium; every Snap last. Deduplicated
/// by real path so a symlink and its target are probed once.
pub fn browser_candidates(host: &dyn DiscoveryHost) -> Vec<Candidate> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut found: Vec<Candidate> = Vec::new();
    let mut all = platform_candidates(host);
    all.extend(cached_candidates(host));
    for c in all {
        if !host.is_file(&c.path) {
            continue;
        }
        let real = host.realpath(&c.path);
        // Every Snap app resolves to the one launcher; keep those apart by name.
        let key = if is_snap_launcher(&real) {
            c.path.clone()
        } else {
            real
        };
        if !seen.insert(key) {
            continue;
        }
        found.push(Candidate {
            id: c.id,
            path: c.path.clone(),
            snap: is_snap(host, &c.path),
        });
    }
    let mut ordered: Vec<Candidate> = found.iter().filter(|c| !c.snap).cloned().collect();
    ordered.extend(found.into_iter().filter(|c| c.snap));
    ordered
}

/// Launch argv shared by the worker and the probe: a probe that launched
/// differently would vouch for a browser the worker cannot start.
pub fn chrome_argv(platform: &str) -> Vec<&'static str> {
    if platform == "darwin" {
        vec!["--use-mock-keychain"]
    } else {
        vec![]
    }
}

/// Environment names a browser child may see: OS environment, not the
/// persona's decrypted vault.
pub const BROWSER_CHILD_ENV_NAMES: &[&str] = &[
    "PATH",
    "Path",
    "HOME",
    "USERPROFILE",
    "LOCALAPPDATA",
    "APPDATA",
    "PROGRAMFILES",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "SYSTEMROOT",
    "SystemRoot",
    "WINDIR",
    "TEMP",
    "TMP",
    "TMPDIR",
    "LANG",
    "LC_ALL",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XDG_RUNTIME_DIR",
    "XDG_CACHE_HOME",
    "BUN_CHROME_PATH",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
];

/// Browser children need OS environment, not the persona's decrypted vault.
/// Returns the whitelisted pairs in the same order as the TypeScript list.
pub fn browser_child_env(env: &HashMap<String, String>) -> Vec<(String, String)> {
    BROWSER_CHILD_ENV_NAMES
        .iter()
        .filter_map(|name| env.get(*name).map(|v| ((*name).to_string(), v.clone())))
        .collect()
}

fn io_err(e: std::io::Error) -> String {
    e.to_string()
}

fn create_dir_0700(dir: &str) -> Result<(), String> {
    if Path::new(dir).is_dir() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(io_err)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir).map_err(io_err)
    }
}

fn unique_token() -> String {
    let a: u64 = rand::random();
    let b: u64 = rand::random();
    format!("{a:016x}{b:016x}")
}

fn write_private(dir: &str, name: &str, content: &str) -> Result<(), String> {
    create_dir_0700(dir)?;
    let temporary = join_path(
        js_platform(),
        &[
            dir,
            &format!("{name}.{}.{}.tmp", std::process::id(), unique_token()),
        ],
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temporary)
            .map_err(io_err)?;
        use std::io::Write;
        file.write_all(content.as_bytes()).map_err(io_err)?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(&temporary, content).map_err(io_err)?;
    }
    std::fs::rename(&temporary, join_path(js_platform(), &[dir, name])).map_err(io_err)
}

fn read_json(path: &str) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str::<Value>(&text).ok()
}

fn json_string(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

fn write_preference(settings: &str, browser: &str, path: &str) -> Result<(), String> {
    let content = format!(
        "{{\n  \"browser\": {},\n  \"path\": {}\n}}\n",
        json_string(browser),
        json_string(path)
    );
    write_private(settings, PREFERENCE_FILE, &content)
}

fn write_detected(settings: &str, path: &str, checked_at: &str) -> Result<(), String> {
    let content = format!(
        "{{\n  \"path\": {},\n  \"checkedAt\": {}\n}}\n",
        json_string(path),
        json_string(checked_at)
    );
    write_private(settings, DETECTED_FILE, &content)
}

/// Current UTC time as `new Date().toISOString()` (`2026-12-22T05:50:04.856Z`).
pub fn iso_now() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs() as i64;
    let millis = now.subsec_millis();
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        year,
        month,
        day,
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60,
        millis
    )
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Forget the cached auto-detected executable (it failed to start).
pub fn forget_detected(settings: &str) -> Result<(), String> {
    let path = join_path(js_platform(), &[settings, DETECTED_FILE]);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io_err(e)),
    }
}

fn describe(c: &Candidate) -> String {
    if c.snap {
        format!("{} (Snap)", c.path)
    } else {
        c.path.clone()
    }
}

struct FirstStart {
    found: Option<Candidate>,
    tried: Vec<String>,
}

fn first_that_starts(
    candidates: &[Candidate],
    root: &str,
    probe: &dyn ProbeFn,
) -> Result<FirstStart, String> {
    let mut tried: Vec<String> = Vec::new();
    for c in candidates {
        match probe.probe(&c.path, root)? {
            ProbeResult::Ok => {
                return Ok(FirstStart {
                    found: Some(c.clone()),
                    tried,
                });
            }
            ProbeResult::Failed(error) => {
                tried.push(format!("{}: {}", describe(c), error));
            }
        }
    }
    Ok(FirstStart { found: None, tried })
}

/// Which executable the next worker launches. `settings` holds the persona's
/// choice and cache (`<persona-dir>/browser`); `root` is where the worker's
/// own profile lives, so probes run next to it. Errors when nothing can start.
pub fn resolve_browser_executable(
    settings: &str,
    root: &str,
    host: &dyn DiscoveryHost,
    probe: &dyn ProbeFn,
) -> Result<Resolution, String> {
    let platform = host.platform();
    let preference = read_json(&join_path(platform, &[settings, PREFERENCE_FILE]));
    if let Some(pref) = preference
        .as_ref()
        .and_then(|v| v.get("browser"))
        .and_then(|v| v.as_str())
    {
        if !pref.is_empty() {
            let pref_path = preference
                .as_ref()
                .and_then(|v| v.get("path"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if !pref_path.is_empty() && host.is_file(pref_path) {
                return Ok(Resolution {
                    path: Some(pref_path.to_string()),
                    source: BrowserSource::Preference,
                    choice: Some(pref.to_string()),
                });
            }
            // The chosen browser moved (update, reinstall): find it again,
            // but never silently swap in a different browser than the one
            // that was chosen.
            if BROWSER_IDS.contains(&pref) {
                let candidates: Vec<Candidate> = browser_candidates(host)
                    .into_iter()
                    .filter(|c| c.id == pref)
                    .collect();
                let started = first_that_starts(&candidates, root, probe)?;
                if let Some(found) = started.found {
                    write_preference(settings, pref, &found.path)?;
                    return Ok(Resolution {
                        path: Some(found.path),
                        source: BrowserSource::Preference,
                        choice: Some(pref.to_string()),
                    });
                }
                let detail = if started.tried.is_empty() {
                    " (not installed)".to_string()
                } else {
                    format!(": {}", started.tried.join("; "))
                };
                return Err(format!(
                    "The chosen browser '{pref}' cannot start{detail}. Run 'phantombot browser use auto' or choose another with 'phantombot browser use <browser>'."
                ));
            }
            return Err(format!(
                "The chosen browser '{pref}' no longer exists. Run 'phantombot browser use auto' or choose another with 'phantombot browser use <browser>'."
            ));
        }
    }
    if let Some(chrome) = host.env("BUN_CHROME_PATH") {
        if !chrome.is_empty() {
            return Ok(Resolution {
                path: Some(chrome),
                source: BrowserSource::Env,
                choice: None,
            });
        }
    }
    let detected = read_json(&join_path(platform, &[settings, DETECTED_FILE]));
    if let Some(path) = detected
        .as_ref()
        .and_then(|v| v.get("path"))
        .and_then(|v| v.as_str())
    {
        if !path.is_empty() && host.is_file(path) {
            return Ok(Resolution {
                path: Some(path.to_string()),
                source: BrowserSource::Detected,
                choice: None,
            });
        }
    }
    let candidates = browser_candidates(host);
    // Unknown layout (Flatpak, NixOS, a custom prefix): keep Bun's own search.
    if candidates.is_empty() {
        return Ok(Resolution {
            path: None,
            source: BrowserSource::Bun,
            choice: None,
        });
    }
    let started = first_that_starts(&candidates, root, probe)?;
    let found = match started.found {
        Some(f) => f,
        None => {
            let cache_paths: HashSet<String> = cached_candidates(host)
                .into_iter()
                .map(|c| c.path)
                .collect();
            let hint = if platform == "linux"
                && candidates.iter().all(|c| cache_paths.contains(&c.path))
            {
                " Cached Chromium on Linux needs a working sandbox; if the adjacent chrome-sandbox helper is not configured, an operator must set its owner to root:root and mode to 4755 (see docs/reference/browser.md)."
            } else {
                ""
            };
            return Err(format!(
                "No installed browser could start: {}.{hint} Install Chrome, Chromium, Brave or Edge, or choose an executable with 'phantombot browser use <path>'.",
                started.tried.join("; ")
            ));
        }
    };
    write_detected(settings, &found.path, &iso_now())?;
    Ok(Resolution {
        path: Some(found.path),
        source: BrowserSource::Probed,
        choice: None,
    })
}

/// `phantombot browser use <choice>`: a browser id, an absolute executable
/// path, or `auto`. The choice is test-launched before it is saved, so a
/// persona never pins a browser that cannot start.
pub fn choose_browser(
    settings: &str,
    choice: &str,
    host: &dyn DiscoveryHost,
    probe: &dyn ProbeFn,
) -> Result<ChosenBrowser, String> {
    let platform = host.platform();
    let value = crate::js::trim(choice);
    if value.to_lowercase() == "auto" {
        let pref = join_path(platform, &[settings, PREFERENCE_FILE]);
        match std::fs::remove_file(&pref) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_err(e)),
        }
        forget_detected(settings)?;
        return Ok(ChosenBrowser {
            browser: "auto".into(),
            path: None,
        });
    }
    let candidates: Vec<Candidate>;
    let lower = value.to_lowercase();
    if BROWSER_IDS.contains(&lower.as_str()) {
        candidates = browser_candidates(host)
            .into_iter()
            .filter(|c| c.id == lower)
            .collect();
        if candidates.is_empty() {
            let name = browser_name(&lower).unwrap_or(&lower);
            let installed: Vec<String> =
                browser_candidates(host).into_iter().map(|c| c.id).collect();
            let list = if installed.is_empty() {
                "none".to_string()
            } else {
                installed.join(", ")
            };
            return Err(format!("{name} is not installed here. Installed: {list}."));
        }
    } else if is_absolute(platform, value) {
        if !host.is_file(value) {
            return Err(format!("No executable file at {value}"));
        }
        candidates = vec![Candidate {
            id: "chrome".into(),
            path: value.to_string(),
            snap: is_snap(host, value),
        }];
    } else {
        return Err(format!(
            "Choose one of {}, auto, or an absolute path to a Chrome-family executable",
            BROWSER_IDS.join(", ")
        ));
    }
    let started = first_that_starts(&candidates, settings, probe)?;
    let Some(found) = started.found else {
        return Err(format!(
            "Not saved: it cannot start ({}).",
            started.tried.join("; ")
        ));
    };
    let browser = if is_absolute(platform, value) {
        value.to_string()
    } else {
        lower
    };
    write_preference(settings, &browser, &found.path)?;
    Ok(ChosenBrowser {
        browser,
        path: Some(found.path),
    })
}

/// `phantombot browser list`: installed browsers and what the next launch
/// uses, without launching anything.
pub fn browser_status(settings: &str, host: &dyn DiscoveryHost) -> Value {
    let platform = host.platform();
    let preference = read_json(&join_path(platform, &[settings, PREFERENCE_FILE]));
    let detected = read_json(&join_path(platform, &[settings, DETECTED_FILE]));
    let pref_browser = preference
        .as_ref()
        .and_then(|v| v.get("browser"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());
    let using = if let Some(browser) = pref_browser {
        let path = preference
            .as_ref()
            .and_then(|v| v.get("path"))
            .and_then(|v| v.as_str())
            .map(|p| json!(p))
            .unwrap_or(Value::Null);
        json!({ "source": "preference", "browser": browser, "path": path })
    } else if let Some(chrome) = host.env("BUN_CHROME_PATH").filter(|s| !s.is_empty()) {
        json!({ "source": "env", "path": chrome })
    } else if let Some(path) = detected
        .as_ref()
        .and_then(|v| v.get("path"))
        .and_then(|v| v.as_str())
        .filter(|p| !p.is_empty() && host.is_file(p))
    {
        json!({ "source": "detected", "path": path })
    } else {
        json!({
            "source": "auto",
            "path": Value::Null,
            "note": "detected on the next open"
        })
    };
    let installed: Vec<Value> = browser_candidates(host)
        .into_iter()
        .map(|c| {
            json!({
                "browser": c.id,
                "name": browser_name(&c.id).unwrap_or(&c.id),
                "path": c.path,
                "snap": c.snap,
            })
        })
        .collect();
    json!({
        "using": using,
        "installed": installed,
        "choose": "phantombot browser use <chrome|chromium|brave|edge|/path/to/executable|auto>",
    })
}

fn cleanup_probe_dir(dir: &str) {
    for _ in 0..12 {
        let _ = std::fs::remove_dir_all(dir);
        std::thread::sleep(Duration::from_millis(250));
        if !Path::new(dir).exists() {
            break;
        }
    }
}

fn probe_failure_reason(out: &str, timeouts: bool, code: Option<i32>) -> String {
    if timeouts {
        return format!("did not start within {}s", PROBE_TIMEOUT_MS / 1000);
    }
    let last = out
        .split('\n')
        .rev()
        .map(crate::js::trim)
        .find(|line| !line.is_empty() && !line.starts_with('['))
        .map(|line| line.to_string());
    let reason = last.unwrap_or_else(|| {
        format!(
            "exit {}",
            code.map(|c| c.to_string())
                .unwrap_or_else(|| "null".to_string())
        )
    });
    reason.chars().take(300).collect()
}

/// Test-launch one executable in a child process, exactly as the worker would:
/// same argv, same OS-only environment, and a throwaway profile INSIDE the real
/// browser root (Snap confinement fails on the location, not the binary).
///
/// The child is this binary's own `__browser_probe` entrypoint. While the
/// browser worker (`Bun.WebView`) is still TypeScript, that entrypoint is
/// handed over to the TypeScript engine (R7's root hand-over); the parent side
/// here matches `probeBrowser` byte for byte in timeout, environment, argv and
/// cleanup.
pub fn probe_browser(executable: &str, root: &str) -> Result<ProbeResult, String> {
    create_dir_0700(root)?;
    let dir = join_path(js_platform(), &[root, &format!("probe-{}", unique_token())]);
    create_dir_0700(&dir)?;

    let result = (|| -> Result<ProbeResult, String> {
        let exe = std::env::current_exe().map_err(io_err)?;
        let mut cmd = Command::new(&exe);
        cmd.arg(BROWSER_PROBE_SUBCOMMAND).arg(executable).arg(&dir);
        // argv: the compiled binary takes no script argument (TypeScript's
        // isCompiledBinary() branch); the compiled Rust binary is the app.
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let env: HashMap<String, String> = std::env::vars().collect();
        cmd.env_clear();
        for (k, v) in browser_child_env(&env) {
            cmd.env(k, v);
        }
        // Own process group (POSIX): launchers are often shell wrappers, so
        // Chrome is a grandchild that must be reaped with the probe, not left
        // running.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                return Ok(ProbeResult::Failed(
                    e.to_string().chars().take(300).collect(),
                ));
            }
        };
        let pid = child.id() as i32;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let out_reader = std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut s) = stdout {
                let _ = s.read_to_end(&mut buf);
            }
            buf
        });
        let err_reader = std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut s) = stderr {
                let _ = s.read_to_end(&mut buf);
            }
            buf
        });
        let deadline = Instant::now() + Duration::from_millis(PROBE_TIMEOUT_MS);
        let mut code: Option<i32> = None;
        let mut timed_out = false;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    code = status.code();
                    break;
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        timed_out = true;
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => {
                    let _ = child.kill();
                    return Err(io_err(e));
                }
            }
        }
        // Reap the whole group on POSIX (wrappers spawn Chrome as a grandchild).
        #[cfg(unix)]
        {
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
        let out_bytes = out_reader.join().unwrap_or_default();
        let err_bytes = err_reader.join().unwrap_or_default();
        let mut out = String::new();
        out.push_str(&String::from_utf8_lossy(&out_bytes));
        out.push_str(&String::from_utf8_lossy(&err_bytes));
        if code == Some(0) && out.contains("phantombot-browser-probe-ok") {
            return Ok(ProbeResult::Ok);
        }
        Ok(ProbeResult::Failed(probe_failure_reason(
            &out, timed_out, code,
        )))
    })();
    cleanup_probe_dir(&dir);
    result
}

/// The live probe used by the default options: `probeBrowser`.
pub struct LiveProbe;

impl ProbeFn for LiveProbe {
    fn probe(&self, executable: &str, root: &str) -> Result<ProbeResult, String> {
        probe_browser(executable, root)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const SNAP_WRAPPER: &str =
        "#!/bin/sh\nif ! [ -x /snap/bin/chromium ]; then exit 1; fi\nexec /snap/bin/chromium \"$@\"\n";

    struct TestHost {
        platform: String,
        env: HashMap<String, String>,
        files: HashMap<String, String>,
        links: HashMap<String, String>,
        dirs: HashMap<String, Vec<String>>,
        which: HashMap<String, String>,
    }

    impl DiscoveryHost for TestHost {
        fn platform(&self) -> &str {
            &self.platform
        }
        fn env(&self, name: &str) -> Option<String> {
            self.env.get(name).cloned()
        }
        fn is_file(&self, path: &str) -> bool {
            self.files.contains_key(path)
        }
        fn which(&self, name: &str) -> Option<String> {
            self.which.get(name).cloned()
        }
        fn directories(&self, path: &str) -> Vec<String> {
            self.dirs.get(path).cloned().unwrap_or_default()
        }
        fn realpath(&self, path: &str) -> String {
            self.links
                .get(path)
                .cloned()
                .unwrap_or_else(|| path.to_string())
        }
        fn head(&self, path: &str) -> String {
            self.files.get(path).cloned().unwrap_or_default()
        }
    }

    fn map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    /// Ubuntu like the VPS in #810: the chromium-browser Snap wrapper plus Brave.
    fn linux_host(
        files: &[(&str, &str)],
        env: &[(&str, &str)],
        links: &[(&str, &str)],
    ) -> TestHost {
        let mut all: HashMap<String, String> = map(&[
            ("/usr/bin/chromium-browser", SNAP_WRAPPER),
            ("/snap/bin/chromium", "ELF"),
            ("/usr/bin/brave-browser", ""),
            (
                "/opt/brave.com/brave/brave-browser",
                "#!/bin/bash\nexec /opt/brave.com/brave/brave \"$@\"\n",
            ),
        ]);
        for (k, v) in files {
            all.insert((*k).to_string(), (*v).to_string());
        }
        let mut all_links: HashMap<String, String> = map(&[
            (
                "/usr/bin/brave-browser",
                "/opt/brave.com/brave/brave-browser",
            ),
            ("/snap/bin/chromium", "/usr/bin/snap"),
        ]);
        for (k, v) in links {
            all_links.insert((*k).to_string(), (*v).to_string());
        }
        let mut which = HashMap::new();
        for key in all.keys() {
            if let Some(name) = key.strip_prefix("/usr/bin/") {
                which.insert(name.to_string(), key.clone());
            }
        }
        TestHost {
            platform: "linux".into(),
            env: map(env),
            files: all,
            links: all_links,
            dirs: HashMap::new(),
            which,
        }
    }

    struct RecordingProbe {
        failing: Vec<String>,
        probed: RefCell<Vec<String>>,
    }

    impl RecordingProbe {
        fn new(failing: &[&str]) -> Self {
            Self {
                failing: failing.iter().map(|s| s.to_string()).collect(),
                probed: RefCell::new(Vec::new()),
            }
        }
        fn probed(&self) -> Vec<String> {
            self.probed.borrow().clone()
        }
    }

    impl ProbeFn for RecordingProbe {
        fn probe(&self, executable: &str, _root: &str) -> Result<ProbeResult, String> {
            self.probed.borrow_mut().push(executable.to_string());
            if self.failing.iter().any(|f| f == executable) {
                Ok(ProbeResult::Failed("Chrome process closed the pipe".into()))
            } else {
                Ok(ProbeResult::Ok)
            }
        }
    }

    fn temp_dir() -> tempfile::TempDir {
        tempfile::tempdir().expect("tempdir")
    }

    fn candidate(id: &str, path: &str, snap: bool) -> Candidate {
        Candidate {
            id: id.into(),
            path: path.into(),
            snap,
        }
    }

    #[test]
    fn linux_candidates_snap_wrappers_come_last_and_symlinks_are_probed_once() {
        let host = linux_host(
            &[
                ("/usr/bin/google-chrome-stable", "ELF"),
                ("/opt/google/chrome/chrome", "ELF"),
            ],
            &[],
            &[("/usr/bin/google-chrome-stable", "/opt/google/chrome/chrome")],
        );
        assert_eq!(
            browser_candidates(&host),
            vec![
                candidate("chrome", "/usr/bin/google-chrome-stable", false),
                candidate("brave", "/usr/bin/brave-browser", false),
                candidate("chromium", "/usr/bin/chromium-browser", true),
                candidate("chromium", "/snap/bin/chromium", true),
            ]
        );
    }

    #[test]
    fn snap_apps_are_links_to_the_one_launcher_and_never_merged() {
        let host = linux_host(
            &[("/snap/bin/brave", "ELF")],
            &[],
            &[("/snap/bin/brave", "/usr/bin/snap")],
        );
        let got: Vec<(String, bool)> = browser_candidates(&host)
            .into_iter()
            .map(|c| (c.path, c.snap))
            .collect();
        assert_eq!(
            got,
            vec![
                ("/usr/bin/brave-browser".into(), false),
                ("/usr/bin/chromium-browser".into(), true),
                ("/snap/bin/chromium".into(), true),
                ("/snap/bin/brave".into(), true),
            ]
        );
    }

    fn plain_host(platform: &str, files: &[&str], env: &[(&str, &str)]) -> TestHost {
        let mut file_map = HashMap::new();
        for f in files {
            file_map.insert((*f).to_string(), String::new());
        }
        TestHost {
            platform: platform.into(),
            env: map(env),
            files: file_map,
            links: HashMap::new(),
            dirs: HashMap::new(),
            which: HashMap::new(),
        }
    }

    #[test]
    fn macos_and_windows_candidates_use_standard_locations_in_browser_order() {
        let mac = plain_host(
            "darwin",
            &[
                "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
                "/Users/a/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            ],
            &[("HOME", "/Users/a")],
        );
        let ids: Vec<String> = browser_candidates(&mac).into_iter().map(|c| c.id).collect();
        assert_eq!(ids, vec!["chrome", "brave"]);
        let win = plain_host(
            "win32",
            &[
                "C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe",
                "C:\\Users\\a\\AppData\\Local\\Google\\Chrome\\Application\\chrome.exe",
            ],
            &[
                ("PROGRAMFILES", "C:\\Program Files"),
                ("ProgramFiles(x86)", "C:\\Program Files (x86)"),
                ("LOCALAPPDATA", "C:\\Users\\a\\AppData\\Local"),
            ],
        );
        let found: Vec<(String, bool)> = browser_candidates(&win)
            .into_iter()
            .map(|c| (c.id, c.snap))
            .collect();
        assert_eq!(
            found,
            vec![("chrome".into(), false), ("edge".into(), false)]
        );
    }

    #[test]
    fn cascade_skips_browser_that_cannot_start_caches_winner_and_redetects() {
        let tmp = temp_dir();
        let settings = tmp.path().to_string_lossy().into_owned();
        let probe = RecordingProbe::new(&["/usr/bin/brave-browser"]);
        let host = linux_host(&[], &[], &[]);
        let got =
            resolve_browser_executable(&settings, &settings, &host, &probe).expect("resolves");
        assert_eq!(
            got,
            Resolution {
                path: Some("/usr/bin/chromium-browser".into()),
                source: BrowserSource::Probed,
                choice: None,
            }
        );
        assert_eq!(
            probe.probed(),
            vec!["/usr/bin/brave-browser", "/usr/bin/chromium-browser"]
        );
        // Cached: the next worker start launches nothing extra.
        let got = resolve_browser_executable(&settings, &settings, &host, &probe).expect("cached");
        assert_eq!(
            got,
            Resolution {
                path: Some("/usr/bin/chromium-browser".into()),
                source: BrowserSource::Detected,
                choice: None,
            }
        );
        assert_eq!(probe.probed().len(), 2);
        forget_detected(&settings).expect("forget");
        resolve_browser_executable(&settings, &settings, &host, &probe).expect("redetect");
        assert_eq!(probe.probed().len(), 4);
    }

    #[test]
    fn issue_810_host_snap_chromium_fails_so_brave_is_chosen() {
        let tmp = temp_dir();
        let settings = tmp.path().to_string_lossy().into_owned();
        let probe = RecordingProbe::new(&["/usr/bin/chromium-browser", "/snap/bin/chromium"]);
        let got =
            resolve_browser_executable(&settings, &settings, &linux_host(&[], &[], &[]), &probe)
                .expect("resolves");
        assert_eq!(got.path.as_deref(), Some("/usr/bin/brave-browser"));
    }

    #[test]
    fn cached_executable_that_was_uninstalled_is_detected_again() {
        let tmp = temp_dir();
        let settings = tmp.path().to_string_lossy().into_owned();
        std::fs::write(
            tmp.path().join("detected.json"),
            r#"{"path":"/gone/chrome","checkedAt":"x"}"#,
        )
        .unwrap();
        let probe = RecordingProbe::new(&[]);
        let got =
            resolve_browser_executable(&settings, &settings, &linux_host(&[], &[], &[]), &probe)
                .expect("resolves");
        assert_eq!(
            got,
            Resolution {
                path: Some("/usr/bin/brave-browser".into()),
                source: BrowserSource::Probed,
                choice: None,
            }
        );
    }

    #[test]
    fn bun_chrome_path_used_as_is_and_persona_choice_beats_it() {
        let tmp = temp_dir();
        let settings = tmp.path().to_string_lossy().into_owned();
        let probe = RecordingProbe::new(&[]);
        let host = linux_host(&[], &[("BUN_CHROME_PATH", "/custom/chrome")], &[]);
        let got = resolve_browser_executable(&settings, &settings, &host, &probe).expect("env");
        assert_eq!(
            got,
            Resolution {
                path: Some("/custom/chrome".into()),
                source: BrowserSource::Env,
                choice: None,
            }
        );
        assert!(probe.probed().is_empty());
        choose_browser(&settings, "brave", &host, &probe).expect("choose");
        let got = resolve_browser_executable(&settings, &settings, &host, &probe).expect("pref");
        assert_eq!(
            got,
            Resolution {
                path: Some("/usr/bin/brave-browser".into()),
                source: BrowserSource::Preference,
                choice: Some("brave".into()),
            }
        );
    }

    fn empty_host() -> TestHost {
        TestHost {
            platform: "linux".into(),
            env: HashMap::new(),
            files: HashMap::new(),
            links: HashMap::new(),
            dirs: HashMap::new(),
            which: HashMap::new(),
        }
    }

    #[test]
    fn no_known_install_falls_back_to_bun_and_total_failure_errors() {
        let tmp = temp_dir();
        let settings = tmp.path().to_string_lossy().into_owned();
        let probe = RecordingProbe::new(&[]);
        let got = resolve_browser_executable(&settings, &settings, &empty_host(), &probe)
            .expect("bun fallback");
        assert_eq!(
            got,
            Resolution {
                path: None,
                source: BrowserSource::Bun,
                choice: None,
            }
        );
        let all = [
            "/usr/bin/brave-browser",
            "/usr/bin/chromium-browser",
            "/snap/bin/chromium",
        ];
        let failure = resolve_browser_executable(
            &settings,
            &settings,
            &linux_host(&[], &[], &[]),
            &RecordingProbe::new(&all),
        )
        .unwrap_err();
        assert!(
            failure.contains("No installed browser could start"),
            "{failure}"
        );
        let failure = resolve_browser_executable(
            &settings,
            &settings,
            &linux_host(&[], &[], &[]),
            &RecordingProbe::new(&all),
        )
        .unwrap_err();
        assert!(
            failure.contains("/usr/bin/chromium-browser (Snap): Chrome process closed the pipe"),
            "{failure}"
        );
        assert!(std::fs::read(tmp.path().join("detected.json")).is_err());
    }

    #[test]
    fn choose_launch_tests_before_saving_refuses_missing_or_broken_and_auto_clears() {
        let tmp = temp_dir();
        let settings = tmp.path().to_string_lossy().into_owned();
        let host = linux_host(&[("/opt/custom/chrome", "ELF")], &[], &[]);
        let err = choose_browser(&settings, "edge", &host, &RecordingProbe::new(&[])).unwrap_err();
        assert!(err.contains("not installed"), "{err}");
        let err = choose_browser(
            &settings,
            "brave",
            &host,
            &RecordingProbe::new(&["/usr/bin/brave-browser"]),
        )
        .unwrap_err();
        assert!(err.contains("Not saved"), "{err}");
        assert!(std::fs::read(tmp.path().join("preference.json")).is_err());
        let err = choose_browser(
            &settings,
            "relative/chrome",
            &host,
            &RecordingProbe::new(&[]),
        )
        .unwrap_err();
        assert!(err.contains("absolute path"), "{err}");
        let err = choose_browser(&settings, "/nope/chrome", &host, &RecordingProbe::new(&[]))
            .unwrap_err();
        assert!(err.contains("No executable"), "{err}");
        // An id tries each install of that browser in order (non-Snap first).
        let chosen = choose_browser(
            &settings,
            "Chromium",
            &host,
            &RecordingProbe::new(&["/usr/bin/chromium-browser"]),
        )
        .expect("chromium");
        assert_eq!(
            chosen,
            ChosenBrowser {
                browser: "chromium".into(),
                path: Some("/snap/bin/chromium".into()),
            }
        );
        let chosen = choose_browser(
            &settings,
            "/opt/custom/chrome",
            &host,
            &RecordingProbe::new(&[]),
        )
        .expect("custom");
        assert_eq!(
            chosen,
            ChosenBrowser {
                browser: "/opt/custom/chrome".into(),
                path: Some("/opt/custom/chrome".into()),
            }
        );
        let status = browser_status(&settings, &host);
        assert_eq!(status["using"]["source"], "preference");
        assert_eq!(status["using"]["browser"], "/opt/custom/chrome");
        let chosen =
            choose_browser(&settings, "auto", &host, &RecordingProbe::new(&[])).expect("auto");
        assert_eq!(
            chosen,
            ChosenBrowser {
                browser: "auto".into(),
                path: None,
            }
        );
        let status = browser_status(&settings, &host);
        assert_eq!(status["using"]["source"], "auto");
    }

    #[test]
    fn chosen_browser_that_moved_is_found_again_never_silently_swapped() {
        let tmp = temp_dir();
        let settings = tmp.path().to_string_lossy().into_owned();
        std::fs::write(
            tmp.path().join("preference.json"),
            r#"{"browser":"brave","path":"/old/brave"}"#,
        )
        .unwrap();
        let probe = RecordingProbe::new(&[]);
        let got =
            resolve_browser_executable(&settings, &settings, &linux_host(&[], &[], &[]), &probe)
                .expect("re-found");
        assert_eq!(
            got,
            Resolution {
                path: Some("/usr/bin/brave-browser".into()),
                source: BrowserSource::Preference,
                choice: Some("brave".into()),
            }
        );
        let saved: Value = serde_json::from_str(
            &std::fs::read_to_string(tmp.path().join("preference.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(saved["path"], "/usr/bin/brave-browser");
        std::fs::write(
            tmp.path().join("preference.json"),
            r#"{"browser":"edge","path":"/old/edge"}"#,
        )
        .unwrap();
        let err =
            resolve_browser_executable(&settings, &settings, &linux_host(&[], &[], &[]), &probe)
                .unwrap_err();
        assert!(
            err.contains("The chosen browser 'edge' cannot start"),
            "{err}"
        );
        std::fs::write(
            tmp.path().join("preference.json"),
            r#"{"browser":"/old/custom","path":"/old/custom"}"#,
        )
        .unwrap();
        let err =
            resolve_browser_executable(&settings, &settings, &linux_host(&[], &[], &[]), &probe)
                .unwrap_err();
        assert!(err.contains("no longer exists"), "{err}");
    }

    fn cache_host(
        platform: &str,
        env: &[(&str, &str)],
        root: &str,
        files: &[&str],
        revisions: &[&str],
    ) -> TestHost {
        let mut file_map = HashMap::new();
        for f in files {
            file_map.insert((*f).to_string(), String::new());
        }
        let mut dirs = HashMap::new();
        dirs.insert(
            root.to_string(),
            revisions.iter().map(|r| r.to_string()).collect(),
        );
        TestHost {
            platform: platform.into(),
            env: map(env),
            files: file_map,
            links: HashMap::new(),
            dirs,
            which: HashMap::new(),
        }
    }

    type CacheCase<'a> = (&'a str, Vec<(&'a str, &'a str)>, &'a str, Vec<&'a str>);

    #[test]
    fn playwright_caches_cover_all_platforms_old_and_new_layouts() {
        let cases: Vec<CacheCase> = vec![
            (
                "linux",
                vec![("HOME", "/home/a")],
                "/home/a/.cache/ms-playwright",
                vec![
                    "chrome-linux64/chrome",
                    "chrome-linux-arm64/chrome",
                    "chrome-linux/chrome",
                ],
            ),
            (
                "darwin",
                vec![("HOME", "/Users/a")],
                "/Users/a/Library/Caches/ms-playwright",
                vec![
                    "chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
                    "chrome-mac-x64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
                    "chrome-mac/Chromium.app/Contents/MacOS/Chromium",
                ],
            ),
            (
                "win32",
                vec![("LOCALAPPDATA", "C:\\Users\\a\\AppData\\Local")],
                "C:\\Users\\a\\AppData\\Local\\ms-playwright",
                vec!["chrome-win64\\chrome.exe", "chrome-win\\chrome.exe"],
            ),
        ];
        for (platform, env, root, layouts) in cases {
            let sep = if platform == "win32" { "\\" } else { "/" };
            let mut files = Vec::new();
            for v in ["chromium-100", "chromium-9"] {
                for layout in &layouts {
                    files.push(format!("{root}{sep}{v}{sep}{layout}"));
                }
            }
            let file_refs: Vec<&str> = files.iter().map(|f| f.as_str()).collect();
            let host = cache_host(
                platform,
                &env,
                root,
                &file_refs,
                &["chromium-9", "chromium-100"],
            );
            let got: Vec<String> = browser_candidates(&host)
                .into_iter()
                .map(|c| c.path)
                .collect();
            assert_eq!(got, files);
            assert!(browser_candidates(&host)
                .iter()
                .all(|c| c.id == "chromium" && !c.snap));
        }
    }

    #[test]
    fn cache_roots_honor_xdg_and_absolute_overrides_without_cwd_or_headless() {
        let file = "/custom/cache/chromium-100/chrome-linux64/chrome".to_string();
        let host = cache_host(
            "linux",
            &[
                ("HOME", "/home/a"),
                ("PLAYWRIGHT_BROWSERS_PATH", "/custom/cache"),
            ],
            "/custom/cache",
            &[file.as_str()],
            &[
                "chromium-100",
                "chromium_headless_shell-101",
                "firefox-102",
                "chromium-100/../../escape",
                "chromium-100-extra",
            ],
        );
        let got: Vec<String> = browser_candidates(&host)
            .into_iter()
            .map(|c| c.path)
            .collect();
        assert_eq!(got, vec![file]);
        for value in ["0", "relative-cache"] {
            let mut h = cache_host(
                "linux",
                &[("HOME", "/home/a"), ("PLAYWRIGHT_BROWSERS_PATH", value)],
                "/custom/cache",
                &[],
                &["chromium-100"],
            );
            h.platform = "linux".into();
            assert!(browser_candidates(&h).is_empty());
        }
        let xdg = "/xdg/ms-playwright/chromium-100/chrome-linux/chrome".to_string();
        let host = cache_host(
            "linux",
            &[("HOME", "/home/a"), ("XDG_CACHE_HOME", "/xdg")],
            "/xdg/ms-playwright",
            &[xdg.as_str()],
            &["chromium-100"],
        );
        let got: Vec<String> = browser_candidates(&host)
            .into_iter()
            .map(|c| c.path)
            .collect();
        assert_eq!(got, vec![xdg]);
        let relative_xdg =
            "/home/a/.cache/ms-playwright/chromium-100/chrome-linux/chrome".to_string();
        let host = cache_host(
            "linux",
            &[("HOME", "/home/a"), ("XDG_CACHE_HOME", "relative")],
            "/home/a/.cache/ms-playwright",
            &[relative_xdg.as_str()],
            &["chromium-100"],
        );
        assert_eq!(browser_candidates(&host).len(), 1);
    }

    #[test]
    fn empty_playwright_browsers_path_falls_through_to_home_cache() {
        let cached = "/home/a/.cache/ms-playwright/chromium-100/chrome-linux/chrome".to_string();
        let host = cache_host(
            "linux",
            &[("HOME", "/home/a"), ("PLAYWRIGHT_BROWSERS_PATH", "")],
            "/home/a/.cache/ms-playwright",
            &[cached.as_str()],
            &["chromium-100"],
        );
        let got: Vec<String> = browser_candidates(&host)
            .into_iter()
            .map(|c| c.path)
            .collect();
        assert_eq!(got, vec![cached]);
    }

    #[test]
    fn preference_and_probe_reason_use_js_trim() {
        // U+FEFF is JS whitespace; U+0085 is Rust-only whitespace.
        assert_eq!(crate::js::trim("\u{FEFF}chrome"), "chrome");
        assert_eq!(crate::js::trim("\u{85}chrome"), "\u{85}chrome");
    }

    #[test]
    fn cache_follows_native_browsers_precedes_snaps_and_dedups_aliases() {
        let cached = "/cache/chromium-100/chrome-linux64/chrome";
        let mut host = linux_host(
            &[(cached, "ELF")],
            &[("PLAYWRIGHT_BROWSERS_PATH", "/cache")],
            &[],
        );
        host.dirs
            .insert("/cache".into(), vec!["chromium-100".into()]);
        let got: Vec<String> = browser_candidates(&host)
            .into_iter()
            .map(|c| c.path)
            .collect();
        assert_eq!(
            got,
            vec![
                "/usr/bin/brave-browser",
                cached,
                "/usr/bin/chromium-browser",
                "/snap/bin/chromium"
            ]
        );
        host.links
            .insert(cached.into(), "/opt/brave.com/brave/brave-browser".into());
        host.links.insert(
            "/usr/bin/brave-browser".into(),
            "/opt/brave.com/brave/brave-browser".into(),
        );
        assert!(browser_candidates(&host).iter().all(|c| c.path != cached));
    }

    #[test]
    fn broken_newest_cache_falls_through_caches_winner_and_overrides_win() {
        let tmp = temp_dir();
        let settings = tmp.path().to_string_lossy().into_owned();
        let newest = "/cache/chromium-100/chrome-linux64/chrome".to_string();
        let older = "/cache/chromium-9/chrome-linux/chrome".to_string();
        let host = cache_host(
            "linux",
            &[("PLAYWRIGHT_BROWSERS_PATH", "/cache")],
            "/cache",
            &[newest.as_str(), older.as_str()],
            &["chromium-9", "chromium-100"],
        );
        let probe = RecordingProbe::new(&[&newest]);
        let got =
            resolve_browser_executable(&settings, &settings, &host, &probe).expect("older works");
        assert_eq!(
            got,
            Resolution {
                path: Some(older.clone()),
                source: BrowserSource::Probed,
                choice: None,
            }
        );
        assert_eq!(probe.probed(), vec![newest.clone(), older.clone()]);
        let saved: Value = serde_json::from_str(
            &std::fs::read_to_string(tmp.path().join("detected.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(saved["path"], older);
        let got = resolve_browser_executable(&settings, &settings, &host, &probe).expect("cached");
        assert_eq!(got.source, BrowserSource::Detected);
        assert_eq!(probe.probed().len(), 2);
        forget_detected(&settings).expect("forget");
        let all = [newest.clone(), older.clone()];
        let failures = all.iter().map(|s| s.as_str()).collect::<Vec<_>>();
        let err = resolve_browser_executable(
            &settings,
            &settings,
            &host,
            &RecordingProbe::new(&failures),
        )
        .unwrap_err();
        assert!(err.contains("No installed browser could start"), "{err}");
        assert!(std::fs::read(tmp.path().join("detected.json")).is_err());
        let env_host = cache_host(
            "linux",
            &[
                ("PLAYWRIGHT_BROWSERS_PATH", "/cache"),
                ("BUN_CHROME_PATH", "/operator/chrome"),
            ],
            "/cache",
            &[newest.as_str(), older.as_str()],
            &["chromium-9", "chromium-100"],
        );
        let got = resolve_browser_executable(
            &settings,
            &settings,
            &env_host,
            &RecordingProbe::new(&failures),
        )
        .expect("env wins");
        assert_eq!(
            got,
            Resolution {
                path: Some("/operator/chrome".into()),
                source: BrowserSource::Env,
                choice: None,
            }
        );
        choose_browser(
            &settings,
            "chromium",
            &env_host,
            &RecordingProbe::new(&[&newest]),
        )
        .expect("choose");
        let got = resolve_browser_executable(
            &settings,
            &settings,
            &env_host,
            &RecordingProbe::new(&[&newest]),
        )
        .expect("preference wins");
        assert_eq!(
            got,
            Resolution {
                path: Some("/cache/chromium-9/chrome-linux/chrome".into()),
                source: BrowserSource::Preference,
                choice: Some("chromium".into()),
            }
        );
    }

    #[test]
    fn cache_only_linux_failures_explain_sandbox_setup_only_then() {
        let tmp = temp_dir();
        let settings = tmp.path().to_string_lossy().into_owned();
        let cached = "/cache/chromium-100/chrome-linux64/chrome".to_string();
        let host = cache_host(
            "linux",
            &[("PLAYWRIGHT_BROWSERS_PATH", "/cache")],
            "/cache",
            &[cached.as_str()],
            &["chromium-100"],
        );
        struct FailProbe;
        impl ProbeFn for FailProbe {
            fn probe(&self, _j: &str, _r: &str) -> Result<ProbeResult, String> {
                Ok(ProbeResult::Failed("Chrome process closed the pipe".into()))
            }
        }
        let err = resolve_browser_executable(&settings, &settings, &host, &FailProbe).unwrap_err();
        assert!(
            err.contains("root:root and mode to 4755 (see docs/reference/browser.md)"),
            "{err}"
        );
        assert!(std::fs::read(tmp.path().join("detected.json")).is_err());
        let other = linux_host(&[], &[], &[]);
        let err = resolve_browser_executable(&settings, &settings, &other, &FailProbe).unwrap_err();
        assert!(err.contains("No installed browser could start"), "{err}");
        assert!(!err.contains("4755"));

        let mac = cache_host(
            "darwin",
            &[("PLAYWRIGHT_BROWSERS_PATH", "/cache")],
            "/cache",
            &["/cache/chromium-100/chrome-mac/Chromium.app/Contents/MacOS/Chromium"],
            &["chromium-100"],
        );
        let err = resolve_browser_executable(&settings, &settings, &mac, &FailProbe).unwrap_err();
        assert!(err.contains("No installed browser could start"), "{err}");
        assert!(!err.contains("4755"));
    }

    #[test]
    fn chrome_argv_and_child_env_match_the_whitelist() {
        assert_eq!(chrome_argv("darwin"), vec!["--use-mock-keychain"]);
        assert!(chrome_argv("linux").is_empty());
        let env = map(&[
            ("PATH", "/usr/bin"),
            ("HOME", "/home/a"),
            ("SECRET_KEY", "do-not-leak"),
            ("Path", "/win"),
        ]);
        let got = browser_child_env(&env);
        assert_eq!(
            got,
            vec![
                ("PATH".to_string(), "/usr/bin".to_string()),
                ("Path".to_string(), "/win".to_string()),
                ("HOME".to_string(), "/home/a".to_string()),
            ]
        );
        assert_eq!(BROWSER_PROBE_SUBCOMMAND, "__browser_probe");
    }

    #[test]
    fn iso_now_has_the_utc_iso_shape() {
        let now = iso_now();
        assert_eq!(now.len(), 24);
        assert!(now.ends_with('Z'));
        assert_eq!(&now[4..5], "-");
        assert_eq!(&now[10..11], "T");
    }
}

//! `phantombot acp install vscode` backend — install the first-party VS Code
//! extension from the .vsix embedded in the binary
//! (src/connectors/acp/installVscode.ts, R6 of #861).
//!
//! Unlike Zed (a settings.json merge), VS Code has no native ACP and no
//! settings-only agent registration: installing phantombot as a VS Code agent
//! means shipping OUR built extension as a .vsix embedded in the binary,
//! stamping it to disk, and running `code --install-extension <vsix>` — but
//! only when it is missing or older than the bundled version.
//!
//! The flow is pure over the injected [`VscodeDeps`] seam so platform/path/
//! version/idempotency logic runs without a real `code` CLI.
//!
//! HARD RULES (mirroring the TS):
//!   - Detection-gated: never attempt install unless the `code` CLI resolves.
//!   - Idempotent + version-aware: compare `code --list-extensions
//!     --show-versions` to the bundled version; only install when missing or
//!     strictly older, unless `force` (orphan-heal) is set.
//!   - Error-isolated: the top-level entry points never throw.

use std::cmp::Ordering;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use base64::Engine as _;

use crate::acp_vscode_asset::{
    VSCODE_EXTENSION_ID, VSCODE_EXTENSION_VERSION, VSCODE_VSIX_BASE64, VSCODE_VSIX_FILENAME,
};

/// Result of running the `code` CLI: exit code + captured stdout/stderr.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RunResult {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Injected impure seams; production uses [`DefaultVscodeDeps`].
pub trait VscodeDeps {
    /// Target platform string: `linux`, `darwin`, `win32`, …
    fn platform(&self) -> String;
    /// Environment variable lookup (the `env` map in tests).
    fn env(&self, key: &str) -> Option<String>;
    fn homedir(&self) -> String;
    fn tmpdir(&self) -> String;
    /// Existence probe for resolving the `code` CLI on PATH / install dirs.
    fn exists(&self, path: &str) -> bool;
    /// Write the decoded .vsix bytes to disk (recursive mkdir of parent).
    fn write_file(&self, path: &str, bytes: &[u8]) -> Result<(), String>;
    /// Best-effort cleanup of the staged .vsix (never throws).
    fn cleanup(&self, path: &str);
    /// Run `code <args>` and capture output. `Ok(None)` if spawn fails.
    fn run_code(&self, cmd: &str, args: &[&str]) -> Result<Option<RunResult>, String>;
}

/// Outcome of an install/update attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VscodeInstallAction {
    /// `code` CLI not found — VS Code not installed / not on PATH.
    NotDetected,
    /// Installed extension is already >= bundled version. No install run.
    Current,
    /// Extension was missing; we installed it.
    Installed,
    /// An older version was installed; we upgraded it.
    Updated,
    /// Version >= bundled was registered, but a forced install re-laid the
    /// .vsix anyway (self-heals an orphaned/ghosted install).
    Reinstalled,
    /// `code --install-extension` failed (surfaced, not thrown).
    Error,
}

impl VscodeInstallAction {
    pub fn as_str(self) -> &'static str {
        match self {
            VscodeInstallAction::NotDetected => "not-detected",
            VscodeInstallAction::Current => "current",
            VscodeInstallAction::Installed => "installed",
            VscodeInstallAction::Updated => "updated",
            VscodeInstallAction::Reinstalled => "reinstalled",
            VscodeInstallAction::Error => "error",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VscodeInstallResult {
    /// 0 success/no-op, 1 a real failure.
    pub code: i32,
    pub action: VscodeInstallAction,
    /// The bundled extension version we install.
    pub bundled_version: String,
    /// The version found installed before we ran, if any.
    pub installed_version: Option<String>,
    /// The resolved `code` CLI command, if found.
    pub code_command: Option<String>,
    /// Human-readable detail (the doctor/log line).
    pub message: String,
}

/// Join path segments using the TARGET platform's rules (not the host's).
fn join_for(platform: &str, segments: &[&str]) -> String {
    if platform == "win32" {
        let mut out = String::new();
        for seg in segments {
            if seg.is_empty() {
                continue;
            }
            if out.is_empty() {
                out.push_str(seg);
            } else {
                if !out.ends_with('\\') && !out.ends_with('/') {
                    out.push('\\');
                }
                out.push_str(seg.trim_start_matches(['\\', '/']));
            }
        }
        return out;
    }
    let joined = segments
        .iter()
        .filter(|s| !s.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join("/");
    let mut out = String::with_capacity(joined.len());
    let mut prev_slash = false;
    for c in joined.chars() {
        if c == '/' {
            if !prev_slash {
                out.push('/');
            }
            prev_slash = true;
        } else {
            out.push(c);
            prev_slash = false;
        }
    }
    while out.len() > 1 && out.ends_with('/') {
        out.pop();
    }
    if out.is_empty() {
        ".".to_string()
    } else {
        out
    }
}

/// The `code` CLI executable name for the platform.
pub fn code_cli_name(platform: &str) -> &'static str {
    if platform == "win32" {
        "code.cmd"
    } else {
        "code"
    }
}

/// Parse `a.b.c` into numeric parts. Non-numeric / pre-release suffixes are
/// truncated at the first non-digit run so `1.2.3-pre` ≈ `1.2.3`. Missing parts
/// default to 0 so `1.2` compares as `1.2.0`.
fn parse_version(v: &str) -> [u64; 3] {
    let mut out = [0u64; 3];
    for (i, part) in v.trim().split('.').take(3).enumerate() {
        let t = part.trim();
        let digits: String = t.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() {
            out[i] = digits.parse::<u64>().unwrap_or(u64::MAX);
        }
    }
    out
}

/// Compare two semver-ish versions. Tolerant of garbage (unparseable segments
/// count as 0), so a weird installed version never fails.
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    let pa = parse_version(a);
    let pb = parse_version(b);
    for i in 0..3 {
        match pa[i].cmp(&pb[i]) {
            Ordering::Equal => continue,
            ord => return ord,
        }
    }
    Ordering::Equal
}

/// Find the installed version of `extension_id` in the output of
/// `code --list-extensions --show-versions` (`publisher.name@1.2.3`, one per
/// line). Case-insensitive on the id (VS Code lower-cases ids).
pub fn find_installed_version(list_output: &str, extension_id: &str) -> Option<String> {
    let want = extension_id.to_lowercase();
    for raw_line in list_output.split('\n') {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let Some(at) = line.rfind('@') else {
            continue;
        };
        if at == 0 {
            continue;
        }
        let id = line[..at].to_lowercase();
        let ver = line[at + 1..].trim();
        if id == want && !ver.is_empty() {
            return Some(ver.to_string());
        }
    }
    None
}

/// Candidate absolute locations for the `code` CLI, per platform — fallback
/// when bare `code` isn't on PATH.
fn code_install_candidates(deps: &dyn VscodeDeps) -> Vec<String> {
    let platform = deps.platform();
    let platform = platform.as_str();
    if platform == "win32" {
        let mut out = Vec::new();
        if let Some(local) = deps.env("LOCALAPPDATA") {
            if !local.is_empty() {
                out.push(join_for(
                    platform,
                    &[&local, "Programs", "Microsoft VS Code", "bin", "code.cmd"],
                ));
            }
        }
        out.push(join_for(
            platform,
            &["C:\\Program Files", "Microsoft VS Code", "bin", "code.cmd"],
        ));
        out.push(join_for(
            platform,
            &[
                "C:\\Program Files (x86)",
                "Microsoft VS Code",
                "bin",
                "code.cmd",
            ],
        ));
        return out;
    }
    if platform == "darwin" {
        let home = deps.homedir();
        return vec![
            "/Applications/Visual Studio Code.app/Contents/Resources/app/bin/code".to_string(),
            join_for(
                platform,
                &[
                    &home,
                    "Applications",
                    "Visual Studio Code.app",
                    "Contents",
                    "Resources",
                    "app",
                    "bin",
                    "code",
                ],
            ),
        ];
    }
    let home = deps.homedir();
    vec![
        "/usr/bin/code".to_string(),
        "/usr/local/bin/code".to_string(),
        "/snap/bin/code".to_string(),
        join_for(platform, &[&home, ".local", "bin", "code"]),
    ]
}

/// Resolve a runnable `code` command, or `None` if VS Code's CLI isn't present.
/// Tries the bare CLI name first (PATH), then well-known absolute install paths.
pub fn resolve_code_cli(deps: &dyn VscodeDeps) -> Result<Option<String>, String> {
    let bare = code_cli_name(&deps.platform()).to_string();
    if let Some(probe) = deps.run_code(&bare, &["--version"])? {
        if probe.code == 0 {
            return Ok(Some(bare));
        }
    }
    for cand in code_install_candidates(deps) {
        if !deps.exists(&cand) {
            continue;
        }
        if let Some(r) = deps.run_code(&cand, &["--version"])? {
            if r.code == 0 {
                return Ok(Some(cand));
            }
        }
    }
    Ok(None)
}

#[derive(Default)]
pub struct InstallVscodeOptions<'a> {
    pub deps: Option<&'a dyn VscodeDeps>,
    /// Override the bundled version (tests). Default: the embedded constant.
    pub bundled_version: Option<&'a str>,
    /// Override the extension id (tests). Default: the embedded constant.
    pub extension_id: Option<&'a str>,
    /// Bypass the version gate and re-lay the bundled .vsix even when the
    /// reported installed version is already >= bundled.
    pub force: bool,
}

/// Read-only status check: resolve the `code` CLI and compare the installed
/// extension version to the bundled one WITHOUT installing anything. NEVER
/// writes, NEVER throws.
pub fn check_vscode(options: InstallVscodeOptions<'_>) -> VscodeInstallResult {
    let default = DefaultVscodeDeps;
    let deps = options.deps.unwrap_or(&default);
    let bundled_version = options.bundled_version.unwrap_or(VSCODE_EXTENSION_VERSION);
    let extension_id = options.extension_id.unwrap_or(VSCODE_EXTENSION_ID);
    match check_vscode_inner(deps, bundled_version, extension_id) {
        Ok(r) => r,
        Err(e) => VscodeInstallResult {
            code: 1,
            action: VscodeInstallAction::Error,
            bundled_version: bundled_version.to_string(),
            installed_version: None,
            code_command: None,
            message: format!("VS Code extension check failed: {e}"),
        },
    }
}

fn check_vscode_inner(
    deps: &dyn VscodeDeps,
    bundled_version: &str,
    extension_id: &str,
) -> Result<VscodeInstallResult, String> {
    let code_command = match resolve_code_cli(deps)? {
        Some(c) => c,
        None => {
            return Ok(VscodeInstallResult {
                code: 0,
                action: VscodeInstallAction::NotDetected,
                bundled_version: bundled_version.to_string(),
                installed_version: None,
                code_command: None,
                message: "VS Code CLI not found — nothing to check.".to_string(),
            })
        }
    };
    let list = deps.run_code(&code_command, &["--list-extensions", "--show-versions"])?;
    let installed_version = list
        .as_ref()
        .and_then(|r| find_installed_version(&r.stdout, extension_id));
    if let Some(v) = &installed_version {
        if compare_versions(v, bundled_version) != Ordering::Less {
            return Ok(VscodeInstallResult {
                code: 0,
                action: VscodeInstallAction::Current,
                bundled_version: bundled_version.to_string(),
                installed_version: installed_version.clone(),
                code_command: Some(code_command),
                message: format!("VS Code extension {extension_id}@{v} current."),
            });
        }
    }
    let action = if installed_version.is_none() {
        VscodeInstallAction::Installed
    } else {
        VscodeInstallAction::Updated
    };
    let message = match &installed_version {
        None => {
            format!("VS Code extension {extension_id} not installed (bundled {bundled_version}).")
        }
        Some(v) => {
            format!("VS Code extension {extension_id} {v} older than bundled {bundled_version}.")
        }
    };
    Ok(VscodeInstallResult {
        code: 0,
        action,
        bundled_version: bundled_version.to_string(),
        installed_version,
        code_command: Some(code_command),
        message,
    })
}

/// Idempotently install/upgrade the bundled phantombot VS Code extension via
/// the `code` CLI. Pure orchestration over the injected deps; NEVER throws.
pub fn install_vscode(options: InstallVscodeOptions<'_>) -> VscodeInstallResult {
    let default = DefaultVscodeDeps;
    let deps = options.deps.unwrap_or(&default);
    let bundled_version = options.bundled_version.unwrap_or(VSCODE_EXTENSION_VERSION);
    let extension_id = options.extension_id.unwrap_or(VSCODE_EXTENSION_ID);
    let force = options.force;
    match install_vscode_inner(deps, bundled_version, extension_id, force) {
        Ok(r) => r,
        Err(e) => VscodeInstallResult {
            code: 1,
            action: VscodeInstallAction::Error,
            bundled_version: bundled_version.to_string(),
            installed_version: None,
            code_command: None,
            message: format!("VS Code extension install failed: {e}"),
        },
    }
}

fn install_vscode_inner(
    deps: &dyn VscodeDeps,
    bundled_version: &str,
    extension_id: &str,
    force: bool,
) -> Result<VscodeInstallResult, String> {
    // Detection gate: no usable `code` CLI ⇒ do nothing, say so clearly.
    let code_command = match resolve_code_cli(deps)? {
        Some(c) => c,
        None => {
            return Ok(VscodeInstallResult {
                code: 0,
                action: VscodeInstallAction::NotDetected,
                bundled_version: bundled_version.to_string(),
                installed_version: None,
                code_command: None,
                message:
                    "VS Code CLI not found (`code` not on PATH or in a known install location) — skipping VS Code extension install. Install VS Code and run \"Shell Command: Install 'code' command in PATH\" to enable it.".to_string(),
            })
        }
    };

    // Idempotency / version gate.
    let list = deps.run_code(&code_command, &["--list-extensions", "--show-versions"])?;
    let installed_version = list
        .as_ref()
        .and_then(|r| find_installed_version(&r.stdout, extension_id));
    let already_current = installed_version
        .as_deref()
        .map(|v| compare_versions(v, bundled_version) != Ordering::Less)
        .unwrap_or(false);

    // The version gate only short-circuits when NOT forcing; `--list-extensions`
    // reads VS Code's registry, not disk, so a "current" report can be a lie.
    if already_current && !force {
        let reported = installed_version.clone().unwrap_or_default();
        return Ok(VscodeInstallResult {
            code: 0,
            action: VscodeInstallAction::Current,
            bundled_version: bundled_version.to_string(),
            installed_version,
            code_command: Some(code_command),
            message: format!(
                "VS Code extension {extension_id}@{reported} already current (bundled {bundled_version})."
            ),
        });
    }

    // Stage the bundled .vsix to a temp file, then install it.
    let platform = deps.platform();
    let tmpdir = deps.tmpdir();
    let vsix_name = format!("phantombot-{VSCODE_VSIX_FILENAME}");
    let vsix_path = join_for(&platform, &[&tmpdir, &vsix_name]);
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(VSCODE_VSIX_BASE64.trim())
        .map_err(|e| format!("invalid embedded vsix: {e}"))?;
    deps.write_file(&vsix_path, &bytes)?;

    let install_result = deps.run_code(
        &code_command,
        &["--install-extension", &vsix_path, "--force"],
    );
    deps.cleanup(&vsix_path);
    let r = install_result?;
    if !matches!(&r, Some(res) if res.code == 0) {
        let detail = match &r {
            Some(res) => {
                let raw = if !res.stderr.is_empty() {
                    &res.stderr
                } else {
                    &res.stdout
                };
                format!(" (exit {}): {}", res.code, raw.trim())
            }
            None => " (could not spawn `code`)".to_string(),
        };
        return Ok(VscodeInstallResult {
            code: 1,
            action: VscodeInstallAction::Error,
            bundled_version: bundled_version.to_string(),
            installed_version,
            code_command: Some(code_command),
            message: format!(
                "`code --install-extension` failed for {extension_id}@{bundled_version}{detail}"
            ),
        });
    }

    let action = if already_current {
        VscodeInstallAction::Reinstalled
    } else if installed_version.is_some() {
        VscodeInstallAction::Updated
    } else {
        VscodeInstallAction::Installed
    };
    let message = match action {
        VscodeInstallAction::Reinstalled => format!(
            "Reinstalled VS Code extension {extension_id}@{bundled_version} (forced; was reported {}).",
            installed_version.as_deref().unwrap_or("")
        ),
        VscodeInstallAction::Updated => format!(
            "Upgraded VS Code extension {extension_id} {} → {bundled_version}.",
            installed_version.as_deref().unwrap_or("")
        ),
        _ => format!("Installed VS Code extension {extension_id}@{bundled_version}."),
    };
    Ok(VscodeInstallResult {
        code: 0,
        action,
        bundled_version: bundled_version.to_string(),
        installed_version,
        code_command: Some(code_command),
        message,
    })
}

/// The `code` CLI timeout (60s), matching `spawnSync(..., { timeout: 60_000 })`.
const RUN_TIMEOUT: Duration = Duration::from_secs(60);

/// Production deps: real child_process / fs / os.
pub struct DefaultVscodeDeps;

impl VscodeDeps for DefaultVscodeDeps {
    fn platform(&self) -> String {
        match std::env::consts::OS {
            "macos" => "darwin".to_string(),
            "windows" => "win32".to_string(),
            other => other.to_string(),
        }
    }

    fn env(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }

    fn homedir(&self) -> String {
        crate::paths::home().to_string_lossy().into_owned()
    }

    fn tmpdir(&self) -> String {
        std::env::temp_dir().to_string_lossy().into_owned()
    }

    fn exists(&self, path: &str) -> bool {
        Path::new(path).exists()
    }

    fn write_file(&self, path: &str, bytes: &[u8]) -> Result<(), String> {
        let p = Path::new(path);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::write(p, bytes).map_err(|e| e.to_string())
    }

    fn cleanup(&self, path: &str) {
        let _ = std::fs::remove_file(path);
    }

    fn run_code(&self, cmd: &str, args: &[&str]) -> Result<Option<RunResult>, String> {
        run_code_blocking(cmd, args)
    }
}

/// Spawn `cmd args` with piped stdio and a 60s cap. `Ok(None)` when spawn fails
/// or the timeout expires (the TS `spawnSync` `res.error` path).
fn run_code_blocking(cmd: &str, args: &[&str]) -> Result<Option<RunResult>, String> {
    let mut command = Command::new(cmd);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(_) => return Ok(None),
    };
    let mut stdout_pipe = child.stdout.take().expect("piped stdout");
    let mut stderr_pipe = child.stderr.take().expect("piped stderr");
    let out_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = std::io::Read::read_to_end(&mut stdout_pipe, &mut buf);
        buf
    });
    let err_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = std::io::Read::read_to_end(&mut stderr_pipe, &mut buf);
        buf
    });
    let deadline = Instant::now() + RUN_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) => {}
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let stdout = out_thread.join().unwrap_or_default();
    let stderr = err_thread.join().unwrap_or_default();
    match status {
        None => Ok(None),
        Some(s) => Ok(Some(RunResult {
            code: s.code().unwrap_or(1),
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::{HashMap, HashSet};

    const ID: &str = "phantomyard.phantombot-vscode";

    fn ok(stdout: &str, stderr: &str) -> RunResult {
        RunResult {
            code: 0,
            stdout: stdout.to_string(),
            stderr: stderr.to_string(),
        }
    }

    fn fail(code: i32, stderr: &str) -> RunResult {
        RunResult {
            code,
            stdout: String::new(),
            stderr: stderr.to_string(),
        }
    }

    struct FakeState {
        platform: String,
        env: HashMap<String, String>,
        homedir: String,
        tmpdir: String,
        existing: HashSet<String>,
        writes: Vec<(String, Vec<u8>)>,
        cleaned: Vec<String>,
        runs: Vec<(String, Vec<String>)>,
        responses: HashMap<String, RunResult>,
        throw_run_code: bool,
    }

    struct FakeDeps {
        state: RefCell<FakeState>,
    }

    impl FakeDeps {
        fn new() -> Self {
            FakeDeps {
                state: RefCell::new(FakeState {
                    platform: "linux".to_string(),
                    env: HashMap::new(),
                    homedir: "/home/dev".to_string(),
                    tmpdir: "/tmp".to_string(),
                    existing: HashSet::new(),
                    writes: Vec::new(),
                    cleaned: Vec::new(),
                    runs: Vec::new(),
                    responses: HashMap::new(),
                    throw_run_code: false,
                }),
            }
        }

        fn platform(mut self, p: &str) -> Self {
            self.state.get_mut().platform = p.to_string();
            self
        }

        fn env(mut self, key: &str, value: &str) -> Self {
            self.state
                .get_mut()
                .env
                .insert(key.to_string(), value.to_string());
            self
        }

        fn home(mut self, h: &str) -> Self {
            self.state.get_mut().homedir = h.to_string();
            self
        }

        fn tmp(mut self, t: &str) -> Self {
            self.state.get_mut().tmpdir = t.to_string();
            self
        }

        fn existing(mut self, p: &str) -> Self {
            self.state.get_mut().existing.insert(p.to_string());
            self
        }

        fn response(mut self, cmd: &str, args: &[&str], r: RunResult) -> Self {
            self.state
                .get_mut()
                .responses
                .insert(format!("{cmd} {}", args.join(" ")), r);
            self
        }

        fn throw_run_code(mut self) -> Self {
            self.state.get_mut().throw_run_code = true;
            self
        }

        fn writes(&self) -> Vec<(String, Vec<u8>)> {
            self.state.borrow().writes.clone()
        }

        fn cleaned(&self) -> Vec<String> {
            self.state.borrow().cleaned.clone()
        }

        fn runs(&self) -> Vec<(String, Vec<String>)> {
            self.state.borrow().runs.clone()
        }
    }

    impl VscodeDeps for FakeDeps {
        fn platform(&self) -> String {
            self.state.borrow().platform.clone()
        }

        fn env(&self, key: &str) -> Option<String> {
            self.state.borrow().env.get(key).cloned()
        }

        fn homedir(&self) -> String {
            self.state.borrow().homedir.clone()
        }

        fn tmpdir(&self) -> String {
            self.state.borrow().tmpdir.clone()
        }

        fn exists(&self, path: &str) -> bool {
            self.state.borrow().existing.contains(path)
        }

        fn write_file(&self, path: &str, bytes: &[u8]) -> Result<(), String> {
            self.state
                .borrow_mut()
                .writes
                .push((path.to_string(), bytes.to_vec()));
            Ok(())
        }

        fn cleanup(&self, path: &str) {
            self.state.borrow_mut().cleaned.push(path.to_string());
        }

        fn run_code(&self, cmd: &str, args: &[&str]) -> Result<Option<RunResult>, String> {
            if self.state.borrow().throw_run_code {
                return Err("kaboom".to_string());
            }
            let mut st = self.state.borrow_mut();
            st.runs.push((
                cmd.to_string(),
                args.iter().map(|s| s.to_string()).collect(),
            ));
            let key = format!("{cmd} {}", args.join(" "));
            if let Some(r) = st.responses.get(&key) {
                return Ok(Some(r.clone()));
            }
            // Default: a successful --install-extension (the common happy path)
            // unless a test overrides it; everything else is a spawn-failure.
            if args.first() == Some(&"--install-extension") {
                return Ok(Some(ok("", "")));
            }
            Ok(None)
        }
    }

    fn opts<'a>(deps: &'a FakeDeps) -> InstallVscodeOptions<'a> {
        InstallVscodeOptions {
            deps: Some(deps),
            ..Default::default()
        }
    }

    fn staged_posix() -> String {
        format!("/tmp/phantombot-{VSCODE_VSIX_FILENAME}")
    }

    #[test]
    fn compare_versions_orders_major_minor_patch() {
        assert_eq!(compare_versions("1.0.0", "1.0.1"), std::cmp::Ordering::Less);
        assert_eq!(
            compare_versions("1.2.0", "1.1.9"),
            std::cmp::Ordering::Greater
        );
        assert_eq!(
            compare_versions("2.0.0", "1.9.9"),
            std::cmp::Ordering::Greater
        );
        assert_eq!(
            compare_versions("1.2.3", "1.2.3"),
            std::cmp::Ordering::Equal
        );
    }

    #[test]
    fn compare_versions_defaults_missing_parts_and_tolerates_garbage() {
        assert_eq!(compare_versions("1.2", "1.2.0"), std::cmp::Ordering::Equal);
        assert_eq!(compare_versions("1", "1.0.1"), std::cmp::Ordering::Less);
        assert_eq!(
            compare_versions("1.2.3-pre", "1.2.3"),
            std::cmp::Ordering::Equal
        );
        assert_eq!(
            compare_versions("1.2.x", "1.2.0"),
            std::cmp::Ordering::Equal
        );
    }

    #[test]
    fn find_installed_version_finds_case_insensitively_and_skips_absent() {
        let list =
            format!("ms-python.python@2024.1.0\n{ID}@0.1.0\nesbenp.prettier-vscode@10.0.0\n");
        assert_eq!(find_installed_version(&list, ID), Some("0.1.0".to_string()));
        assert_eq!(
            find_installed_version("PhantomYard.PhantomBot-VSCode@9.9.9", ID),
            Some("9.9.9".to_string())
        );
        assert_eq!(find_installed_version("other.ext@1.0.0", ID), None);
        assert_eq!(find_installed_version("", ID), None);
    }

    #[test]
    fn cli_name_is_code_cmd_on_win32_and_code_elsewhere() {
        assert_eq!(code_cli_name("win32"), "code.cmd");
        assert_eq!(code_cli_name("linux"), "code");
        assert_eq!(code_cli_name("darwin"), "code");
    }

    #[test]
    fn linux_bare_code_on_path_resolves() {
        let deps = FakeDeps::new().response("code", &["--version"], ok("1.90.0", ""));
        assert_eq!(resolve_code_cli(&deps).unwrap(), Some("code".to_string()));
    }

    #[test]
    fn darwin_falls_back_to_the_app_path_when_path_lacks_code() {
        let app_bin = "/Applications/Visual Studio Code.app/Contents/Resources/app/bin/code";
        let deps = FakeDeps::new()
            .platform("darwin")
            .existing(app_bin)
            .response(app_bin, &["--version"], ok("1.90.0", ""));
        assert_eq!(resolve_code_cli(&deps).unwrap(), Some(app_bin.to_string()));
    }

    #[test]
    fn win32_falls_back_to_localappdata_install_path() {
        let local = "C:\\Users\\dev\\AppData\\Local";
        let cmd = format!("{local}\\Programs\\Microsoft VS Code\\bin\\code.cmd");
        let deps = FakeDeps::new()
            .platform("win32")
            .env("LOCALAPPDATA", local)
            .existing(&cmd)
            .response(&cmd, &["--version"], ok("1.90.0", ""));
        assert_eq!(resolve_code_cli(&deps).unwrap(), Some(cmd));
    }

    #[test]
    fn no_code_anywhere_resolves_to_none() {
        let deps = FakeDeps::new().platform("linux");
        assert_eq!(resolve_code_cli(&deps).unwrap(), None);
    }

    #[test]
    fn missing_cli_returns_not_detected_and_writes_nothing() {
        let deps = FakeDeps::new().platform("linux");
        let r = install_vscode(opts(&deps));
        assert_eq!(r.action, VscodeInstallAction::NotDetected);
        assert_eq!(r.code, 0);
        assert!(r.message.contains("VS Code CLI not found"));
        assert!(deps.writes().is_empty());
    }

    #[test]
    fn already_current_skips_without_writing() {
        let deps = FakeDeps::new()
            .response("code", &["--version"], ok("1.90.0", ""))
            .response(
                "code",
                &["--list-extensions", "--show-versions"],
                ok(&format!("{ID}@1.0.0\n"), ""),
            );
        let r = install_vscode(InstallVscodeOptions {
            deps: Some(&deps),
            bundled_version: Some("1.0.0"),
            extension_id: Some(ID),
            force: false,
        });
        assert_eq!(r.action, VscodeInstallAction::Current);
        assert!(deps.writes().is_empty());
        assert!(!deps
            .runs()
            .iter()
            .any(|(_, args)| args.iter().any(|a| a == "--install-extension")));
    }

    #[test]
    fn newer_installed_than_bundled_is_still_current() {
        let deps = FakeDeps::new()
            .response("code", &["--version"], ok("1.90.0", ""))
            .response(
                "code",
                &["--list-extensions", "--show-versions"],
                ok(&format!("{ID}@2.0.0\n"), ""),
            );
        let r = install_vscode(InstallVscodeOptions {
            deps: Some(&deps),
            bundled_version: Some("1.0.0"),
            extension_id: Some(ID),
            force: false,
        });
        assert_eq!(r.action, VscodeInstallAction::Current);
    }

    #[test]
    fn force_already_current_is_reinstalled_and_cleans_staged_vsix() {
        let deps = FakeDeps::new()
            .response("code", &["--version"], ok("1.90.0", ""))
            .response(
                "code",
                &["--list-extensions", "--show-versions"],
                ok(&format!("{ID}@1.0.0\n"), ""),
            );
        let r = install_vscode(InstallVscodeOptions {
            deps: Some(&deps),
            bundled_version: Some("1.0.0"),
            extension_id: Some(ID),
            force: true,
        });
        assert_eq!(r.action, VscodeInstallAction::Reinstalled);
        assert_eq!(r.code, 0);
        assert_eq!(r.installed_version, Some("1.0.0".to_string()));
        assert!(deps.runs().iter().any(|(_, args)| {
            args.first()
                .map(|a| a == "--install-extension")
                .unwrap_or(false)
                && args.iter().any(|a| a == "--force")
        }));
        let writes = deps.writes();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].0, staged_posix());
        assert!(deps.cleaned().contains(&staged_posix()));
    }

    #[test]
    fn force_defaults_off_so_current_still_short_circuits() {
        let deps = FakeDeps::new()
            .response("code", &["--version"], ok("1.90.0", ""))
            .response(
                "code",
                &["--list-extensions", "--show-versions"],
                ok(&format!("{ID}@1.0.0\n"), ""),
            );
        let r = install_vscode(InstallVscodeOptions {
            deps: Some(&deps),
            bundled_version: Some("1.0.0"),
            extension_id: Some(ID),
            force: false,
        });
        assert_eq!(r.action, VscodeInstallAction::Current);
        assert!(deps.writes().is_empty());
        assert!(!deps
            .runs()
            .iter()
            .any(|(_, args)| args.iter().any(|a| a == "--install-extension")));
    }

    #[test]
    fn force_on_missing_extension_is_plain_install() {
        let deps = FakeDeps::new()
            .response("code", &["--version"], ok("1.90.0", ""))
            .response(
                "code",
                &["--list-extensions", "--show-versions"],
                ok("other.ext@1.0.0\n", ""),
            );
        let r = install_vscode(InstallVscodeOptions {
            deps: Some(&deps),
            bundled_version: Some("0.1.0"),
            extension_id: Some(ID),
            force: true,
        });
        assert_eq!(r.action, VscodeInstallAction::Installed);
    }

    #[test]
    fn missing_extension_installs_stages_and_cleans_up() {
        let deps = FakeDeps::new()
            .response("code", &["--version"], ok("1.90.0", ""))
            .response(
                "code",
                &["--list-extensions", "--show-versions"],
                ok("other.ext@1.0.0\n", ""),
            );
        let r = install_vscode(InstallVscodeOptions {
            deps: Some(&deps),
            bundled_version: Some("0.1.0"),
            extension_id: Some(ID),
            force: false,
        });
        assert!(deps.runs().iter().any(|(_, args)| {
            args.first()
                .map(|a| a == "--install-extension")
                .unwrap_or(false)
                && args.iter().any(|a| a == "--force")
        }));
        assert_eq!(r.action, VscodeInstallAction::Installed);
        assert_eq!(r.code, 0);
        let writes = deps.writes();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].0, staged_posix());
        assert!(!writes[0].1.is_empty());
        assert!(deps.cleaned().contains(&staged_posix()));
    }

    #[test]
    fn older_installed_is_updated() {
        let deps = FakeDeps::new()
            .response("code", &["--version"], ok("1.90.0", ""))
            .response(
                "code",
                &["--list-extensions", "--show-versions"],
                ok(&format!("{ID}@0.0.9\n"), ""),
            );
        let r = install_vscode(InstallVscodeOptions {
            deps: Some(&deps),
            bundled_version: Some("1.0.0"),
            extension_id: Some(ID),
            force: false,
        });
        assert_eq!(r.action, VscodeInstallAction::Updated);
        assert_eq!(r.installed_version, Some("0.0.9".to_string()));
    }

    #[test]
    fn win32_stages_the_vsix_with_a_windows_separator_path() {
        let deps = FakeDeps::new()
            .platform("win32")
            .env("LOCALAPPDATA", "C:\\Users\\dev\\AppData\\Local")
            .home("C:\\Users\\dev")
            .tmp("C:\\Users\\dev\\AppData\\Local\\Temp")
            .response("code.cmd", &["--version"], ok("1.90.0", ""))
            .response(
                "code.cmd",
                &["--list-extensions", "--show-versions"],
                ok("", ""),
            );
        let r = install_vscode(InstallVscodeOptions {
            deps: Some(&deps),
            bundled_version: Some("0.1.0"),
            extension_id: Some(ID),
            force: false,
        });
        assert_eq!(r.action, VscodeInstallAction::Installed);
        let staged = deps.writes()[0].0.clone();
        assert!(staged.contains('\\'));
        assert!(staged.ends_with(&format!("phantombot-{VSCODE_VSIX_FILENAME}")));
    }

    #[test]
    fn install_failure_returns_error_not_throw() {
        let staged = staged_posix();
        let deps = FakeDeps::new()
            .response("code", &["--version"], ok("1.90.0", ""))
            .response(
                "code",
                &["--list-extensions", "--show-versions"],
                ok("", ""),
            )
            .response(
                "code",
                &["--install-extension", &staged, "--force"],
                fail(1, "no marketplace"),
            );
        let r = install_vscode(InstallVscodeOptions {
            deps: Some(&deps),
            bundled_version: Some("0.1.0"),
            extension_id: Some(ID),
            force: false,
        });
        assert_eq!(r.action, VscodeInstallAction::Error);
        assert_eq!(r.code, 1);
        assert!(r.message.contains("install-extension"));
    }

    #[test]
    fn a_throwing_dep_is_caught_into_an_error_result() {
        let deps = FakeDeps::new().platform("linux").throw_run_code();
        let r = install_vscode(InstallVscodeOptions {
            deps: Some(&deps),
            ..Default::default()
        });
        assert_eq!(r.action, VscodeInstallAction::Error);
        assert_eq!(r.code, 1);
        assert!(r.message.contains("kaboom"));
    }

    #[test]
    fn check_never_writes_or_installs_and_reports_needs_install_as_installed() {
        let deps = FakeDeps::new()
            .response("code", &["--version"], ok("1.90.0", ""))
            .response(
                "code",
                &["--list-extensions", "--show-versions"],
                ok("", ""),
            );
        let r = check_vscode(InstallVscodeOptions {
            deps: Some(&deps),
            bundled_version: Some("0.1.0"),
            extension_id: Some(ID),
            force: false,
        });
        assert_eq!(r.action, VscodeInstallAction::Installed);
        assert!(deps.writes().is_empty());
        assert!(!deps.runs().iter().any(|(_, args)| args
            .first()
            .map(|a| a == "--install-extension")
            .unwrap_or(false)));
    }

    #[test]
    fn check_reports_current_installation() {
        let deps = FakeDeps::new()
            .response("code", &["--version"], ok("1.90.0", ""))
            .response(
                "code",
                &["--list-extensions", "--show-versions"],
                ok(&format!("{ID}@1.0.0"), ""),
            );
        let r = check_vscode(InstallVscodeOptions {
            deps: Some(&deps),
            bundled_version: Some("1.0.0"),
            extension_id: Some(ID),
            force: false,
        });
        assert_eq!(r.action, VscodeInstallAction::Current);
    }

    #[test]
    fn check_with_no_code_cli_reports_not_detected() {
        let deps = FakeDeps::new().platform("linux");
        let r = check_vscode(opts(&deps));
        assert_eq!(r.action, VscodeInstallAction::NotDetected);
    }

    #[test]
    fn embedded_vsix_decodes_to_a_zip() {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(VSCODE_VSIX_BASE64.trim())
            .expect("embedded vsix base64 decodes");
        assert!(bytes.len() > 1024);
        assert_eq!(&bytes[..4], b"PK\x03\x04");
        assert!(VSCODE_VSIX_FILENAME.contains(VSCODE_EXTENSION_VERSION));
        assert_eq!(VSCODE_EXTENSION_ID, ID);
        // Entry names are plain bytes in a zip, so no zip library is needed.
        let has = |name: &[u8]| bytes.windows(name.len()).any(|w| w == name);
        for name in [
            "extension.vsixmanifest",
            "extension/package.json",
            "extension/dist/extension.js",
        ] {
            assert!(has(name.as_bytes()), "the vsix lacks {name}");
        }
    }

    #[test]
    fn embedded_vsix_names_the_extension_in_editors_vscode() {
        let manifest: serde_json::Value =
            serde_json::from_str(include_str!("../../../editors/vscode/package.json")).unwrap();
        let field = |name: &str| manifest[name].as_str().unwrap().to_string();
        assert_eq!(
            VSCODE_EXTENSION_ID,
            format!("{}.{}", field("publisher"), field("name"))
        );
        // A release stamps its own version into the asset, never into the manifest.
        if crate::version::VERSION == "0.1.0-dev" {
            assert_eq!(VSCODE_EXTENSION_VERSION, field("version"));
        }
        assert_eq!(
            VSCODE_VSIX_FILENAME,
            format!("{}-{VSCODE_EXTENSION_VERSION}.vsix", field("name"))
        );
    }
}

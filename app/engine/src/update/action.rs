//! `phantombot update` — the interactive/unattended update flow
//! (`src/cli/update.ts`, R7): discover the latest release on the host's ring,
//! download + verify it, swap the binary, heal the host, then optionally
//! restart.
//!
//! The flow is the sequence and the user-facing output; every side effect is
//! a host method ([`UpdateHost`]) so the ordering, exit codes and wording are
//! unit-testable without a network, a running service or a real binary. The
//! release discovery (`src/lib/githubReleases.ts`) and the external
//! package-manager probe (`src/lib/externalUpdates.ts`) are still landing as
//! their own R7 ports, so this module stays unrouted until they do; the
//! command tree in `maintain.rs` keeps handing over to TypeScript.

use std::path::PathBuf;

use super::binary::{ApplyUpdateOpts, DownloadAndVerifyOpts};

/// Which release ring a host follows (`UpdateChannel` in githubReleases.ts).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateChannel {
    Stable,
    Preview,
}

impl UpdateChannel {
    pub fn as_str(self) -> &'static str {
        match self {
            UpdateChannel::Stable => "stable",
            UpdateChannel::Preview => "preview",
        }
    }

    /// `asUpdateChannel`: anything but the two known rings is `None`.
    pub fn parse(v: &str) -> Option<Self> {
        match v {
            "stable" => Some(UpdateChannel::Stable),
            "preview" => Some(UpdateChannel::Preview),
            _ => None,
        }
    }
}

/// The release fields the flow reads (`LatestRelease`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateRelease {
    pub tag: String,
    pub version: String,
    pub prerelease: bool,
    pub binary_name: String,
    pub binary_url: String,
    pub binary_size: u64,
    pub checksums_url: String,
    pub body: Option<String>,
}

/// A package manager that owns this binary (`ExternalUpdateManager`). When it
/// owns the binary an in-place swap would desync its record, so installing is
/// refused and the user is pointed at its own upgrade command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalManager {
    pub name: String,
    pub upgrade_command: String,
}

impl ExternalManager {
    /// `externalUpdateMessage`: the one-line explanation used by every
    /// refused update path.
    pub fn message(&self) -> String {
        format!(
            "phantombot was installed by {}, which owns its updates here. Run `{}` instead.",
            self.name, self.upgrade_command
        )
    }
}

/// Result of the post-swap systemd unit heal (`EnsureUnitsCurrentResult`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HealOutcome {
    /// Nothing to heal (no user-systemd bus) — the update still succeeded.
    Skipped,
    Healed {
        rewrote: Vec<String>,
        repaired_timers: Vec<String>,
    },
    /// The step threw; a warning is printed and the update continues.
    Failed(String),
}

/// Result of the macOS post-swap re-sign (`ResignAfterUpdateResult`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResignOutcome {
    Skipped,
    Resigned,
    Failed(String),
    /// The step itself errored (vault unavailable, a thrown command).
    Errored(String),
}

/// What the fresh binary's `acp install vscode` reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorExtensions {
    pub ok: bool,
    /// The new binary's own one-line report, surfaced verbatim.
    pub message: String,
}

/// The flags `phantombot update` was called with.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunUpdateInput {
    pub check: bool,
    pub force: bool,
    pub restart: bool,
}

/// What `phantombot update` answers on the desktop build (item 15, point 2):
/// Phantomyard Desktop replaces its whole bundle through its own updater, and
/// the release asset this flow installs is the engine-only build, with no
/// desktop in it.
pub const DESKTOP_UPDATE_REFUSAL: &str =
    "Phantomyard Desktop updates itself: open Settings > Updates in the app, \
or download the installer from the release page. \
phantombot update installs the engine-only build, not the Desktop app.\n";

/// Every side effect `run_update` makes. Production wires the real
/// implementations (githubReleases / externalUpdates / binaryUpdate /
/// completionInstall / macSigning / systemd / platform); tests substitute a
/// recording fake.
pub trait UpdateHost {
    /// True when this process is the desktop app (Phantomyard Desktop), which
    /// updates as a whole bundle and never swaps one engine file; false in the
    /// engine-only build, whose `main` marks itself at launch
    /// ([`crate::build_kind`]). A host that does not say is the desktop one.
    fn is_desktop_build(&self) -> bool {
        true
    }
    fn proc_arch(&self) -> String;
    fn proc_platform(&self) -> String;
    /// `process.execPath` — the path the update replaces.
    fn exec_path(&self) -> String;
    fn version(&self) -> String;
    /// `resolveHostChannel`: the host's configured ring, `stable` when the
    /// config cannot be read.
    fn resolve_channel(&mut self) -> UpdateChannel;
    /// `detectSupportedTarget` — the release asset target, `None` when the
    /// platform/arch has no release.
    fn detect_target(&self, platform: &str, arch: &str) -> Option<String>;
    fn find_release(
        &mut self,
        target: &str,
        channel: UpdateChannel,
    ) -> Result<UpdateRelease, String>;
    fn detect_manager(&self, bin_path: &str) -> Option<ExternalManager>;
    fn confirm_install(&mut self, release: &UpdateRelease, current_version: &str) -> bool;
    fn confirm_restart(&mut self) -> bool;
    fn writable(&self, bin_path: &str) -> Result<(), String>;
    /// Download + SHA256-verify into `opts.dest_path`; returns the byte count.
    fn download(&mut self, opts: &DownloadAndVerifyOpts) -> Result<usize, String>;
    fn swap(&mut self, opts: &ApplyUpdateOpts) -> Result<(), String>;
    /// `healSystemdUnits` — Linux only; the caller gates on the platform.
    fn heal_units(&mut self, bin_path: &str) -> HealOutcome;
    /// `resignBinary` — macOS only, and only when resigning is enabled.
    ///
    /// `run_update` calls this for every `darwin` host without consulting
    /// [`default_resign_enabled`], so the implementation MUST apply that gate
    /// itself (isolation marker / `PHANTOMBOT_UPDATE_RESIGN=off` /
    /// `NODE_ENV=test`) and return [`ResignOutcome::Skipped`] when disabled —
    /// otherwise a darwin-platform test would run a real `codesign`.
    fn resign_binary(&mut self, bin_path: &str) -> ResignOutcome;
    fn refresh_completions(&mut self) -> Result<(), String>;
    fn install_editor_extensions(&mut self, bin_path: &str) -> Result<EditorExtensions, String>;
    fn service_is_active(&mut self) -> bool;
    /// `Err(stderr)` — the service's error output; `None` is "unknown".
    fn service_restart(&mut self) -> Result<(), Option<String>>;
    fn restart_command(&mut self) -> String;
    fn out(&mut self, line: &str);
    fn err(&mut self, line: &str);

    /// `realpath(execPath)` with the TS fallback to the path as given: a
    /// symlinked `~/.local/bin/phantombot → /opt/phantombot/bin/phantombot`
    /// must have its target swapped, not the link replaced.
    ///
    /// Windows: `std::fs::canonicalize` returns a verbatim path
    /// (`\\?\C:\...`, `\\?\UNC\s\share`), while Node's `realpath`
    /// returns the plain path. The prefix would leak into the user-facing
    /// `not a phantombot binary at …` / `installed … at …` lines, the temp
    /// path and the `swap` argument, so strip it (the #900 normalisation).
    fn realpath(&self, path: &str) -> String {
        std::fs::canonicalize(path)
            .ok()
            .and_then(|p| p.to_str().map(normalise_realpath))
            .unwrap_or_else(|| path.to_string())
    }
}

/// `runUpdate`: returns the process exit code (0 ok / already current, 1
/// error, 2 update available and not installed — `--check` only).
pub fn run_update<H: UpdateHost>(input: &RunUpdateInput, host: &mut H) -> i32 {
    // The desktop app updates as a whole bundle through its own updater; the
    // engine-only payload would replace it with a file that has no desktop.
    if host.is_desktop_build() {
        host.err(DESKTOP_UPDATE_REFUSAL);
        return 1;
    }

    let current_version = host.version();
    let proc_arch = host.proc_arch();
    let proc_platform = host.proc_platform();
    let target = host.detect_target(&proc_platform, &proc_arch);
    let channel = host.resolve_channel();

    let Some(target) = target else {
        host.err(&format!(
            "phantombot is only released for linux-x64, linux-arm64, darwin-x64, \
darwin-arm64, windows-x64, and windows-arm64; this machine reports platform={proc_platform} arch={proc_arch}\n"
        ));
        return 1;
    };

    // Resolve symlinks so target swaps land on the real file.
    let raw_bin_path = host.exec_path();
    let mut bin_path = host.realpath(&raw_bin_path);

    // Windows: after the first-run migration `phantombot` is the console
    // launcher `<app dir>\bin\phantombot.com` (a hard link chain through
    // `bin\phantomyard-ai.com` to the installed `phantomyard-ai.exe`). Hard
    // links do not resolve like symlinks, so the `.com` name maps back to the
    // `.exe` the swap must replace.
    if let Some(exe) = windows_console_exe(&bin_path) {
        bin_path = exe;
    }

    // Accept the POSIX `phantombot` and the migrated binary `phantomyard-ai`
    // (first run installs that name, and the `phantombot` alias resolves to
    // it), each as `name` and `name.exe`.
    let bin_base = js_basename(&bin_path).to_lowercase();
    let bin_stem = bin_base.strip_suffix(".exe").unwrap_or(&bin_base);
    if bin_stem != "phantombot" && bin_stem != crate::migrate::alias::TARGET_NAME {
        host.err(&format!(
            "not a phantombot binary at {bin_path} (basename={}). \
Are you running from source via 'bun src/index.ts'? \
Build a release binary with 'bun run build' first.\n",
            js_basename(&bin_path)
        ));
        return 1;
    }

    // A package manager (mise) owns this binary: swapping it in place would
    // desync the manager's record of what is installed. `--check` still
    // reports, so a user can see a release exists; installing is refused.
    let manager = host.detect_manager(&raw_bin_path);
    if let Some(m) = &manager {
        if !input.check {
            host.err(&format!("{}\n", m.message()));
            return 1;
        }
    }

    // 1. Discover latest release.
    let release = match host.find_release(&target, channel) {
        Ok(r) => r,
        Err(e) => {
            host.err(&format!(
                "update check failed ({} channel): {e}\n",
                channel.as_str()
            ));
            return 1;
        }
    };

    // 2. Compare versions. Deliberately EQUALITY, not "is newer": on the
    //    preview ring a host that wants out flips update_channel back to
    //    stable, and the stable release it should land on has a LOWER version
    //    number than the preview build it is running.
    if release.version == current_version {
        host.out(&format!(
            "Already on {}{}.\n",
            release.tag,
            channel_suffix(channel, &release)
        ));
        return 0;
    }

    // 3. --check just reports.
    if input.check {
        host.out(&format!(
            "Update available: {current_version} → {}{}\n",
            release.version,
            channel_suffix(channel, &release)
        ));
        host.out(&format!(
            "  asset:  {} ({})\n",
            release.binary_name,
            format_bytes(release.binary_size)
        ));
        if let Some(m) = &manager {
            host.out(&format!("  install: {}\n", m.upgrade_command));
        }
        return 2;
    }

    // 4. Confirm install (skip with --force).
    if !input.force {
        let proceed = host.confirm_install(&release, &current_version);
        if !proceed {
            host.out("update cancelled.\n");
            return 0;
        }
    }

    // 5. Permission precheck — fail fast before downloading 100MB.
    if let Err(reason) = host.writable(&bin_path) {
        host.err(&format!("cannot install update: {reason}\n"));
        return 1;
    }

    // 6. Download + SHA256 verify.
    let temp_path = format!("{bin_path}.update.tmp");
    host.out(&format!("downloading {}…\n", release.binary_name));
    let bytes = match host.download(&DownloadAndVerifyOpts {
        binary_url: release.binary_url.clone(),
        checksums_url: release.checksums_url.clone(),
        expected_asset_name: release.binary_name.clone(),
        dest_path: PathBuf::from(&temp_path),
    }) {
        Ok(b) => b,
        Err(e) => {
            host.err(&format!("download failed: {e}\n"));
            return 1;
        }
    };
    host.out(&format!(
        "verified {} (sha256 ok).\n",
        format_bytes(bytes as u64)
    ));

    // 7. Atomic swap (rename-over on POSIX; rename-aside on Windows).
    if let Err(e) = host.swap(&ApplyUpdateOpts {
        temp_path: PathBuf::from(&temp_path),
        target_path: PathBuf::from(&bin_path),
        proc_platform: Some(proc_platform.clone()),
    }) {
        host.err(&format!("install failed: {e}\n"));
        return 1;
    }
    host.out(&format!("installed {} at {bin_path}.\n", release.tag));

    // 7.5. Re-stitch systemd unit files so the new binary's templates land on
    //      disk and any timer whose enabled/active state has rotted gets
    //      re-armed. Non-fatal on failure.
    if proc_platform == "linux" {
        match host.heal_units(&bin_path) {
            HealOutcome::Skipped => {}
            HealOutcome::Healed {
                rewrote,
                repaired_timers,
            } => {
                if !rewrote.is_empty() {
                    host.out(&format!(
                        "re-rendered systemd units: {}\n",
                        rewrote.join(", ")
                    ));
                }
                if !repaired_timers.is_empty() {
                    host.out(&format!(
                        "re-armed timers: {}\n",
                        repaired_timers.join(", ")
                    ));
                }
                if rewrote.is_empty() && repaired_timers.is_empty() {
                    host.out("systemd units already current.\n");
                }
            }
            HealOutcome::Failed(msg) => host.err(&format!(
                "warning: could not re-stitch systemd units: {msg} — \
run 'phantombot install' manually if scheduled tasks stop firing.\n"
            )),
        }
    }

    // 7.55. macOS only: give the freshly-swapped binary a STABLE code-signing
    //       identity so TCC stops re-prompting after every auto-update.
    //       Fail-safe and non-fatal.
    if proc_platform == "darwin" {
        match host.resign_binary(&bin_path) {
            ResignOutcome::Skipped => {}
            ResignOutcome::Resigned => host.out("re-applied stable code signature.\n"),
            ResignOutcome::Failed(reason) => host.err(&format!(
                "warning: could not apply stable code signature: {reason} — \
phantombot still works; macOS may re-prompt for permissions once. \
Run 'phantombot fix-signing' to repair.\n"
            )),
            ResignOutcome::Errored(msg) => host.err(&format!(
                "warning: stable-signing step errored: {msg} — \
update itself is fine; run 'phantombot fix-signing' if macOS nags.\n"
            )),
        }
    }

    // 7.6. Refresh shell tab-completion for the freshly-installed binary.
    //      Best-effort and non-fatal.
    if let Err(e) = host.refresh_completions() {
        host.err(&format!(
            "warning: could not refresh shell completion: {e}\n"
        ));
    }

    // 7.7. Install/refresh the bundled editor extensions. Best-effort.
    match host.install_editor_extensions(&bin_path) {
        Ok(r) => {
            if !r.message.is_empty() {
                host.out(&format!("{}\n", r.message));
            }
            if !r.ok {
                host.err(
                    "warning: could not install the VS Code extension — \
run 'phantombot acp install vscode' manually.\n",
                );
            }
        }
        Err(e) => host.err(&format!(
            "warning: could not install the VS Code extension: {e} — \
run 'phantombot acp install vscode' manually.\n"
        )),
    }

    // 8. Restart handling. The running process keeps its in-memory binary, so
    //    a restart is needed to actually load the new bits.
    let mut should_restart = input.restart;
    if !input.restart && !input.force && host.service_is_active() {
        should_restart = host.confirm_restart();
    }
    if should_restart {
        match host.service_restart() {
            Ok(()) => host.out("restarted phantombot.service.\n"),
            Err(stderr) => {
                // TS: `r.stderr ?? "unknown"` — nullish, so an empty string
                // prints empty rather than the fallback word.
                let detail = stderr.unwrap_or_else(|| "unknown".to_string());
                let cmd = host.restart_command();
                host.err(&format!(
                    "restart failed: {detail} — run '{cmd}' manually.\n"
                ));
            }
        }
    } else if !input.force {
        let cmd = host.restart_command();
        host.out(&format!("restart with: {cmd}\n"));
    }

    0
}

/// `defaultResignEnabled`: may the update path run the REAL macOS re-sign
/// step? On unless explicitly turned off — except under the test-isolation
/// marker, which wins over everything (a test never re-signs for real).
pub fn default_resign_enabled(env: &dyn Fn(&str) -> Option<String>) -> bool {
    if env("PHANTOMBOT_TEST_ISOLATION_ROOT").is_some_and(|v| !v.is_empty()) {
        return false;
    }
    if let Some(v) = env("PHANTOMBOT_UPDATE_RESIGN") {
        return !matches!(
            crate::js::trim(&v).to_ascii_lowercase().as_str(),
            "0" | "off" | "false" | "no"
        );
    }
    env("NODE_ENV").as_deref() != Some("test")
}

/// " (preview)" / " (preview — already promoted)" for the version lines.
/// Silent on stable, where it would be noise on every existing install.
pub fn channel_suffix(channel: UpdateChannel, release: &UpdateRelease) -> String {
    if channel != UpdateChannel::Preview {
        return String::new();
    }
    if release.prerelease {
        " (preview)".to_string()
    } else {
        " (preview — already promoted)".to_string()
    }
}

/// `formatBytes`: `1.5 MB` / `12.0 KB` / `512 B`, with JS `toFixed(1)`
/// rounding on the scaled figure.
pub fn format_bytes(n: u64) -> String {
    if n >= 1024 * 1024 {
        format!("{} MB", to_fixed_1(n as f64 / (1024.0 * 1024.0)))
    } else if n >= 1024 {
        format!("{} KB", to_fixed_1(n as f64 / 1024.0))
    } else {
        format!("{n} B")
    }
}

/// `Number.prototype.toFixed(1)` for a non-negative value: pick the tenth
/// closest to the exact binary value, ties going to the larger tenth (JS
/// picks the larger `n`), where Rust's `{:.1}` would round half to even.
/// Byte counts scaled by 1024 or 1048576 are exact dyadic values with at most
/// 20 fractional digits, so the 60-digit expansion below is exact.
fn to_fixed_1(v: f64) -> String {
    let s = format!("{v:.60}");
    let (int_part, frac) = match s.split_once('.') {
        Some((i, f)) => (i, f),
        None => (s.as_str(), ""),
    };
    let frac = frac.trim_end_matches('0');
    let digits: Vec<u8> = frac.bytes().collect();
    let mut tenth = digits.first().map(|d| d - b'0').unwrap_or(0);
    // Round up when the remainder is >= 0.5: the second decimal digit >= 5
    // covers both "exactly a tie" (5 followed by zeros) and "above half".
    if digits.len() >= 2 && digits[1] >= b'5' {
        tenth += 1;
    }
    let mut whole: u128 = int_part.trim().parse().unwrap_or(0);
    if tenth == 10 {
        tenth = 0;
        whole += 1;
    }
    format!("{whole}.{tenth}")
}

/// `truncate(s, max)`: slice to `max` UTF-16 code units (JS `String.length`
/// is UTF-16) and append the release-notes marker when it was cut.
pub fn truncate(s: &str, max: usize) -> String {
    let units: Vec<u16> = s.encode_utf16().collect();
    if units.len() <= max {
        return s.to_string();
    }
    let cut = String::from_utf16_lossy(&units[..max]);
    format!("{cut}\n…[release notes truncated]")
}

/// `path.basename`: split on both separators (so a Windows-style path is
/// classified the same when the flow is exercised from Linux/macOS) and trim
/// trailing separators first, as Node does (`basename('/usr/bin/x/')` →
/// `x`; an all-separator path → `""`).
fn js_basename(path: &str) -> &str {
    let trimmed = path.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return "";
    }
    trimmed.rsplit(['/', '\\']).next().unwrap_or("")
}

/// The folder containing `path`, splitting on BOTH separators (the same
/// convention as [`js_basename`]). `None` at a root, a drive root (`C:\`) or
/// a bare file name.
fn parent_path(path: &str) -> Option<&str> {
    let trimmed = path.trim_end_matches(['/', '\\']);
    let idx = trimmed.rfind(['/', '\\'])?;
    let parent = &trimmed[..idx];
    if parent.is_empty() || parent.ends_with(':') {
        return None;
    }
    Some(parent)
}

/// Windows: map the console hard links `<app dir>\bin\phantombot.com` (the
/// permanent alias) and `<app dir>\bin\phantomyard-ai.com` (the console
/// launcher) back to the installed binary they hard-link,
/// `<app dir>\phantomyard-ai.exe` — the file `update` replaces. `None` for any
/// other path (a `.com` elsewhere is not named like the installed layout).
fn windows_console_exe(path: &str) -> Option<String> {
    let base = js_basename(path).to_ascii_lowercase();
    let stem = base.strip_suffix(".com")?;
    if stem != "phantombot" && stem != crate::migrate::alias::TARGET_NAME {
        return None;
    }
    let bin_dir = parent_path(path)?;
    if !js_basename(bin_dir).eq_ignore_ascii_case("bin") {
        return None;
    }
    let app_dir = parent_path(bin_dir)?;
    if app_dir.is_empty() {
        return None;
    }
    Some(format!("{app_dir}\\phantomyard-ai.exe"))
}

/// `realpath` result normalised to what Node's `fs.promises.realpath`
/// returns: Windows `std::fs::canonicalize` always prefixes a verbatim marker
/// (`\\?\C:\...`, `\\?\UNC\server\share`), Node strips it. Keeping the
/// two identical is what lets the resolved path be printed and handed to
/// `swap` unchanged.
fn normalise_realpath(path: &str) -> String {
    crate::sandbox::windows::strip_verbatim_prefix(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::binary::{ApplyOutcome, DownloadAndVerifyOpts};

    struct Fake {
        desktop: bool,
        platform: String,
        arch: String,
        exec: String,
        version: String,
        channel: UpdateChannel,
        target: Option<String>,
        release: Result<UpdateRelease, String>,
        manager: Option<ExternalManager>,
        confirm_install: bool,
        confirm_restart: bool,
        writable: Result<(), String>,
        download: Result<usize, String>,
        swap: Result<(), String>,
        heal: Option<HealOutcome>,
        resign: Option<ResignOutcome>,
        completions: Result<(), String>,
        editors: Result<EditorExtensions, String>,
        service_active: bool,
        restart: Result<(), Option<String>>,
        restart_cmd: String,
        realpath: Option<String>,
        swap_target: Option<String>,
        out: Vec<String>,
        err: Vec<String>,
        calls: Vec<String>,
    }

    impl Fake {
        fn new() -> Self {
            Fake {
                // The engine-only build: the pre-migration `phantombot`
                // path the rest of these tests run as.
                desktop: false,
                platform: "linux".to_string(),
                arch: "x64".to_string(),
                exec: "/usr/local/bin/phantombot".to_string(),
                version: "1.0.0".to_string(),
                channel: UpdateChannel::Stable,
                target: Some("linux-x64".to_string()),
                release: Ok(release()),
                manager: None,
                confirm_install: true,
                confirm_restart: true,
                writable: Ok(()),
                download: Ok(1500),
                swap: Ok(()),
                heal: Some(HealOutcome::Skipped),
                resign: None,
                completions: Ok(()),
                editors: Ok(EditorExtensions {
                    ok: true,
                    message: "done".to_string(),
                }),
                service_active: false,
                restart: Ok(()),
                restart_cmd: "systemctl --user restart phantombot.service".to_string(),
                realpath: None,
                swap_target: None,
                out: Vec::new(),
                err: Vec::new(),
                calls: Vec::new(),
            }
        }
    }

    fn release() -> UpdateRelease {
        UpdateRelease {
            tag: "v1.2.0".to_string(),
            version: "1.2.0".to_string(),
            prerelease: false,
            binary_name: "phantombot-v1.2.0-linux-x64".to_string(),
            binary_url: "https://example/b".to_string(),
            binary_size: 1500,
            checksums_url: "https://example/SHA256SUMS".to_string(),
            body: None,
        }
    }

    impl UpdateHost for Fake {
        fn is_desktop_build(&self) -> bool {
            self.desktop
        }
        fn proc_arch(&self) -> String {
            self.arch.clone()
        }
        fn proc_platform(&self) -> String {
            self.platform.clone()
        }
        fn exec_path(&self) -> String {
            self.exec.clone()
        }
        fn version(&self) -> String {
            self.version.clone()
        }
        fn resolve_channel(&mut self) -> UpdateChannel {
            self.channel
        }
        fn detect_target(&self, platform: &str, arch: &str) -> Option<String> {
            if self.target.is_some() {
                Some(format!("{platform}-{arch}"))
            } else {
                None
            }
        }
        fn find_release(
            &mut self,
            target: &str,
            _channel: UpdateChannel,
        ) -> Result<UpdateRelease, String> {
            self.calls.push(format!("find_release:{target}"));
            self.release.clone()
        }
        fn detect_manager(&self, bin_path: &str) -> Option<ExternalManager> {
            let _ = bin_path;
            self.manager.clone()
        }
        fn confirm_install(&mut self, _r: &UpdateRelease, _c: &str) -> bool {
            self.calls.push("confirm_install".to_string());
            self.confirm_install
        }
        fn confirm_restart(&mut self) -> bool {
            self.calls.push("confirm_restart".to_string());
            self.confirm_restart
        }
        fn writable(&self, _bin_path: &str) -> Result<(), String> {
            self.writable.clone()
        }
        fn download(&mut self, opts: &DownloadAndVerifyOpts) -> Result<usize, String> {
            self.calls
                .push(format!("download:{}", opts.dest_path.display()));
            self.download.clone()
        }
        fn swap(&mut self, opts: &ApplyUpdateOpts) -> Result<(), String> {
            self.calls.push("swap".to_string());
            self.swap_target = Some(opts.target_path.to_string_lossy().into_owned());
            self.swap.clone().map(|_| ())
        }
        fn heal_units(&mut self, _bin_path: &str) -> HealOutcome {
            self.calls.push("heal".to_string());
            self.heal.clone().unwrap_or(HealOutcome::Skipped)
        }
        fn resign_binary(&mut self, _bin_path: &str) -> ResignOutcome {
            self.calls.push("resign".to_string());
            self.resign.clone().unwrap_or(ResignOutcome::Skipped)
        }
        fn refresh_completions(&mut self) -> Result<(), String> {
            self.calls.push("completions".to_string());
            self.completions.clone()
        }
        fn install_editor_extensions(
            &mut self,
            _bin_path: &str,
        ) -> Result<EditorExtensions, String> {
            self.calls.push("editors".to_string());
            self.editors.clone()
        }
        fn service_is_active(&mut self) -> bool {
            self.service_active
        }
        fn service_restart(&mut self) -> Result<(), Option<String>> {
            self.calls.push("restart".to_string());
            self.restart.clone()
        }
        fn restart_command(&mut self) -> String {
            self.restart_cmd.clone()
        }
        fn out(&mut self, line: &str) {
            self.out.push(line.to_string());
        }
        fn err(&mut self, line: &str) {
            self.err.push(line.to_string());
        }
        fn realpath(&self, path: &str) -> String {
            self.realpath.clone().unwrap_or_else(|| path.to_string())
        }
    }

    fn install() -> RunUpdateInput {
        RunUpdateInput {
            check: false,
            force: true,
            restart: false,
        }
    }

    #[test]
    fn unsupported_target_refuses_before_touching_anything() {
        let mut f = Fake::new();
        f.target = None;
        f.arch = "ia32".to_string();
        assert_eq!(run_update(&install(), &mut f), 1);
        assert_eq!(
            f.err,
            vec![
                "phantombot is only released for linux-x64, linux-arm64, darwin-x64, \
darwin-arm64, windows-x64, and windows-arm64; this machine reports platform=linux arch=ia32\n"
            ]
        );
        assert!(f.calls.is_empty());
    }

    #[test]
    fn a_source_checkout_is_not_a_phantombot_binary() {
        let mut f = Fake::new();
        f.exec = "/usr/local/bin/bun".to_string();
        assert_eq!(run_update(&install(), &mut f), 1);
        assert_eq!(
            f.err,
            vec![
                "not a phantombot binary at /usr/local/bin/bun (basename=bun). \
Are you running from source via 'bun src/index.ts'? \
Build a release binary with 'bun run build' first.\n"
            ]
        );
        assert!(f.calls.is_empty());
    }

    #[test]
    fn the_windows_exe_name_is_accepted_and_the_symlink_target_is_used() {
        let mut f = Fake::new();
        f.exec = "/home/x/.local/bin/phantombot".to_string();
        f.realpath = Some("/opt/phantombot/bin/PHANTOMBOT.EXE".to_string());
        assert_eq!(run_update(&install(), &mut f), 0);
        assert!(f
            .out
            .contains(&"installed v1.2.0 at /opt/phantombot/bin/PHANTOMBOT.EXE.\n".to_string()));

        let mut g = Fake::new();
        g.exec = "C:\\Users\\x\\bin\\phantombot.exe".to_string();
        assert_eq!(run_update(&install(), &mut g), 0);
    }

    #[test]
    fn the_engine_only_build_replaces_itself_after_the_migration_to_phantomyard_ai() {
        // `phantombot update` after the first-run migration: the alias
        // resolves to `phantomyard-ai`, which the swap replaces and
        // `apply_update` re-links the alias beside.
        let mut f = Fake::new();
        f.exec = "/home/x/.local/bin/phantombot".to_string();
        f.realpath = Some("/home/x/.local/bin/phantomyard-ai".to_string());
        assert_eq!(run_update(&install(), &mut f), 0);
        assert!(f
            .out
            .contains(&"installed v1.2.0 at /home/x/.local/bin/phantomyard-ai.\n".to_string()));
        assert!(f.calls.contains(&"swap".to_string()));

        // Windows: the migrated engine-only binary is `phantomyard-ai.exe`.
        let mut w = Fake::new();
        w.exec = "C:\\Users\\x\\bin\\phantomyard-ai.exe".to_string();
        assert_eq!(run_update(&install(), &mut w), 0);
        assert!(w.calls.contains(&"swap".to_string()));
    }

    #[test]
    fn the_engine_only_build_self_swaps_each_legacy_macos_and_windows_file() {
        // Principal's 2026-12-26 decision: the legacy macOS and Windows files
        // are the engine-only build too. Each migrated install (`phantombot`
        // alias -> `phantomyard-ai`) must be accepted and swapped in place,
        // and on macOS the stable-signing step runs on the new file.
        struct Case {
            platform: &'static str,
            arch: &'static str,
            asset: &'static str,
            exec: &'static str,
            realpath: Option<&'static str>,
            target: &'static str,
        }
        let cases = [
            Case {
                platform: "darwin",
                arch: "x64",
                asset: "phantombot-v1.2.0-darwin-x64",
                exec: "/Users/x/.local/bin/phantombot",
                realpath: Some("/Users/x/.local/bin/phantomyard-ai"),
                target: "/Users/x/.local/bin/phantomyard-ai",
            },
            Case {
                platform: "darwin",
                arch: "arm64",
                asset: "phantombot-v1.2.0-darwin-arm64",
                exec: "/Users/x/.local/bin/phantombot",
                realpath: Some("/Users/x/.local/bin/phantomyard-ai"),
                target: "/Users/x/.local/bin/phantomyard-ai",
            },
            Case {
                platform: "win32",
                arch: "x64",
                asset: "phantombot-v1.2.0-windows-x64.exe",
                exec: "C:\\Users\\x\\AppData\\Local\\Phantomyard Desktop\\bin\\phantombot.com",
                realpath: None,
                target: "C:\\Users\\x\\AppData\\Local\\Phantomyard Desktop\\phantomyard-ai.exe",
            },
            Case {
                platform: "win32",
                arch: "arm64",
                asset: "phantombot-v1.2.0-windows-arm64.exe",
                exec: "C:\\Users\\x\\AppData\\Local\\Phantomyard Desktop\\bin\\phantombot.com",
                realpath: None,
                target: "C:\\Users\\x\\AppData\\Local\\Phantomyard Desktop\\phantomyard-ai.exe",
            },
        ];
        for c in cases {
            let mut f = Fake::new();
            f.platform = c.platform.to_string();
            f.arch = c.arch.to_string();
            f.exec = c.exec.to_string();
            f.realpath = c.realpath.map(str::to_string);
            let mut rel = release();
            rel.binary_name = c.asset.to_string();
            f.release = Ok(rel);
            assert_eq!(run_update(&install(), &mut f), 0, "{}", c.asset);
            assert_eq!(f.swap_target.as_deref(), Some(c.target), "{}", c.asset);
            assert!(
                f.out
                    .contains(&format!("installed v1.2.0 at {}.\n", c.target)),
                "{}: {:?}",
                c.asset,
                f.out
            );
            assert!(f.calls.contains(&"swap".to_string()), "{}", c.asset);
            assert_eq!(
                f.calls.contains(&"resign".to_string()),
                c.platform == "darwin",
                "{}",
                c.asset
            );
            assert!(!f.calls.contains(&"heal".to_string()), "{}", c.asset);
        }
    }

    #[test]
    fn windows_console_launchers_resolve_to_the_installed_exe() {
        // After the first-run migration on Windows, `phantombot` is the
        // console alias `...\bin\phantombot.com`: a hard link of the
        // installed `phantomyard-ai.exe`. Hard links do not resolve like
        // symlinks, so the `.com` name maps back to the `.exe` the swap
        // replaces — never the link itself.
        let exe = "C:\\Users\\x\\AppData\\Local\\Phantomyard Desktop\\phantomyard-ai.exe";
        for exec in [
            "C:\\Users\\x\\AppData\\Local\\Phantomyard Desktop\\bin\\phantombot.com",
            "C:\\Users\\x\\AppData\\Local\\Phantomyard Desktop\\bin\\phantomyard-ai.com",
        ] {
            let mut f = Fake::new();
            f.exec = exec.to_string();
            assert_eq!(run_update(&install(), &mut f), 0, "{exec}");
            assert_eq!(f.swap_target.as_deref(), Some(exe), "{exec}");
            assert!(
                f.out.contains(&format!("installed v1.2.0 at {exe}.\n")),
                "{exec}: {:?}",
                f.out
            );
        }
        // `--check` from the console launcher reports the release too.
        let mut c = Fake::new();
        c.exec =
            "C:\\Users\\x\\AppData\\Local\\Phantomyard Desktop\\bin\\phantombot.com".to_string();
        assert_eq!(
            run_update(
                &RunUpdateInput {
                    check: true,
                    ..Default::default()
                },
                &mut c
            ),
            2
        );
        assert_eq!(c.swap_target, None);
    }

    #[test]
    fn a_com_name_outside_the_installed_layout_is_not_a_phantombot_binary() {
        for exec in [
            "C:\\tools\\phantombot.com",
            "C:\\Users\\x\\AppData\\Local\\Phantomyard Desktop\\phantombot.com",
            "C:\\Users\\x\\AppData\\Local\\Phantomyard Desktop\\bin\\other.com",
        ] {
            let mut f = Fake::new();
            f.exec = exec.to_string();
            assert_eq!(run_update(&install(), &mut f), 1, "{exec}");
            assert!(
                f.err[0].starts_with(&format!("not a phantombot binary at {exec} ")),
                "{exec}: {:?}",
                f.err
            );
            assert_eq!(f.swap_target, None);
        }
    }

    #[test]
    fn the_desktop_build_refuses_update_and_points_to_the_app_updater() {
        for exec in [
            "/usr/bin/phantomyard-ai",
            "/Applications/Phantomyard Desktop.app/Contents/MacOS/phantomyard-ai",
            "C:\\Users\\x\\AppData\\Local\\Phantomyard Desktop\\phantomyard-ai.exe",
        ] {
            for input in [
                install(),
                RunUpdateInput {
                    check: true,
                    ..Default::default()
                },
            ] {
                let mut f = Fake::new();
                f.desktop = true;
                f.exec = exec.to_string();
                assert_eq!(run_update(&input, &mut f), 1, "{exec}");
                assert_eq!(f.err, vec![DESKTOP_UPDATE_REFUSAL], "{exec}");
                assert!(f.calls.is_empty(), "{exec}");
            }
        }
        assert!(DESKTOP_UPDATE_REFUSAL.contains("Phantomyard Desktop"));
        assert!(DESKTOP_UPDATE_REFUSAL.contains("Settings > Updates"));
        assert!(DESKTOP_UPDATE_REFUSAL.contains("engine-only build"));
    }

    #[test]
    fn a_mise_owned_binary_refuses_to_install_and_names_the_upgrade_command() {
        let manager = ExternalManager {
            name: "mise".to_string(),
            upgrade_command: "mise upgrade phantombot".to_string(),
        };
        let mut f = Fake::new();
        f.manager = Some(manager.clone());
        assert_eq!(run_update(&install(), &mut f), 1);
        assert_eq!(
            f.err,
            vec![
                "phantombot was installed by mise, which owns its updates here. \
Run `mise upgrade phantombot` instead.\n"
            ]
        );
        assert!(f.calls.is_empty());

        // --check still reports, and points at the manager's upgrade command.
        let mut c = Fake::new();
        c.manager = Some(manager);
        assert_eq!(
            run_update(
                &RunUpdateInput {
                    check: true,
                    force: false,
                    restart: false
                },
                &mut c
            ),
            2
        );
        assert!(c.out[2].starts_with("  install: mise upgrade phantombot"));
    }

    #[test]
    fn a_failed_release_lookup_reports_the_channel() {
        let mut f = Fake::new();
        f.channel = UpdateChannel::Preview;
        f.release = Err("HTTP 503".to_string());
        assert_eq!(run_update(&install(), &mut f), 1);
        assert_eq!(
            f.err,
            vec!["update check failed (preview channel): HTTP 503\n"]
        );
    }

    #[test]
    fn the_same_version_is_already_current_with_the_ring_annotation() {
        let mut f = Fake::new();
        f.version = "1.2.0".to_string();
        assert_eq!(run_update(&install(), &mut f), 0);
        assert_eq!(f.out, vec!["Already on v1.2.0.\n"]);
        assert!(f.calls.iter().all(|c| c.starts_with("find_release")));

        let mut g = Fake::new();
        g.version = "1.2.0".to_string();
        g.channel = UpdateChannel::Preview;
        let mut r = release();
        r.prerelease = true;
        g.release = Ok(r);
        assert_eq!(run_update(&install(), &mut g), 0);
        assert_eq!(g.out, vec!["Already on v1.2.0 (preview).\n"]);
    }

    #[test]
    fn check_reports_the_available_release_and_exits_2() {
        let mut f = Fake::new();
        assert_eq!(
            run_update(
                &RunUpdateInput {
                    check: true,
                    force: false,
                    restart: false
                },
                &mut f
            ),
            2
        );
        assert_eq!(
            f.out,
            vec![
                "Update available: 1.0.0 → 1.2.0\n",
                "  asset:  phantombot-v1.2.0-linux-x64 (1.5 KB)\n",
            ]
        );
        assert!(f.calls.iter().all(|c| c.starts_with("find_release")));
    }

    #[test]
    fn a_promoted_preview_release_says_so() {
        let mut f = Fake::new();
        f.channel = UpdateChannel::Preview;
        assert_eq!(
            run_update(
                &RunUpdateInput {
                    check: true,
                    force: false,
                    restart: false
                },
                &mut f
            ),
            2
        );
        assert_eq!(
            f.out[0],
            "Update available: 1.0.0 → 1.2.0 (preview — already promoted)\n"
        );
    }

    #[test]
    fn a_declined_confirm_cancels_without_downloading() {
        let mut f = Fake::new();
        f.confirm_install = false;
        assert_eq!(
            run_update(
                &RunUpdateInput {
                    check: false,
                    force: false,
                    restart: false
                },
                &mut f
            ),
            0
        );
        assert_eq!(f.out, vec!["update cancelled.\n"]);
        assert!(!f
            .calls
            .contains(&"download:/usr/local/bin/phantombot.update.tmp".to_string()));
    }

    #[test]
    fn the_full_install_flow_runs_in_order() {
        let mut f = Fake::new();
        f.heal = Some(HealOutcome::Healed {
            rewrote: vec!["phantombot.service".to_string()],
            repaired_timers: vec!["heartbeat@robbie.timer".to_string()],
        });
        assert_eq!(run_update(&install(), &mut f), 0);
        assert_eq!(
            f.calls,
            vec![
                "find_release:linux-x64",
                "download:/usr/local/bin/phantombot.update.tmp",
                "swap",
                "heal",
                "completions",
                "editors",
            ]
        );
        assert_eq!(
            f.out,
            vec![
                "downloading phantombot-v1.2.0-linux-x64…\n",
                "verified 1.5 KB (sha256 ok).\n",
                "installed v1.2.0 at /usr/local/bin/phantombot.\n",
                "re-rendered systemd units: phantombot.service\n",
                "re-armed timers: heartbeat@robbie.timer\n",
                "done\n",
            ]
        );
        assert!(f.err.is_empty());
    }

    #[test]
    fn an_already_current_systemd_host_says_so() {
        let mut f = Fake::new();
        f.heal = Some(HealOutcome::Healed {
            rewrote: vec![],
            repaired_timers: vec![],
        });
        assert_eq!(run_update(&install(), &mut f), 0);
        assert!(f
            .out
            .contains(&"systemd units already current.\n".to_string()));
    }

    #[test]
    fn a_failed_heal_warns_and_continues() {
        let mut f = Fake::new();
        f.heal = Some(HealOutcome::Failed("bus gone".to_string()));
        assert_eq!(run_update(&install(), &mut f), 0);
        assert_eq!(
            f.err,
            vec![
                "warning: could not re-stitch systemd units: bus gone — \
run 'phantombot install' manually if scheduled tasks stop firing.\n"
            ]
        );
        assert!(f.calls.contains(&"editors".to_string()));
    }

    #[test]
    fn non_linux_platforms_skip_the_systemd_heal() {
        let mut f = Fake::new();
        f.platform = "darwin".to_string();
        assert_eq!(run_update(&install(), &mut f), 0);
        assert!(!f.calls.contains(&"heal".to_string()));
        assert!(f.calls.contains(&"resign".to_string()));
    }

    #[test]
    fn the_macos_resign_step_prints_one_line_per_outcome() {
        let mut ok = Fake::new();
        ok.platform = "darwin".to_string();
        ok.resign = Some(ResignOutcome::Resigned);
        assert_eq!(run_update(&install(), &mut ok), 0);
        assert!(ok
            .out
            .contains(&"re-applied stable code signature.\n".to_string()));

        let mut failed = Fake::new();
        failed.platform = "darwin".to_string();
        failed.resign = Some(ResignOutcome::Failed("codesign said no".to_string()));
        assert_eq!(run_update(&install(), &mut failed), 0);
        assert!(failed.err[0]
            .starts_with("warning: could not apply stable code signature: codesign said no"));

        let mut errored = Fake::new();
        errored.platform = "darwin".to_string();
        errored.resign = Some(ResignOutcome::Errored("vault unavailable".to_string()));
        assert_eq!(run_update(&install(), &mut errored), 0);
        assert!(
            errored.err[0].starts_with("warning: stable-signing step errored: vault unavailable")
        );

        // Linux never calls the step at all.
        let mut linux = Fake::new();
        linux.resign = Some(ResignOutcome::Errored("never".to_string()));
        assert_eq!(run_update(&install(), &mut linux), 0);
        assert!(linux.err.is_empty());
    }

    #[test]
    fn a_non_writable_binary_fails_before_downloading() {
        let mut f = Fake::new();
        f.writable = Err("permission denied".to_string());
        assert_eq!(run_update(&install(), &mut f), 1);
        assert_eq!(f.err, vec!["cannot install update: permission denied\n"]);
        assert!(!f.calls.iter().any(|c| c.starts_with("download")));
    }

    #[test]
    fn download_and_swap_failures_exit_1_with_the_reason() {
        let mut d = Fake::new();
        d.download = Err("checksum mismatch".to_string());
        assert_eq!(run_update(&install(), &mut d), 1);
        assert_eq!(d.err, vec!["download failed: checksum mismatch\n"]);
        assert!(!d.calls.contains(&"swap".to_string()));

        let mut s = Fake::new();
        s.swap = Err("rename failed".to_string());
        assert_eq!(run_update(&install(), &mut s), 1);
        assert_eq!(s.err, vec!["install failed: rename failed\n"]);
        assert!(!s.calls.contains(&"heal".to_string()));
    }

    #[test]
    fn completion_and_editor_extension_failures_are_warnings() {
        let mut f = Fake::new();
        f.completions = Err("read-only".to_string());
        f.editors = Err("timeout".to_string());
        assert_eq!(run_update(&install(), &mut f), 0);
        assert_eq!(
            f.err,
            vec![
                "warning: could not refresh shell completion: read-only\n",
                "warning: could not install the VS Code extension: timeout — \
run 'phantombot acp install vscode' manually.\n",
            ]
        );

        let mut n = Fake::new();
        n.editors = Ok(EditorExtensions {
            ok: false,
            message: "not detected".to_string(),
        });
        assert_eq!(run_update(&install(), &mut n), 0);
        assert!(n.out.contains(&"not detected\n".to_string()));
        assert_eq!(
            n.err,
            vec![
                "warning: could not install the VS Code extension — \
run 'phantombot acp install vscode' manually.\n"
            ]
        );
    }

    #[test]
    fn force_without_restart_does_not_prompt_or_print_the_restart_hint() {
        let mut f = Fake::new();
        f.service_active = true;
        assert_eq!(run_update(&install(), &mut f), 0);
        assert!(!f.calls.contains(&"restart".to_string()));
        assert!(!f.calls.contains(&"confirm_restart".to_string()));
        assert!(!f.out.iter().any(|l| l.starts_with("restart")));
    }

    #[test]
    fn an_interactive_run_prompts_only_when_the_service_is_active() {
        let input = RunUpdateInput {
            check: false,
            force: false,
            restart: false,
        };

        // Not running as a service: no prompt, just the manual command.
        let mut idle = Fake::new();
        idle.service_active = false;
        assert_eq!(run_update(&input, &mut idle), 0);
        assert!(!idle.calls.contains(&"confirm_restart".to_string()));
        assert_eq!(
            idle.out.last().unwrap(),
            "restart with: systemctl --user restart phantombot.service\n"
        );

        // Active service, user says no.
        let mut no = Fake::new();
        no.service_active = true;
        no.confirm_restart = false;
        assert_eq!(run_update(&input, &mut no), 0);
        assert!(no.calls.contains(&"confirm_restart".to_string()));
        assert!(!no.calls.contains(&"restart".to_string()));
        assert_eq!(
            no.out.last().unwrap(),
            "restart with: systemctl --user restart phantombot.service\n"
        );

        // Active service, user says yes.
        let mut yes = Fake::new();
        yes.service_active = true;
        assert_eq!(run_update(&input, &mut yes), 0);
        assert_eq!(yes.out.last().unwrap(), "restarted phantombot.service.\n");
    }

    #[test]
    fn restart_flag_restarts_without_prompting_and_a_failure_prints_the_error() {
        let input = RunUpdateInput {
            check: false,
            force: true,
            restart: true,
        };
        let mut ok = Fake::new();
        assert_eq!(run_update(&input, &mut ok), 0);
        assert_eq!(ok.out.last().unwrap(), "restarted phantombot.service.\n");

        let mut bad = Fake::new();
        bad.restart = Err(Some("Job failed".to_string()));
        assert_eq!(run_update(&input, &mut bad), 0);
        assert_eq!(
            bad.err.last().unwrap(),
            "restart failed: Job failed — run 'systemctl --user restart phantombot.service' manually.\n"
        );

        let mut silent = Fake::new();
        silent.restart = Err(None);
        assert_eq!(run_update(&input, &mut silent), 0);
        assert_eq!(
            silent.err.last().unwrap(),
            "restart failed: unknown — run 'systemctl --user restart phantombot.service' manually.\n"
        );
    }

    #[test]
    fn format_bytes_rounds_like_js_to_fixed_1() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1.0 KB");
        // 1280 / 1024 = 1.25 exactly: JS toFixed(1) rounds the tie up ("1.3"),
        // Rust `{:.1}` would give the half-to-even "1.2".
        assert_eq!(format_bytes(1280), "1.3 KB");
        assert_eq!(format_bytes(1024 * 1024), "1.0 MB");
        assert_eq!(format_bytes(1024 * 1024 + 512 * 1024), "1.5 MB");
        assert_eq!(format_bytes(1500), "1.5 KB");
        // Node ground truth for these exact byte counts.
        assert_eq!(format_bytes(1310720), "1.3 MB");
        assert_eq!(format_bytes(102912), "100.5 KB");
        assert_eq!(format_bytes(3000000), "2.9 MB");
        assert_eq!(format_bytes(104857600), "100.0 MB");
    }

    #[test]
    fn truncate_counts_utf16_code_units() {
        assert_eq!(truncate("short", 5), "short");
        assert_eq!(
            truncate("hello world", 5),
            "hello\n…[release notes truncated]"
        );
        // An emoji is 2 UTF-16 units, so "a😀b" is 4 units: a cut at 2 lands
        // inside the surrogate pair (the lone half becomes U+FFFD), one at 3
        // keeps the whole emoji.
        let split = truncate("a😀b", 2);
        assert_eq!(split, "a\u{FFFD}\n…[release notes truncated]");
        let whole = truncate("a😀b", 3);
        assert_eq!(whole, "a😀\n…[release notes truncated]");
    }

    #[test]
    fn channel_suffix_is_silent_on_stable() {
        let mut r = release();
        assert_eq!(channel_suffix(UpdateChannel::Stable, &r), "");
        assert_eq!(
            channel_suffix(UpdateChannel::Preview, &r),
            " (preview — already promoted)"
        );
        r.prerelease = true;
        assert_eq!(channel_suffix(UpdateChannel::Preview, &r), " (preview)");
    }

    #[test]
    fn the_test_isolation_marker_wins_over_every_resign_switch() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            let pairs = pairs.to_vec();
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| (*v).to_string())
            }
        };
        assert!(!default_resign_enabled(&env(&[(
            "PHANTOMBOT_TEST_ISOLATION_ROOT",
            "/tmp/x"
        )])));
        assert!(!default_resign_enabled(&env(&[
            ("PHANTOMBOT_TEST_ISOLATION_ROOT", "/tmp/x"),
            ("PHANTOMBOT_UPDATE_RESIGN", "1")
        ])));
        assert!(!default_resign_enabled(&env(&[(
            "PHANTOMBOT_UPDATE_RESIGN",
            " off "
        )])));
        assert!(!default_resign_enabled(&env(&[("NODE_ENV", "test")])));
        assert!(default_resign_enabled(&env(&[])));
        assert!(default_resign_enabled(&env(&[("NODE_ENV", "production")])));
        assert!(default_resign_enabled(&env(&[(
            "PHANTOMBOT_UPDATE_RESIGN",
            ""
        )])));
    }

    #[test]
    fn the_apply_outcome_type_is_unchanged_by_this_module() {
        // The swap result is consumed for its Ok/Err only; the alias state
        // inside ApplyOutcome stays the binary module's concern.
        let f = Fake::new();
        assert_eq!(f.platform, "linux");
        let _: Option<ApplyOutcome> = None;
    }

    #[test]
    fn realpath_normalisation_strips_the_windows_verbatim_prefix() {
        // `\\?\C:\Users\x\bin\phantombot.exe` -> plain, like Node realpath.
        assert_eq!(
            normalise_realpath(r"\\?\C:\Users\x\bin\phantombot.exe"),
            r"C:\Users\x\bin\phantombot.exe"
        );
        // UNC keeps its two leading backslashes.
        assert_eq!(
            normalise_realpath(r"\\?\UNC\server\share\bin\phantombot.exe"),
            r"\\server\share\bin\phantombot.exe"
        );
        // POSIX and already-plain Windows paths are untouched.
        assert_eq!(
            normalise_realpath("/opt/phantombot/bin/phantombot"),
            "/opt/phantombot/bin/phantombot"
        );
        assert_eq!(
            normalise_realpath(r"C:\Users\x\bin\phantombot.exe"),
            r"C:\Users\x\bin\phantombot.exe"
        );
    }

    #[test]
    fn basename_trims_trailing_separators_like_node() {
        assert_eq!(js_basename("/usr/bin/phantombot/"), "phantombot");
        assert_eq!(js_basename("/usr/bin/"), "bin");
        assert_eq!(js_basename("/"), "");
        assert_eq!(js_basename("//"), "");
        assert_eq!(js_basename(""), "");
        assert_eq!(
            js_basename(r"C:\Users\x\bin\phantombot.exe"),
            "phantombot.exe"
        );
        assert_eq!(js_basename("C:\\Users\\x\\bin\\"), "bin");
    }
}

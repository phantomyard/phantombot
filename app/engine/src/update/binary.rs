//! Download + SHA256-verify + atomically swap a phantombot binary.
//!
//! Port of `src/lib/binaryUpdate.ts` (R7). The swap is platform-split
//! because the OSes disagree on what you can do to a running executable:
//!
//!   - POSIX (linux/darwin): `rename(2)` OVER the currently-executing binary
//!     is safe. The kernel keeps the running process backed by the original
//!     inode; the new file gets a fresh inode at the same path, and the next
//!     `exec()` of that path picks up the new file.
//!
//!   - Windows: the OS locks a running `.exe` against overwrite AND delete,
//!     so rename-over is impossible. But it does NOT block RENAMING the
//!     running image. So the live `phantombot.exe` is renamed aside to
//!     `phantombot.exe.old`, then the verified new binary is renamed into
//!     the now-free path. The `.old` stays locked until this process exits,
//!     so it cannot be deleted here — the freshly-relaunched process removes
//!     it on startup via [`cleanup_stale_update_artifacts`].
//!
//! SHA256 verification is mandatory — the swap is refused if the downloaded
//! bytes do not match SHA256SUMS. A poisoned mirror or in-flight tamper
//! stops the install instead of running a hostile binary on the host.
//!
//! S-last (`app/PLAN.md`): `phantombot` is a permanent alias of
//! `phantomyard-ai`, and **every update recreates it when missing** —
//! [`apply_update`] calls [`crate::migrate::alias::ensure_alias`] on the
//! swapped binary after the rename commits. When the binary is still called
//! `phantombot` (pre-R9 install) that call is a no-op (`Present`), so the
//! same code serves both layouts.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::migrate::alias::{ensure_alias, AliasError, AliasState};

/// HTTP GET used by [`download_and_verify`]. `Ok((status, body))` is any
/// completed HTTP exchange; `Err` is a transport failure. Tests inject a
/// mock; production uses [`ReqwestFetch`].
pub trait HttpFetch {
    fn get(&self, url: &str) -> Result<(u16, Vec<u8>), String>;
}

/// The real fetcher: reqwest on a current-thread runtime, the same TLS stack
/// the rest of the engine uses.
pub struct ReqwestFetch;

impl HttpFetch for ReqwestFetch {
    fn get(&self, url: &str) -> Result<(u16, Vec<u8>), String> {
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            #[allow(deprecated)]
            let _ = rustls::crypto::ring::default_provider().install_default();
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        rt.block_on(async {
            // GitHub rejects UA-less requests with 403; set one explicitly.
            let client = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(600))
                .user_agent(format!("phantombot/{}", crate::version::VERSION))
                .build()
                .map_err(|e| e.to_string())?;
            let res = client.get(url).send().await.map_err(|e| e.to_string())?;
            let status = res.status().as_u16();
            let body = res.bytes().await.map_err(|e| e.to_string())?;
            Ok((status, body.to_vec()))
        })
    }
}

pub struct DownloadAndVerifyOpts {
    /// URL of the binary asset (`browser_download_url` from the release).
    pub binary_url: String,
    /// URL of the SHA256SUMS file (`browser_download_url` from the release).
    pub checksums_url: String,
    /// The asset name as it appears in SHA256SUMS, e.g. `phantombot-v1.0.43-linux-x64`.
    pub expected_asset_name: String,
    /// Where to write the verified binary. Caller picks; usually
    /// `<exec path>.update.tmp`.
    pub dest_path: PathBuf,
}

/// The verified download: byte count and the sha256 hex that matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadVerified {
    pub bytes: usize,
    pub sha256: String,
}

/// Stream the asset, hash it, and compare against the SHA256SUMS entry for
/// `expected_asset_name`. On any failure (network, missing entry, mismatch)
/// the partial file is removed / never written.
pub fn download_and_verify(opts: &DownloadAndVerifyOpts) -> Result<DownloadVerified, String> {
    download_and_verify_with(opts, &ReqwestFetch)
}

/// [`download_and_verify`] with the fetcher injected (tests).
pub fn download_and_verify_with(
    opts: &DownloadAndVerifyOpts,
    fetch: &dyn HttpFetch,
) -> Result<DownloadVerified, String> {
    // 1. Fetch the SHA256SUMS file first. If the upstream is broken or
    // tampered with, we want to fail before downloading 100MB of binary.
    let (status, checksums) = fetch
        .get(&opts.checksums_url)
        .map_err(|e| format!("network error fetching SHA256SUMS: {e}"))?;
    if !(200..300).contains(&status) {
        return Err(format!("SHA256SUMS download HTTP {status}"));
    }
    let checksums_text = String::from_utf8_lossy(&checksums);
    let expected_sha256 = parse_sha256_sums_line(&checksums_text, &opts.expected_asset_name)
        .ok_or_else(|| format!("SHA256SUMS has no entry for {}", opts.expected_asset_name))?;

    // 2. Download the binary.
    let (status, bytes) = fetch
        .get(&opts.binary_url)
        .map_err(|e| format!("network error fetching binary: {e}"))?;
    if !(200..300).contains(&status) {
        return Err(format!("binary download HTTP {status}"));
    }

    // 3. Verify SHA256.
    let actual_sha256 = sha256_hex(&bytes);
    if actual_sha256 != expected_sha256 {
        return Err(format!(
            "SHA256 mismatch for {}: expected {}, got {}",
            opts.expected_asset_name, expected_sha256, actual_sha256
        ));
    }

    // 4. Write to destPath at mode 0o755 (executable).
    if let Err(e) = write_executable(&opts.dest_path, &bytes) {
        // Defensive cleanup so a partial write does not haunt later runs.
        let _ = fs::remove_file(&opts.dest_path);
        return Err(format!("failed writing {}: {e}", opts.dest_path.display()));
    }

    Ok(DownloadVerified {
        bytes: bytes.len(),
        sha256: actual_sha256,
    })
}

/// Write `bytes` at mode 0o755 (on unix). The mode on create is honoured only
/// for new files, so set it explicitly — a re-run over a stale tmp file must
/// not end up unexecutable.
fn write_executable(dest: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let mut file = fs::File::create(dest)?;
    file.write_all(bytes)?;
    file.flush()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dest, fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Pure parser, kept for tests. SHA256SUMS files are one entry per line,
/// formatted by `sha256sum`: `<hex>  <filename>` (text mode) or
/// `<hex> *<filename>` (binary mode). Returns the lowercased digest when the
/// filename is listed.
pub fn parse_sha256_sums_line(text: &str, filename: &str) -> Option<String> {
    for raw in text.split('\n') {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // ^([0-9a-fA-F]{64})\s+\*?(\S+)\s*$
        let (hex, rest) = match split_sums_line(line) {
            Some(parts) => parts,
            None => continue,
        };
        if rest == filename {
            return Some(hex.to_ascii_lowercase());
        }
    }
    None
}

/// Match `^([0-9a-fA-F]{64})\s+\*?(\S+)$` on an already-trimmed line.
fn split_sums_line(line: &str) -> Option<(&str, &str)> {
    let (hex, rest) = line.split_at_checked(64)?;
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    // At least one whitespace character between the digest and the name.
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let rest = rest.trim_start();
    let rest = rest.strip_prefix('*').unwrap_or(rest);
    if rest.is_empty() || rest.chars().any(char::is_whitespace) {
        return None;
    }
    Some((hex, rest))
}

pub struct ApplyUpdateOpts {
    /// Path of the freshly-downloaded, verified binary (e.g. `<target>.update.tmp`).
    pub temp_path: PathBuf,
    /// Path of the binary to replace (usually the running executable).
    pub target_path: PathBuf,
    /// `process.platform` equivalent; `Some("win32")` picks the
    /// rename-aside swap. Tests override to exercise the Windows path.
    pub proc_platform: Option<String>,
}

/// What the swap changed. `alias` is the S-last `phantombot` alias result:
/// an error there is NOT a failed update — the binary is already swapped —
/// so callers warn and continue. `None` when the binary is not
/// `phantomyard-ai` (a pre-R9 install, where the binary IS the alias path).
pub struct ApplyOutcome {
    pub alias: Option<Result<AliasState, AliasError>>,
}

/// Whether `target` is the alias target (`phantomyard-ai`, `.exe` allowed).
fn is_alias_target(target: &Path) -> bool {
    let name = file_name(target).to_ascii_lowercase();
    let stem = name.strip_suffix(".exe").unwrap_or(&name);
    stem == crate::migrate::alias::TARGET_NAME
}

/// Current process platform in node's naming (`"win32"` on Windows).
pub fn current_platform() -> &'static str {
    if cfg!(windows) {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    }
}

/// Atomic swap:
///   1. Remove any stale `<target>.bak` (defensive).
///   2. Copy `<target>` → `<target>.bak` (transactional safety net).
///   3. rename(temp, target) — atomic on Linux even when target is the
///      running executable.
///   4. On success remove `<target>.bak`.
///   5. Ensure the `phantombot` alias beside the binary (S-last).
pub fn apply_update(opts: &ApplyUpdateOpts) -> Result<ApplyOutcome, String> {
    if !opts.temp_path.exists() {
        return Err(format!("temp file missing: {}", opts.temp_path.display()));
    }
    let proc_platform = opts.proc_platform.as_deref().unwrap_or(current_platform());
    let old_path = if proc_platform == "win32" {
        Some(apply_update_windows(&opts.temp_path, &opts.target_path)?)
    } else {
        apply_update_posix(&opts.temp_path, &opts.target_path)?;
        None
    };
    // S-last: every update recreates the permanent `phantombot` alias
    // when missing / dangling. Never fatal: the new binary is in place.
    // Windows: the hard links still point at the file the swap renamed aside.
    let alias = if is_alias_target(&opts.target_path) {
        Some(alias_after_swap(
            &opts.target_path,
            old_path.as_deref(),
            proc_platform,
        ))
    } else {
        None
    };
    Ok(ApplyOutcome { alias })
}

/// S-last alias refresh after the swap: on Windows re-point the console hard
/// links (`old_path` is the file the swap renamed aside) at the new binary;
/// everywhere else create/repair the `phantombot` symlink as before.
#[cfg(windows)]
fn alias_after_swap(
    target: &Path,
    old_path: Option<&Path>,
    proc_platform: &str,
) -> Result<AliasState, AliasError> {
    match (proc_platform == "win32", old_path) {
        (true, Some(old)) => crate::migrate::alias::relink_after_swap(target, old),
        _ => ensure_alias(target),
    }
}

#[cfg(not(windows))]
fn alias_after_swap(
    target: &Path,
    _old_path: Option<&Path>,
    _proc_platform: &str,
) -> Result<AliasState, AliasError> {
    ensure_alias(target)
}

fn apply_update_posix(temp_path: &Path, target_path: &Path) -> Result<(), String> {
    let backup_path = sibling(target_path, &format!("{}.bak", file_name(target_path)));
    if target_path.exists() {
        // Defensive unlink of any stale backup from a prior install. Best
        // effort: only needs write on the dir, so a foreign-owned backup
        // from an earlier `sudo cp` clears (see TS PR #47's repro).
        let _ = fs::remove_file(&backup_path);
        if let Err(e) = fs::copy(target_path, &backup_path) {
            return Err(format!("failed to back up {}: {e}", target_path.display()));
        }
    }
    if let Err(e) = fs::rename(temp_path, target_path) {
        // Best-effort rollback: if backup exists, restore it.
        if backup_path.exists() {
            let _ = fs::copy(&backup_path, target_path);
        }
        return Err(format!(
            "failed to swap {} → {}: {e}",
            temp_path.display(),
            target_path.display()
        ));
    }
    // rename committed; the .bak is no longer needed. Best effort.
    let _ = fs::remove_file(&backup_path);
    Ok(())
}

/// Windows binary swap: rename the running exe aside, drop the new one in.
/// Never deletes the `.old` — the relaunched process tidies it up. Returns
/// the path the old binary was renamed to (the console hard links still
/// point at that file until [`alias_after_swap`] re-points them).
fn apply_update_windows(temp_path: &Path, target_path: &Path) -> Result<PathBuf, String> {
    let mut old_path = sibling(target_path, &format!("{}.old", file_name(target_path)));
    if old_path.exists() {
        let _ = fs::remove_file(&old_path);
        // Still there → locked by a prior process that has not fully exited.
        // Use a unique name so the update is not blocked; cleanup globs *.old.
        if old_path.exists() {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            old_path = sibling(
                target_path,
                &format!("{}.{stamp}.old", file_name(target_path)),
            );
        }
    }
    if let Err(e) = fs::rename(target_path, &old_path) {
        return Err(format!(
            "failed to move running binary aside ({} → {}): {e}",
            target_path.display(),
            old_path.display()
        ));
    }
    if let Err(e) = fs::rename(temp_path, target_path) {
        // Roll back so the canonical path always holds a working binary.
        let _ = fs::rename(&old_path, target_path);
        return Err(format!(
            "failed to install new binary ({} → {}): {e} (rolled back)",
            temp_path.display(),
            target_path.display()
        ));
    }
    Ok(old_path)
}

/// Remove stale `<binary>.old` artifacts left behind by a Windows
/// self-update. No-op on other platforms (POSIX rename-over leaves nothing).
/// Never fails: a still-locked or unreadable dir is swallowed and retried on
/// the next boot. Returns the basenames removed.
pub fn cleanup_stale_update_artifacts(target_path: &Path, proc_platform: &str) -> Vec<String> {
    if proc_platform != "win32" {
        return Vec::new();
    }
    let dir = parent_of(target_path);
    let base = file_name(target_path);
    let prefix = format!("{base}.");
    let entries = match fs::read_dir(&dir) {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };
    let mut removed = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with(&prefix) || !name.ends_with(".old") {
            continue;
        }
        if fs::remove_file(entry.path()).is_ok() {
            removed.push(name);
        }
    }
    removed
}

/// Quick capability check before downloading anything: can the binary at
/// `target_path` be replaced? Replacing a file by name on Linux needs
/// write+execute on the containing directory, not write on the file.
pub fn check_writable(target_path: &Path) -> Result<(), String> {
    let parent = parent_of(target_path);
    if !dir_writable(&parent) {
        return Err(format!(
            "no write access to {}; re-run with sudo or relocate the binary to a user-writable path",
            parent.display()
        ));
    }
    if fs::metadata(target_path).is_err() {
        return Err(format!(
            "target {} doesn't exist; nothing to update (are you running phantombot from source via bun?)",
            target_path.display()
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn dir_writable(dir: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let Ok(c_path) = CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    unsafe { libc::access(c_path.as_ptr(), libc::W_OK) == 0 }
}

#[cfg(not(unix))]
fn dir_writable(dir: &Path) -> bool {
    fs::metadata(dir)
        .map(|m| !m.permissions().readonly())
        .unwrap_or(false)
}

fn parent_of(path: &Path) -> PathBuf {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn sibling(path: &Path, name: &str) -> PathBuf {
    parent_of(path).join(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn tmpdir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    struct MockFetch {
        routes: HashMap<String, Result<(u16, Vec<u8>), String>>,
        hits: std::cell::RefCell<Vec<String>>,
    }

    impl MockFetch {
        fn new() -> Self {
            MockFetch {
                routes: HashMap::new(),
                hits: std::cell::RefCell::new(Vec::new()),
            }
        }
        fn ok(mut self, url: &str, body: &[u8]) -> Self {
            self.routes.insert(url.into(), Ok((200, body.to_vec())));
            self
        }
        fn status(mut self, url: &str, code: u16, body: &[u8]) -> Self {
            self.routes.insert(url.into(), Ok((code, body.to_vec())));
            self
        }
        fn err(mut self, url: &str, message: &str) -> Self {
            self.routes.insert(url.into(), Err(message.into()));
            self
        }
        fn hits(&self) -> Vec<String> {
            self.hits.borrow().clone()
        }
    }

    impl HttpFetch for MockFetch {
        fn get(&self, url: &str) -> Result<(u16, Vec<u8>), String> {
            self.hits.borrow_mut().push(url.to_string());
            match self.routes.get(url) {
                Some(Ok(v)) => Ok(v.clone()),
                Some(Err(e)) => Err(e.clone()),
                None => Err(format!("no route for {url}")),
            }
        }
    }

    fn sums_for(name: &str, bytes: &[u8]) -> String {
        format!("{}  {name}\n", sha256_hex(bytes))
    }

    // ---- parse_sha256_sums_line -------------------------------------

    #[test]
    fn parses_a_standard_sha256sum_text_mode_line() {
        let hex = "a".repeat(64);
        let text = format!("{hex}  phantombot-v1.0.43-linux-x64\n");
        assert_eq!(
            parse_sha256_sums_line(&text, "phantombot-v1.0.43-linux-x64"),
            Some(hex)
        );
    }

    #[test]
    fn returns_none_for_a_missing_filename() {
        let hex = "b".repeat(64);
        let text = format!("{hex}  phantombot-v1.0.43-linux-x64\n");
        assert_eq!(parse_sha256_sums_line(&text, "other-asset"), None);
    }

    #[test]
    fn accepts_binary_mode_lines_with_an_asterisk_prefix() {
        let hex = "c".repeat(64);
        let text = format!("{hex} *phantombot-v1.0.43-windows-x64.exe\n");
        assert_eq!(
            parse_sha256_sums_line(&text, "phantombot-v1.0.43-windows-x64.exe"),
            Some(hex)
        );
    }

    #[test]
    fn lowercases_the_digest_and_skips_comments_and_blanks() {
        let hex = "ABCDEF".repeat(10) + "ABCD";
        let text = format!("\n# comment\n   \n{hex}  target\n");
        assert_eq!(
            parse_sha256_sums_line(&text, "target"),
            Some(hex.to_ascii_lowercase())
        );
    }

    #[test]
    fn rejects_a_short_or_non_hex_digest() {
        let text = "abc123  target\n";
        assert_eq!(parse_sha256_sums_line(text, "target"), None);
        let text = format!("{}  target\n", "z".repeat(64));
        assert_eq!(parse_sha256_sums_line(&text, "target"), None);
    }

    // ---- download_and_verify ----------------------------------------

    const BIN_URL: &str = "https://example.test/binary";
    const SUMS_URL: &str = "https://example.test/SHA256SUMS";
    const ASSET: &str = "phantombot-v1.0.43-linux-x64";

    fn dl_opts(dir: &tempfile::TempDir) -> DownloadAndVerifyOpts {
        DownloadAndVerifyOpts {
            binary_url: BIN_URL.into(),
            checksums_url: SUMS_URL.into(),
            expected_asset_name: ASSET.into(),
            dest_path: dir.path().join("phantombot.update.tmp"),
        }
    }

    #[test]
    fn happy_path_writes_the_binary_and_returns_the_sha256() {
        let dir = tmpdir();
        let payload = b"new binary bytes";
        let fetch = MockFetch::new()
            .ok(SUMS_URL, sums_for(ASSET, payload).as_bytes())
            .ok(BIN_URL, payload);
        let opts = dl_opts(&dir);
        let ok = download_and_verify_with(&opts, &fetch).unwrap();
        assert_eq!(ok.bytes, payload.len());
        assert_eq!(ok.sha256, sha256_hex(payload));
        assert_eq!(fs::read(&opts.dest_path).unwrap(), payload);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&opts.dest_path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755);
        }
    }

    #[test]
    fn a_checksum_mismatch_leaves_no_file_at_dest() {
        let dir = tmpdir();
        let fetch = MockFetch::new()
            .ok(SUMS_URL, sums_for(ASSET, b"other bytes").as_bytes())
            .ok(BIN_URL, b"new binary bytes");
        let opts = dl_opts(&dir);
        let err = download_and_verify_with(&opts, &fetch).unwrap_err();
        assert!(err.starts_with("SHA256 mismatch for "), "{err}");
        assert!(!opts.dest_path.exists());
    }

    #[test]
    fn a_missing_sums_entry_fails_before_fetching_the_binary() {
        let dir = tmpdir();
        let fetch = MockFetch::new().ok(SUMS_URL, b"");
        let opts = dl_opts(&dir);
        let err = download_and_verify_with(&opts, &fetch).unwrap_err();
        assert_eq!(err, format!("SHA256SUMS has no entry for {ASSET}"));
        assert_eq!(fetch.hits(), vec![SUMS_URL.to_string()]);
    }

    #[test]
    fn a_checksums_download_failure_short_circuits() {
        let dir = tmpdir();
        let fetch = MockFetch::new().err(SUMS_URL, "dns exploded");
        let opts = dl_opts(&dir);
        let err = download_and_verify_with(&opts, &fetch).unwrap_err();
        assert_eq!(err, "network error fetching SHA256SUMS: dns exploded");
        assert_eq!(fetch.hits(), vec![SUMS_URL.to_string()]);
    }

    #[test]
    fn non_2xx_statuses_report_the_http_code() {
        let dir = tmpdir();
        let fetch = MockFetch::new().status(SUMS_URL, 404, b"");
        let opts = dl_opts(&dir);
        assert_eq!(
            download_and_verify_with(&opts, &fetch).unwrap_err(),
            "SHA256SUMS download HTTP 404"
        );
        let payload = b"new binary bytes";
        let fetch = MockFetch::new()
            .ok(SUMS_URL, sums_for(ASSET, payload).as_bytes())
            .status(BIN_URL, 503, b"");
        assert_eq!(
            download_and_verify_with(&opts, &fetch).unwrap_err(),
            "binary download HTTP 503"
        );
    }

    // ---- apply_update -----------------------------------------------

    #[test]
    fn swaps_in_the_new_binary_and_cleans_up_the_bak() {
        let dir = tmpdir();
        let target = dir.path().join("phantomyard-ai");
        let temp = dir.path().join("phantomyard-ai.update.tmp");
        fs::write(&target, b"old").unwrap();
        fs::write(&temp, b"new").unwrap();
        let out = apply_update(&ApplyUpdateOpts {
            temp_path: temp.clone(),
            target_path: target.clone(),
            proc_platform: Some("linux".into()),
        })
        .unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert!(!temp.exists());
        assert!(!dir.path().join("phantomyard-ai.bak").exists());
        #[cfg(unix)]
        assert!(matches!(out.alias, Some(Ok(AliasState::Created))));
        #[cfg(not(unix))]
        let _ = out;
    }

    #[test]
    fn a_missing_temp_file_is_a_clear_error() {
        let dir = tmpdir();
        let target = dir.path().join("phantombot");
        fs::write(&target, b"old").unwrap();
        let err = apply_update(&ApplyUpdateOpts {
            temp_path: dir.path().join("phantombot.update.tmp"),
            target_path: target.clone(),
            proc_platform: Some("linux".into()),
        })
        .err()
        .unwrap();
        assert!(err.starts_with("temp file missing: "), "{err}");
        assert_eq!(fs::read(&target).unwrap(), b"old");
    }

    #[test]
    fn clears_a_stale_readonly_bak_before_backing_up() {
        let dir = tmpdir();
        let target = dir.path().join("phantomyard-ai");
        let temp = dir.path().join("phantomyard-ai.update.tmp");
        let bak = dir.path().join("phantomyard-ai.bak");
        fs::write(&target, b"old").unwrap();
        fs::write(&temp, b"new").unwrap();
        fs::write(&bak, b"stale").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&bak, fs::Permissions::from_mode(0o444)).unwrap();
        }
        apply_update(&ApplyUpdateOpts {
            temp_path: temp,
            target_path: target.clone(),
            proc_platform: Some("linux".into()),
        })
        .unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert!(!bak.exists());
    }

    #[test]
    fn the_alias_hook_creates_phantombot_beside_phantomyard_ai_and_is_idempotent() {
        let dir = tmpdir();
        let target = dir.path().join("phantomyard-ai");
        let temp = dir.path().join("t.tmp");
        fs::write(&target, b"old").unwrap();
        fs::write(&temp, b"new").unwrap();
        let out = apply_update(&ApplyUpdateOpts {
            temp_path: temp,
            target_path: target.clone(),
            proc_platform: Some("linux".into()),
        })
        .unwrap();
        #[cfg(unix)]
        {
            assert_eq!(out.alias.unwrap().unwrap(), AliasState::Created);
            assert!(crate::migrate::alias::is_alias_of(&target));
            let temp2 = dir.path().join("t2.tmp");
            fs::write(&temp2, b"newer").unwrap();
            let out2 = apply_update(&ApplyUpdateOpts {
                temp_path: temp2,
                target_path: target.clone(),
                proc_platform: Some("linux".into()),
            })
            .unwrap();
            assert_eq!(out2.alias.unwrap().unwrap(), AliasState::Present);
        }
        #[cfg(not(unix))]
        let _ = out;
    }

    #[test]
    fn the_alias_hook_is_a_noop_when_the_binary_is_still_named_phantombot() {
        let dir = tmpdir();
        let target = dir.path().join("phantombot");
        let temp = dir.path().join("phantombot.update.tmp");
        fs::write(&target, b"old").unwrap();
        fs::write(&temp, b"new").unwrap();
        let out = apply_update(&ApplyUpdateOpts {
            temp_path: temp,
            target_path: target.clone(),
            proc_platform: Some("linux".into()),
        })
        .unwrap();
        // Pre-R9: the binary IS the `phantombot` path, so the hook is skipped.
        assert!(out.alias.is_none());
    }

    // ---- apply_update on Windows (rename-aside swap) ----------------

    #[test]
    fn windows_swap_moves_the_running_binary_to_old_and_installs_the_new_one() {
        let dir = tmpdir();
        let target = dir.path().join("phantombot.exe");
        let temp = dir.path().join("phantombot.exe.update.tmp");
        fs::write(&target, b"old").unwrap();
        fs::write(&temp, b"new").unwrap();
        apply_update(&ApplyUpdateOpts {
            temp_path: temp.clone(),
            target_path: target.clone(),
            proc_platform: Some("win32".into()),
        })
        .unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert_eq!(
            fs::read(dir.path().join("phantombot.exe.old")).unwrap(),
            b"old"
        );
        assert!(!temp.exists());
    }

    #[test]
    fn windows_swap_does_not_use_the_posix_bak_path() {
        let dir = tmpdir();
        let target = dir.path().join("phantombot.exe");
        let temp = dir.path().join("phantombot.exe.update.tmp");
        fs::write(&target, b"old").unwrap();
        fs::write(&temp, b"new").unwrap();
        apply_update(&ApplyUpdateOpts {
            temp_path: temp,
            target_path: target.clone(),
            proc_platform: Some("win32".into()),
        })
        .unwrap();
        assert!(!dir.path().join("phantombot.exe.bak").exists());
    }

    #[test]
    fn windows_swap_with_a_missing_temp_does_not_touch_target() {
        let dir = tmpdir();
        let target = dir.path().join("phantombot.exe");
        fs::write(&target, b"old").unwrap();
        let err = apply_update(&ApplyUpdateOpts {
            temp_path: dir.path().join("missing.tmp"),
            target_path: target.clone(),
            proc_platform: Some("win32".into()),
        })
        .err()
        .unwrap();
        assert!(err.starts_with("temp file missing: "), "{err}");
        assert_eq!(fs::read(&target).unwrap(), b"old");
    }

    #[cfg(windows)]
    #[test]
    fn windows_swap_of_the_engine_only_build_relinks_the_console_launchers() {
        // The engine-only legacy file after its first run: the installed
        // `phantomyard-ai.exe` with `bin\phantomyard-ai.com` and the
        // `phantombot.com` alias hard-linked to it. A self-update renames the
        // old exe aside and must re-point both console links at the new file.
        let dir = tmpdir();
        let target = dir.path().join("phantomyard-ai.exe");
        let launcher = crate::migrate::alias::console_launcher_path(&target);
        let alias = crate::migrate::alias::alias_path(&target);
        fs::create_dir_all(launcher.parent().unwrap()).unwrap();
        fs::write(&target, b"old").unwrap();
        fs::hard_link(&target, &launcher).unwrap();
        fs::hard_link(&launcher, &alias).unwrap();
        let temp = dir.path().join("phantomyard-ai.exe.update.tmp");
        // A different size from `old`: `same_windows_file` compares size as
        // well as timestamps, and two same-size writes a moment apart can share
        // one, making the stale launcher look like it already links the new
        // file.
        fs::write(&temp, b"new build").unwrap();
        let out = apply_update(&ApplyUpdateOpts {
            temp_path: temp,
            target_path: target.clone(),
            proc_platform: Some("win32".into()),
        })
        .unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new build");
        assert_eq!(fs::read(&launcher).unwrap(), b"new build");
        assert_eq!(fs::read(&alias).unwrap(), b"new build");
        assert_eq!(out.alias.unwrap().unwrap(), AliasState::Repaired);
        assert!(dir.path().join("phantomyard-ai.exe.old").exists());
    }

    // ---- cleanup_stale_update_artifacts -----------------------------

    #[test]
    fn cleanup_removes_old_and_timestamped_old_next_to_the_binary() {
        let dir = tmpdir();
        let target = dir.path().join("phantombot.exe");
        fs::write(&target, b"live").unwrap();
        fs::write(dir.path().join("phantombot.exe.old"), b"1").unwrap();
        fs::write(dir.path().join("phantombot.exe.1700000000000.old"), b"2").unwrap();
        fs::write(dir.path().join("phantombot.exe.bak"), b"3").unwrap();
        fs::write(dir.path().join("other.old"), b"4").unwrap();
        let mut removed = cleanup_stale_update_artifacts(&target, "win32");
        removed.sort();
        assert_eq!(
            removed,
            vec![
                "phantombot.exe.1700000000000.old".to_string(),
                "phantombot.exe.old".to_string()
            ]
        );
        assert!(dir.path().join("phantombot.exe.bak").exists());
        assert!(dir.path().join("other.old").exists());
    }

    #[test]
    fn cleanup_is_a_noop_on_posix_platforms() {
        let dir = tmpdir();
        let target = dir.path().join("phantombot");
        fs::write(&target, b"live").unwrap();
        fs::write(dir.path().join("phantombot.old"), b"1").unwrap();
        assert!(cleanup_stale_update_artifacts(&target, "linux").is_empty());
        assert!(dir.path().join("phantombot.old").exists());
        assert!(cleanup_stale_update_artifacts(&target, "darwin").is_empty());
    }

    // ---- check_writable ---------------------------------------------

    #[test]
    fn check_writable_ok_when_parent_is_writable_and_target_exists() {
        let dir = tmpdir();
        let target = dir.path().join("phantombot");
        fs::write(&target, b"bin").unwrap();
        assert!(check_writable(&target).is_ok());
    }

    #[test]
    fn check_writable_fails_when_target_does_not_exist() {
        let dir = tmpdir();
        let target = dir.path().join("phantombot");
        let err = check_writable(&target).unwrap_err();
        assert!(
            err.starts_with(&format!("target {}", target.display())),
            "{err}"
        );
        assert!(err.contains("doesn't exist; nothing to update"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn check_writable_fails_on_a_readonly_parent_dir() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tmpdir();
        let target = dir.path().join("phantombot");
        fs::write(&target, b"bin").unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o555)).unwrap();
        let result = check_writable(&target);
        // Root ignores directory permissions; only assert when unprivileged.
        if unsafe { libc::geteuid() } != 0 {
            let err = result.unwrap_err();
            assert!(err.starts_with("no write access to "), "{err}");
        }
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
    }
}

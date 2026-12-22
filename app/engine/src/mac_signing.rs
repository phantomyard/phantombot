//! macOS stable code-signing for the self-updating phantombot binary
//! (`src/lib/macSigning.ts`).
//!
//! On macOS, TCC pins every permission grant to the exact code-signing
//! identity of the binary that was granted, and the binary auto-updates
//! itself — a fresh ad-hoc cdhash on each update means macOS re-prompts for
//! every protected resource forever. A stable self-signed identity in a
//! dedicated throwaway keychain (password generated here, stored in the
//! vault) keeps the designated requirement constant across updates.
//!
//! Every mutating operation is transactional: `fix_signing` backs the binary
//! up, and rolls back everything THIS call created on any failure (keychain,
//! search-list entry, vault password, binary bytes). External commands run
//! under a timeout and go through the injectable [`CommandRunner`] so the
//! logic is testable from Linux CI without a Mac.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Common Name of the self-signed code-signing certificate.
pub const SIGNING_CERT_CN: &str = "phantombot-codesign";

/// `--identifier` handed to codesign.
pub const SIGNING_BUNDLE_ID: &str = "dev.phantombot";

/// Basename of the dedicated signing keychain (never the login keychain).
pub const SIGNING_KEYCHAIN_BASENAME: &str = "phantombot-signing.keychain";

/// Vault key under which the generated keychain password is stored.
pub const SIGNING_PASSWORD_VAULT_KEY: &str = "MACOS_SIGNING_KEYCHAIN_PASSWORD";

/// macOS's system OpenSSL (LibreSSL). Pinned: a PATH-resolved Homebrew
/// OpenSSL 3.x writes a PKCS#12 that Apple's `security import` rejects.
pub const OPENSSL_BIN: &str = "/usr/bin/openssl";

/// Default per-command timeout (codesign/security are fast; a stall is a bug).
pub const DEFAULT_TIMEOUT_MS: u64 = 60_000;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CommandResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

impl CommandResult {
    pub fn ok() -> Self {
        CommandResult::default()
    }

    pub fn failed(exit_code: i32, stderr: &str) -> Self {
        CommandResult {
            exit_code,
            stdout: String::new(),
            stderr: stderr.to_string(),
            timed_out: false,
        }
    }
}

/// Injectable runner so tests drive the signing flow without a Mac.
pub trait CommandRunner {
    fn run(&mut self, cmd: &str, args: &[&str], timeout_ms: Option<u64>) -> CommandResult;
}

/// Production runner: spawn with piped stdio and a hard timeout. Never
/// panics — a spawn failure surfaces as exit 127 like the Bun version's
/// catch arm.
pub struct ProcessCommandRunner;

impl CommandRunner for ProcessCommandRunner {
    fn run(&mut self, cmd: &str, args: &[&str], timeout_ms: Option<u64>) -> CommandResult {
        use std::io::Read;
        use std::process::{Command, Stdio};

        let timeout = Duration::from_millis(timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS));
        let mut child = match Command::new(cmd)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                return CommandResult {
                    exit_code: 127,
                    stdout: String::new(),
                    stderr: e.to_string(),
                    timed_out: false,
                }
            }
        };
        let mut out_pipe = child.stdout.take();
        let mut err_pipe = child.stderr.take();
        let out_reader = std::thread::spawn(move || {
            let mut s = String::new();
            if let Some(p) = out_pipe.as_mut() {
                let _ = p.read_to_string(&mut s);
            }
            s
        });
        let err_reader = std::thread::spawn(move || {
            let mut s = String::new();
            if let Some(p) = err_pipe.as_mut() {
                let _ = p.read_to_string(&mut s);
            }
            s
        });
        let deadline = Instant::now() + timeout;
        let mut timed_out = false;
        let exit_code = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status.code().unwrap_or(-1),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        timed_out = true;
                        break -1;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break -1,
            }
        };
        let stdout = out_reader.join().unwrap_or_default();
        let stderr = err_reader.join().unwrap_or_default();
        CommandResult {
            exit_code,
            stdout,
            stderr,
            timed_out,
        }
    }
}

/// Minimal slice of the vault this module needs.
pub trait SigningSecretStore {
    fn get(&self, name: &str) -> Option<String>;
    fn set(&mut self, name: &str, value: &str);
    fn unset(&mut self, name: &str);
}

impl SigningSecretStore for crate::vault::store::Vault {
    fn get(&self, name: &str) -> Option<String> {
        match crate::vault::store::Vault::get(self, name) {
            Ok(Some(Ok(v))) => Some(v),
            _ => None,
        }
    }
    fn set(&mut self, name: &str, value: &str) {
        let _ = crate::vault::store::Vault::set(self, name, value);
    }
    fn unset(&mut self, name: &str) {
        let _ = crate::vault::store::Vault::unset(self, name);
    }
}

/// Absolute path of the dedicated signing keychain for the given home dir.
pub fn signing_keychain_path(home: &Path) -> PathBuf {
    home.join("Library")
        .join("Keychains")
        .join(SIGNING_KEYCHAIN_BASENAME)
}

/// True when the stable signing identity already exists: the dedicated
/// keychain holds our code-signing certificate.
pub fn is_signing_configured(runner: &mut dyn CommandRunner, keychain_path: &str) -> bool {
    runner
        .run(
            "security",
            &["find-certificate", "-c", SIGNING_CERT_CN, keychain_path],
            None,
        )
        .exit_code
        == 0
}

/// Parse `security list-keychains` output into bare paths: each line is a
/// whitespace-indented, double-quoted path — strip both.
pub fn parse_keychain_search_list(stdout: &str) -> Vec<String> {
    stdout
        .split('\n')
        .map(crate::js::trim)
        .filter(|l| !l.is_empty())
        .map(strip_surrounding_quotes)
        .collect()
}

fn strip_surrounding_quotes(line: &str) -> String {
    if line.len() >= 2 && line.starts_with('"') && line.ends_with('"') {
        line[1..line.len() - 1].to_string()
    } else {
        line.to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchListResult {
    /// Already on the list — nothing changed.
    Unchanged,
    /// Appended; carries the prior list so a failed run can restore it.
    Added {
        prior_list: Vec<String>,
    },
    Failed {
        failed_step: &'static str,
    },
}

/// Ensure the dedicated signing keychain is on the USER keychain search list
/// so `codesign --sign <name>` can resolve the identity. Idempotent; matching
/// tolerates macOS's `-db` suffix.
pub fn ensure_keychain_in_search_list<F>(run: &mut F, keychain_path: &str) -> SearchListResult
where
    F: FnMut(&str, &[&str]) -> CommandResult,
{
    let read = run("security", &["list-keychains", "-d", "user"]);
    if read.exit_code != 0 {
        return SearchListResult::Failed {
            failed_step: "list-keychains-read",
        };
    }
    let prior_list = parse_keychain_search_list(&read.stdout);
    fn norm(p: &str) -> &str {
        p.strip_suffix("-db").unwrap_or(p)
    }
    let target = norm(keychain_path);
    if prior_list.iter().any(|p| norm(p) == target) {
        return SearchListResult::Unchanged;
    }
    let mut args: Vec<&str> = vec!["list-keychains", "-d", "user", "-s"];
    for p in &prior_list {
        args.push(p.as_str());
    }
    args.push(keychain_path);
    let set = run("security", &args);
    if set.exit_code != 0 {
        return SearchListResult::Failed {
            failed_step: "list-keychains-set",
        };
    }
    SearchListResult::Added { prior_list }
}

pub struct FixSigningOptions<'a> {
    pub runner: &'a mut dyn CommandRunner,
    pub vault: &'a mut dyn SigningSecretStore,
    pub bin_path: PathBuf,
    pub home: Option<PathBuf>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FixSigningResult {
    pub ok: bool,
    /// Human-readable summary, safe to print (no secrets).
    pub message: String,
    /// Set on failure: the concrete step that failed.
    pub failed_step: Option<&'static str>,
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn first_line(s: &str) -> String {
    s.split('\n')
        .find(|l| !crate::js::trim(l).is_empty())
        .map(crate::js::trim)
        .unwrap_or("")
        .to_string()
}

/// Create a directory owned by the current user only (`0700`), matching
/// `mkdtemp(3)` — the workdir holds the signing key while the identity is
/// built, so other local users must not be able to read it.
#[cfg(unix)]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().mode(0o700).create(dir)
}

#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir(dir)
}

/// Create a unique `phantombot-signing-XXXXXX` dir under the system temp dir
/// (the `mkdtemp` equivalent).
fn create_workdir() -> Option<PathBuf> {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let base = std::env::temp_dir();
    for _ in 0..16 {
        let raw: [u8; 6] = rand::random();
        let suffix: String = raw
            .iter()
            .map(|b| ALPHABET[*b as usize % ALPHABET.len()] as char)
            .collect();
        let dir = base.join(format!("phantombot-signing-{suffix}"));
        match create_private_dir(&dir) {
            Ok(()) => return Some(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

struct CreatedIdentity {
    ok: bool,
    failed_step: &'static str,
    keychain_created: bool,
}

impl CreatedIdentity {
    fn failed(failed_step: &'static str, keychain_created: bool) -> Self {
        CreatedIdentity {
            ok: false,
            failed_step,
            keychain_created,
        }
    }
}

/// Create the dedicated keychain and a self-signed code-signing certificate
/// inside it, with the key ACL + partition list set so codesign never
/// prompts.
fn create_signing_identity<F>(
    run: &mut F,
    keychain_path: &str,
    password: &str,
) -> Result<CreatedIdentity, String>
where
    F: FnMut(&str, &[&str]) -> CommandResult,
{
    // Fresh keychain; deleting first keeps create idempotent when a stale,
    // cert-less keychain was left around.
    run("security", &["delete-keychain", keychain_path]);
    let create = run(
        "security",
        &["create-keychain", "-p", password, keychain_path],
    );
    if create.exit_code != 0 {
        return Ok(CreatedIdentity::failed("create-keychain", false));
    }
    // From here on the keychain exists on disk — every exit path reports it
    // as created so rollback tears down the partial keychain.
    let keychain_created = true;

    // No auto-lock / no lock-on-sleep so a long-lived service can re-sign.
    run("security", &["set-keychain-settings", keychain_path]);
    let unlock = run(
        "security",
        &["unlock-keychain", "-p", password, keychain_path],
    );
    if unlock.exit_code != 0 {
        return Ok(CreatedIdentity::failed("unlock-keychain", keychain_created));
    }

    let workdir = create_workdir().ok_or_else(|| "mkdtemp failed".to_string())?;
    let key_pem = workdir.join("key.pem");
    let cert_pem = workdir.join("cert.pem");
    let p12 = workdir.join("identity.p12");
    let key_pem = key_pem.to_string_lossy().into_owned();
    let cert_pem = cert_pem.to_string_lossy().into_owned();
    let p12 = p12.to_string_lossy().into_owned();
    let subject = format!("/CN={SIGNING_CERT_CN}");
    let passout = format!("pass:{password}");

    let result = (|| -> CreatedIdentity {
        let req = run(
            OPENSSL_BIN,
            &[
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-keyout",
                &key_pem,
                "-out",
                &cert_pem,
                "-days",
                "3650",
                "-nodes",
                "-subj",
                &subject,
                "-addext",
                "basicConstraints=critical,CA:false",
                "-addext",
                "keyUsage=critical,digitalSignature",
                "-addext",
                "extendedKeyUsage=critical,codeSigning",
            ],
        );
        if req.exit_code != 0 {
            return CreatedIdentity::failed("openssl-req", keychain_created);
        }

        let pk = run(
            OPENSSL_BIN,
            &[
                "pkcs12",
                "-export",
                "-inkey",
                &key_pem,
                "-in",
                &cert_pem,
                "-out",
                &p12,
                "-passout",
                &passout,
                "-name",
                SIGNING_CERT_CN,
            ],
        );
        if pk.exit_code != 0 {
            return CreatedIdentity::failed("openssl-pkcs12", keychain_created);
        }

        // Import, granting codesign non-prompting access to the private key.
        let imp = run(
            "security",
            &[
                "import",
                &p12,
                "-k",
                keychain_path,
                "-P",
                password,
                "-T",
                "/usr/bin/codesign",
                "-A",
            ],
        );
        if imp.exit_code != 0 {
            return CreatedIdentity::failed("import", keychain_created);
        }

        // Partition list is the crucial headless step: without it the first
        // codesign pops a keychain dialog that hangs a service.
        let part = run(
            "security",
            &[
                "set-key-partition-list",
                "-S",
                "apple-tool:,apple:,codesign:",
                "-s",
                "-k",
                password,
                keychain_path,
            ],
        );
        if part.exit_code != 0 {
            return CreatedIdentity::failed("set-key-partition-list", keychain_created);
        }

        CreatedIdentity {
            ok: true,
            failed_step: "",
            keychain_created,
        }
    })();
    // Scrub the private key material regardless of outcome.
    let _ = std::fs::remove_dir_all(&workdir);
    Ok(result)
}

fn verify_signed_binary<F>(run: &mut F, bin_path: &str) -> Result<(), &'static str>
where
    F: FnMut(&str, &[&str]) -> CommandResult,
{
    let verify = run("codesign", &["--verify", "--strict", bin_path]);
    if verify.exit_code != 0 {
        return Err("codesign-verify");
    }
    // Exec check: a valid signature on a binary that won't run is useless.
    let exec = run(bin_path, &["--version"]);
    if exec.exit_code != 0 {
        return Err("exec-check");
    }
    Ok(())
}

/// Create the stable signing identity (if absent) and sign `bin_path` with
/// it. Transactional: on any failure restores the binary and — if THIS call
/// created the keychain/cert — tears both down and clears the vault password.
/// Never touches the login keychain.
pub fn fix_signing(opts: FixSigningOptions) -> FixSigningResult {
    let home = opts.home.unwrap_or_else(crate::paths::home);
    let timeout_ms = opts.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS);
    let keychain_path = signing_keychain_path(&home);
    let kc = keychain_path.to_string_lossy().into_owned();
    let bin_path = opts.bin_path;
    let bin_str = bin_path.to_string_lossy().into_owned();
    let backup_path = {
        let mut p = bin_path.as_os_str().to_os_string();
        p.push(".presign.bak");
        PathBuf::from(p)
    };
    let vault = opts.vault;
    let runner = opts.runner;

    let already_configured = is_signing_configured(runner, &kc);
    let mut run = |cmd: &str, args: &[&str]| runner.run(cmd, args, Some(timeout_ms));

    // Track what THIS invocation creates, so rollback only tears down our own
    // work and never a keychain a prior successful run established.
    let mut created_keychain = false;
    let mut wrote_vault_password = false;
    let mut backed_up = false;
    let mut prior_search_list: Option<Vec<String>> = None;

    fn rollback(
        state: &RollbackState,
        bin_path: &Path,
        backup_path: &Path,
        keychain_path: &str,
        vault: &mut dyn SigningSecretStore,
        run: &mut dyn FnMut(&str, &[&str]) -> CommandResult,
    ) {
        // Restore the binary first — the thing that must never end up broken.
        if state.backed_up {
            let _ = std::fs::copy(backup_path, bin_path);
        }
        // Restore the user keychain search list before deleting the keychain.
        if let Some(prior) = &state.prior_search_list {
            let mut args: Vec<&str> = vec!["list-keychains", "-d", "user", "-s"];
            for p in prior {
                args.push(p.as_str());
            }
            run("security", &args);
        }
        // Only tear down keychain/cert + vault password if we created them.
        if state.created_keychain {
            run("security", &["delete-keychain", keychain_path]);
        }
        if state.wrote_vault_password && !state.already_configured {
            vault.unset(SIGNING_PASSWORD_VAULT_KEY);
        }
    }
    struct RollbackState {
        backed_up: bool,
        created_keychain: bool,
        wrote_vault_password: bool,
        already_configured: bool,
        prior_search_list: Option<Vec<String>>,
    }
    let snapshot = |backed_up: bool,
                    created_keychain: bool,
                    wrote_vault_password: bool,
                    prior_search_list: &Option<Vec<String>>| RollbackState {
        backed_up,
        created_keychain,
        wrote_vault_password,
        already_configured,
        prior_search_list: prior_search_list.clone(),
    };

    let mut password = vault
        .get(SIGNING_PASSWORD_VAULT_KEY)
        .filter(|p| !p.is_empty());
    if password.is_none() {
        let raw: [u8; 24] = rand::random();
        let pw = hex(&raw);
        vault.set(SIGNING_PASSWORD_VAULT_KEY, &pw);
        wrote_vault_password = true;
        password = Some(pw);
    }
    let password = password.unwrap();

    if !already_configured {
        match create_signing_identity(&mut run, &kc, &password) {
            Ok(created) => {
                created_keychain = created.keychain_created;
                if !created.ok {
                    let step = created.failed_step;
                    let state = snapshot(
                        backed_up,
                        created_keychain,
                        wrote_vault_password,
                        &prior_search_list,
                    );
                    rollback(&state, &bin_path, &backup_path, &kc, vault, &mut run);
                    return FixSigningResult {
                        ok: false,
                        message: format!(
                            "Couldn't create the signing identity ({step}). No changes were \
                             left behind — phantombot still works exactly as before."
                        ),
                        failed_step: Some(step),
                    };
                }
            }
            Err(e) => {
                // Unexpected internal error while creating the identity — the
                // catch-all in TypeScript: roll back to the last known state.
                let state = snapshot(
                    backed_up,
                    created_keychain,
                    wrote_vault_password,
                    &prior_search_list,
                );
                rollback(&state, &bin_path, &backup_path, &kc, vault, &mut run);
                return FixSigningResult {
                    ok: false,
                    message: format!(
                        "Unexpected error while fixing signing: {e}. Rolled back — \
                         phantombot still works as before."
                    ),
                    failed_step: Some("unexpected"),
                };
            }
        }
    } else {
        // Keychain exists from a prior run — just make sure it's unlocked.
        run("security", &["unlock-keychain", "-p", &password, &kc]);
    }

    // 3. Make the identity resolvable by codesign.
    let search_list = ensure_keychain_in_search_list(&mut run, &kc);
    match search_list {
        SearchListResult::Failed { failed_step } => {
            let state = snapshot(
                backed_up,
                created_keychain,
                wrote_vault_password,
                &prior_search_list,
            );
            rollback(&state, &bin_path, &backup_path, &kc, vault, &mut run);
            return FixSigningResult {
                ok: false,
                message: format!(
                    "Couldn't register the signing keychain ({failed_step}). Rolled back — \
                     phantombot still works as before."
                ),
                failed_step: Some(failed_step),
            };
        }
        SearchListResult::Added { prior_list } => prior_search_list = Some(prior_list),
        SearchListResult::Unchanged => {}
    }

    // 4. Back up the binary, then sign it.
    if let Err(e) = std::fs::copy(&bin_path, &backup_path) {
        let state = snapshot(
            backed_up,
            created_keychain,
            wrote_vault_password,
            &prior_search_list,
        );
        rollback(&state, &bin_path, &backup_path, &kc, vault, &mut run);
        return FixSigningResult {
            ok: false,
            message: format!(
                "Unexpected error while fixing signing: {e}. Rolled back — phantombot \
                 still works as before."
            ),
            failed_step: Some("unexpected"),
        };
    }
    backed_up = true;

    let sign = run(
        "codesign",
        &[
            "--force",
            "--sign",
            SIGNING_CERT_CN,
            "--identifier",
            SIGNING_BUNDLE_ID,
            "--keychain",
            &kc,
            "--timestamp=none",
            &bin_str,
        ],
    );
    if sign.exit_code != 0 {
        let timed_out = if sign.timed_out { " (timed out)" } else { "" };
        let line = first_line(&sign.stderr);
        let state = snapshot(
            backed_up,
            created_keychain,
            wrote_vault_password,
            &prior_search_list,
        );
        rollback(&state, &bin_path, &backup_path, &kc, vault, &mut run);
        return FixSigningResult {
            ok: false,
            message: format!(
                "codesign failed{timed_out}: {line}. Rolled back — phantombot still \
                 works as before."
            ),
            failed_step: Some("codesign"),
        };
    }

    // 5. Verify: signature is valid AND the binary still executes.
    if let Err(failed_step) = verify_signed_binary(&mut run, &bin_str) {
        let state = snapshot(
            backed_up,
            created_keychain,
            wrote_vault_password,
            &prior_search_list,
        );
        rollback(&state, &bin_path, &backup_path, &kc, vault, &mut run);
        return FixSigningResult {
            ok: false,
            message: format!(
                "Signature verification failed ({failed_step}). Rolled back — phantombot \
                 still works as before."
            ),
            failed_step: Some(failed_step),
        };
    }

    // Success — drop the now-redundant backup.
    let _ = std::fs::remove_file(&backup_path);
    FixSigningResult {
        ok: true,
        message: "Stable code-signing identity installed and applied. Grant Full Disk \
                  Access once in System Settings → Privacy & Security and macOS will \
                  never nag again, across every future update."
            .to_string(),
        failed_step: None,
    }
}

pub struct ResignAfterUpdateOptions<'a> {
    pub runner: &'a mut dyn CommandRunner,
    pub vault: &'a mut dyn SigningSecretStore,
    pub bin_path: PathBuf,
    pub home: Option<PathBuf>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResignAfterUpdateResult {
    Resigned,
    Failed { reason: String },
}

/// Automatic re-sign after a binary swap, for the /update path — runs for
/// EVERYONE on macOS, with no opt-in. A thin adapter over [`fix_signing`];
/// best-effort and never throws, leaving a working binary on any failure.
pub fn resign_after_update(opts: ResignAfterUpdateOptions) -> ResignAfterUpdateResult {
    let res = fix_signing(FixSigningOptions {
        runner: opts.runner,
        vault: opts.vault,
        bin_path: opts.bin_path,
        home: opts.home,
        timeout_ms: opts.timeout_ms,
    });
    if res.ok {
        ResignAfterUpdateResult::Resigned
    } else {
        ResignAfterUpdateResult::Failed {
            reason: res.message,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    struct FakeVault {
        store: BTreeMap<String, String>,
    }

    impl FakeVault {
        fn new(seed: &[(&str, &str)]) -> Self {
            FakeVault {
                store: seed
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            }
        }
    }

    impl SigningSecretStore for FakeVault {
        fn get(&self, name: &str) -> Option<String> {
            self.store.get(name).cloned()
        }
        fn set(&mut self, name: &str, value: &str) {
            self.store.insert(name.to_string(), value.to_string());
        }
        fn unset(&mut self, name: &str) {
            self.store.remove(name);
        }
    }

    /// Overrides keyed `"cmd firstArg"` then `"cmd"`; unmatched calls exit 0.
    struct FakeRunner {
        overrides: Vec<(String, CommandResult)>,
        calls: Vec<(String, Vec<String>)>,
    }

    impl FakeRunner {
        fn new(overrides: &[(&str, CommandResult)]) -> Self {
            FakeRunner {
                overrides: overrides
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.clone()))
                    .collect(),
                calls: Vec::new(),
            }
        }
        fn keys(&self) -> Vec<String> {
            self.calls
                .iter()
                .map(|(c, a)| format!("{c} {}", a.first().map(|s| s.as_str()).unwrap_or("")))
                .collect()
        }
    }

    impl CommandRunner for FakeRunner {
        fn run(&mut self, cmd: &str, args: &[&str], _timeout_ms: Option<u64>) -> CommandResult {
            self.calls.push((
                cmd.to_string(),
                args.iter().map(|s| s.to_string()).collect(),
            ));
            let specific = format!("{cmd} {}", args.first().copied().unwrap_or(""));
            let o = self
                .overrides
                .iter()
                .find(|(k, _)| *k == specific)
                .or_else(|| self.overrides.iter().find(|(k, _)| *k == cmd));
            o.map(|(_, r)| r.clone()).unwrap_or_default()
        }
    }

    fn temp_binary() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let bin_path = home.join("phantombot");
        std::fs::write(&bin_path, "ORIGINAL-BINARY").unwrap();
        (dir, home, bin_path)
    }

    #[test]
    fn is_signing_configured_reflects_find_certificate() {
        let mut runner = FakeRunner::new(&[(
            "security find-certificate",
            CommandResult {
                exit_code: 0,
                ..Default::default()
            },
        )]);
        assert!(is_signing_configured(&mut runner, "/x/keychain"));
        let mut runner = FakeRunner::new(&[(
            "security find-certificate",
            CommandResult {
                exit_code: 1,
                ..Default::default()
            },
        )]);
        assert!(!is_signing_configured(&mut runner, "/x/keychain"));
    }

    #[test]
    fn fix_signing_happy_path_creates_signs_verifies_and_persists_password() {
        let (_dir, home, bin_path) = temp_binary();
        let mut runner =
            FakeRunner::new(&[("security find-certificate", CommandResult::failed(1, ""))]);
        let mut vault = FakeVault::new(&[]);
        let r = fix_signing(FixSigningOptions {
            runner: &mut runner,
            vault: &mut vault,
            bin_path: bin_path.clone(),
            home: Some(home),
            timeout_ms: None,
        });
        assert!(r.ok, "{}", r.message);
        let keys = runner.keys();
        assert!(keys.contains(&"security create-keychain".to_string()));
        assert!(keys.contains(&format!("{OPENSSL_BIN} req")));
        assert!(keys.contains(&"security set-key-partition-list".to_string()));
        assert!(keys.contains(&"security list-keychains".to_string()));
        assert!(keys.contains(&"codesign --force".to_string()));
        assert!(keys.contains(&"codesign --verify".to_string()));
        assert!(vault
            .store
            .get(SIGNING_PASSWORD_VAULT_KEY)
            .map(|v| !v.is_empty())
            .unwrap_or(false));
        let backup = PathBuf::from(format!("{}.presign.bak", bin_path.display()));
        assert!(!backup.exists());
    }

    #[test]
    fn openssl_is_pinned_to_the_system_binary() {
        let (_dir, home, bin_path) = temp_binary();
        let mut runner =
            FakeRunner::new(&[("security find-certificate", CommandResult::failed(1, ""))]);
        let mut vault = FakeVault::new(&[]);
        let _ = fix_signing(FixSigningOptions {
            runner: &mut runner,
            vault: &mut vault,
            bin_path,
            home: Some(home),
            timeout_ms: None,
        });
        let openssl_calls: Vec<_> = runner
            .calls
            .iter()
            .filter(|(_, a)| {
                a.first()
                    .map(|s| s == "req" || s == "pkcs12")
                    .unwrap_or(false)
            })
            .collect();
        let first_args: Vec<&str> = openssl_calls.iter().map(|(_, a)| a[0].as_str()).collect();
        assert_eq!(first_args, vec!["req", "pkcs12"]);
        for (cmd, _) in &openssl_calls {
            assert_eq!(cmd, OPENSSL_BIN);
        }
        assert!(!runner.calls.iter().any(|(c, _)| c == "openssl"));
    }

    #[test]
    fn rollback_on_codesign_failure_tears_down_what_this_run_created() {
        let (_dir, home, bin_path) = temp_binary();
        let mut runner = FakeRunner::new(&[
            ("security find-certificate", CommandResult::failed(1, "")),
            (
                "codesign --force",
                CommandResult::failed(1, "the code signing subsystem barfed"),
            ),
        ]);
        let mut vault = FakeVault::new(&[]);
        let r = fix_signing(FixSigningOptions {
            runner: &mut runner,
            vault: &mut vault,
            bin_path: bin_path.clone(),
            home: Some(home),
            timeout_ms: None,
        });
        assert!(!r.ok);
        assert_eq!(r.failed_step, Some("codesign"));
        let keys = runner.keys();
        assert!(
            keys.iter()
                .filter(|k| *k == "security delete-keychain")
                .count()
                >= 1
        );
        assert!(!vault.store.contains_key(SIGNING_PASSWORD_VAULT_KEY));
        assert_eq!(
            std::fs::read_to_string(&bin_path).unwrap(),
            "ORIGINAL-BINARY"
        );
    }

    #[test]
    fn rollback_on_post_create_step_failure_tears_down_partial_keychain() {
        let (_dir, home, bin_path) = temp_binary();
        let mut runner = FakeRunner::new(&[
            ("security find-certificate", CommandResult::failed(1, "")),
            (
                "security set-key-partition-list",
                CommandResult::failed(1, "partition boom"),
            ),
        ]);
        let mut vault = FakeVault::new(&[]);
        let r = fix_signing(FixSigningOptions {
            runner: &mut runner,
            vault: &mut vault,
            bin_path: bin_path.clone(),
            home: Some(home),
            timeout_ms: None,
        });
        assert!(!r.ok);
        assert_eq!(r.failed_step, Some("set-key-partition-list"));
        let keys = runner.keys();
        assert!(
            keys.iter()
                .filter(|k| *k == "security delete-keychain")
                .count()
                >= 2
        );
        assert!(!vault.store.contains_key(SIGNING_PASSWORD_VAULT_KEY));
        assert_eq!(
            std::fs::read_to_string(&bin_path).unwrap(),
            "ORIGINAL-BINARY"
        );
    }

    #[test]
    fn resign_of_preexisting_identity_does_not_tear_down_the_keychain() {
        let (_dir, home, bin_path) = temp_binary();
        let mut runner = FakeRunner::new(&[
            ("security find-certificate", CommandResult::ok()),
            ("codesign --force", CommandResult::failed(1, "nope")),
        ]);
        let mut vault = FakeVault::new(&[(SIGNING_PASSWORD_VAULT_KEY, "existing-pw")]);
        let r = fix_signing(FixSigningOptions {
            runner: &mut runner,
            vault: &mut vault,
            bin_path: bin_path.clone(),
            home: Some(home),
            timeout_ms: None,
        });
        assert!(!r.ok);
        let keys = runner.keys();
        assert!(!keys.contains(&"security create-keychain".to_string()));
        assert!(!keys.contains(&"security delete-keychain".to_string()));
        assert_eq!(
            vault
                .store
                .get(SIGNING_PASSWORD_VAULT_KEY)
                .map(|s| s.as_str()),
            Some("existing-pw")
        );
        assert_eq!(
            std::fs::read_to_string(&bin_path).unwrap(),
            "ORIGINAL-BINARY"
        );
    }

    #[test]
    fn rollback_restores_prior_keychain_search_list() {
        let (_dir, home, bin_path) = temp_binary();
        let prior = "/Users/x/Library/Keychains/login.keychain-db";
        let mut runner = FakeRunner::new(&[
            ("security find-certificate", CommandResult::failed(1, "")),
            (
                "security list-keychains",
                CommandResult {
                    stdout: format!("    \"{prior}\"\n"),
                    ..Default::default()
                },
            ),
            ("codesign --force", CommandResult::failed(1, "nope")),
        ]);
        let mut vault = FakeVault::new(&[]);
        let r = fix_signing(FixSigningOptions {
            runner: &mut runner,
            vault: &mut vault,
            bin_path,
            home: Some(home),
            timeout_ms: None,
        });
        assert!(!r.ok);
        assert_eq!(r.failed_step, Some("codesign"));
        let set_calls: Vec<&Vec<String>> = runner
            .calls
            .iter()
            .filter(|(c, a)| c == "security" && a.iter().any(|x| x == "-s"))
            .map(|(_, a)| a)
            .collect();
        assert_eq!(
            set_calls.last().unwrap().as_slice(),
            ["list-keychains", "-d", "user", "-s", prior]
        );
    }

    #[test]
    fn rollback_on_failed_exec_check_after_signing() {
        let (_dir, home, bin_path) = temp_binary();
        let exec_key = format!("{} --version", bin_path.display());
        let mut runner = FakeRunner::new(&[
            ("security find-certificate", CommandResult::failed(1, "")),
            (&exec_key, CommandResult::failed(1, "")),
        ]);
        let mut vault = FakeVault::new(&[]);
        let r = fix_signing(FixSigningOptions {
            runner: &mut runner,
            vault: &mut vault,
            bin_path: bin_path.clone(),
            home: Some(home),
            timeout_ms: None,
        });
        assert!(!r.ok);
        assert_eq!(r.failed_step, Some("exec-check"));
        assert!(!vault.store.contains_key(SIGNING_PASSWORD_VAULT_KEY));
        assert_eq!(
            std::fs::read_to_string(&bin_path).unwrap(),
            "ORIGINAL-BINARY"
        );
    }

    #[test]
    fn parse_keychain_search_list_strips_indent_and_quotes() {
        let out = "    \"/Users/x/Library/Keychains/login.keychain-db\"\n    \"/Library/Keychains/System.keychain\"\n";
        assert_eq!(
            parse_keychain_search_list(out),
            vec![
                "/Users/x/Library/Keychains/login.keychain-db",
                "/Library/Keychains/System.keychain"
            ]
        );
        assert_eq!(
            parse_keychain_search_list("\n   \"/a/b.keychain\"\n\n"),
            vec!["/a/b.keychain"]
        );
    }

    #[test]
    fn ensure_keychain_adds_when_absent_and_preserves_prior_list() {
        let kc = "/home/u/Library/Keychains/phantombot-signing.keychain";
        let mut runner = FakeRunner::new(&[(
            "security list-keychains",
            CommandResult {
                stdout: "    \"/home/u/Library/Keychains/login.keychain-db\"\n".to_string(),
                ..Default::default()
            },
        )]);
        let mut run = |c: &str, a: &[&str]| runner.run(c, a, None);
        let r = ensure_keychain_in_search_list(&mut run, kc);
        assert_eq!(
            r,
            SearchListResult::Added {
                prior_list: vec!["/home/u/Library/Keychains/login.keychain-db".to_string()]
            }
        );
        let set_call = runner
            .calls
            .iter()
            .find(|(c, a)| c == "security" && a.iter().any(|x| x == "-s"))
            .unwrap();
        assert_eq!(
            set_call.1,
            vec![
                "list-keychains",
                "-d",
                "user",
                "-s",
                "/home/u/Library/Keychains/login.keychain-db",
                kc
            ]
        );
    }

    #[test]
    fn ensure_keychain_is_a_no_op_when_present_tolerating_db_suffix() {
        let kc = "/home/u/Library/Keychains/phantombot-signing.keychain";
        let mut runner = FakeRunner::new(&[(
            "security list-keychains",
            CommandResult {
                stdout: "    \"/home/u/Library/Keychains/login.keychain-db\"\n    \
                         \"/home/u/Library/Keychains/phantombot-signing.keychain-db\"\n"
                    .to_string(),
                ..Default::default()
            },
        )]);
        let mut run = |c: &str, a: &[&str]| runner.run(c, a, None);
        let r = ensure_keychain_in_search_list(&mut run, kc);
        assert_eq!(r, SearchListResult::Unchanged);
        assert!(!runner
            .calls
            .iter()
            .any(|(_, a)| a.iter().any(|x| x == "-s")));
    }

    #[test]
    fn ensure_keychain_surfaces_read_failure_without_mutating() {
        let kc = "/home/u/Library/Keychains/phantombot-signing.keychain";
        let mut runner =
            FakeRunner::new(&[("security list-keychains", CommandResult::failed(1, ""))]);
        let mut run = |c: &str, a: &[&str]| runner.run(c, a, None);
        let r = ensure_keychain_in_search_list(&mut run, kc);
        assert_eq!(
            r,
            SearchListResult::Failed {
                failed_step: "list-keychains-read"
            }
        );
        assert!(!runner
            .calls
            .iter()
            .any(|(_, a)| a.iter().any(|x| x == "-s")));
    }

    #[test]
    fn resign_after_update_creates_identity_on_first_update() {
        let (_dir, home, bin_path) = temp_binary();
        let mut runner =
            FakeRunner::new(&[("security find-certificate", CommandResult::failed(1, ""))]);
        let mut vault = FakeVault::new(&[]);
        let r = resign_after_update(ResignAfterUpdateOptions {
            runner: &mut runner,
            vault: &mut vault,
            bin_path: bin_path.clone(),
            home: Some(home),
            timeout_ms: None,
        });
        assert_eq!(r, ResignAfterUpdateResult::Resigned);
        let keys = runner.keys();
        assert!(keys.contains(&"security create-keychain".to_string()));
        assert!(keys.contains(&"codesign --force".to_string()));
        assert!(vault.store.contains_key(SIGNING_PASSWORD_VAULT_KEY));
        let backup = PathBuf::from(format!("{}.presign.bak", bin_path.display()));
        assert!(!backup.exists());
    }

    #[test]
    fn resign_after_update_resigns_against_existing_identity() {
        let (_dir, home, bin_path) = temp_binary();
        let mut runner = FakeRunner::new(&[("security find-certificate", CommandResult::ok())]);
        let mut vault = FakeVault::new(&[(SIGNING_PASSWORD_VAULT_KEY, "pw")]);
        let r = resign_after_update(ResignAfterUpdateOptions {
            runner: &mut runner,
            vault: &mut vault,
            bin_path: bin_path.clone(),
            home: Some(home),
            timeout_ms: None,
        });
        assert_eq!(r, ResignAfterUpdateResult::Resigned);
        let keys = runner.keys();
        assert!(!keys.contains(&"security create-keychain".to_string()));
        assert!(keys.contains(&"codesign --force".to_string()));
        let backup = PathBuf::from(format!("{}.presign.bak", bin_path.display()));
        assert!(!backup.exists());
    }

    #[test]
    fn resign_after_update_fails_safe_and_restores_the_binary() {
        let (_dir, home, bin_path) = temp_binary();
        let mut runner = FakeRunner::new(&[
            ("security find-certificate", CommandResult::ok()),
            ("codesign --force", CommandResult::failed(1, "boom")),
        ]);
        let mut vault = FakeVault::new(&[(SIGNING_PASSWORD_VAULT_KEY, "pw")]);
        let r = resign_after_update(ResignAfterUpdateOptions {
            runner: &mut runner,
            vault: &mut vault,
            bin_path: bin_path.clone(),
            home: Some(home),
            timeout_ms: None,
        });
        match r {
            ResignAfterUpdateResult::Failed { reason } => {
                assert!(reason.contains("codesign failed"), "{reason}");
            }
            ResignAfterUpdateResult::Resigned => panic!("expected failure"),
        }
        assert_eq!(
            std::fs::read_to_string(&bin_path).unwrap(),
            "ORIGINAL-BINARY"
        );
    }

    #[cfg(unix)]
    #[test]
    fn create_workdir_is_private_like_mkdtemp() {
        use std::os::unix::fs::PermissionsExt;
        let dir = create_workdir().expect("workdir");
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(mode, 0o700);
    }
}

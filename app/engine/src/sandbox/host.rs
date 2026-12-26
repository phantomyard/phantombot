//! The production host behind a bounded security session (src/security/
//! session.ts, R4): the persona's own `phantombot`, its vault and the runtime
//! capabilities the sandboxed child may reach through its endpoint.
//!
//! What is NOT here yet: the MCP hub that session operation needs (the default
//! reports it unavailable, exactly as a session with no hub does). The broker's
//! own live HTTPS fetch runs, because TypeScript's session injects no `fetch`
//! either.
//!
//! The vault is opened READ-ONLY in spirit: only an existing `vault.sqlite`
//! with an existing `identity.json` is opened; this host never provisions a
//! persona, an identity or a vault as a side effect.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, TryLockError};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::broker::FetchFn;
use super::runner::self_command;
use super::session::{SessionHost, ENV_SECURITY_SESSION};
use super::SandboxSecrets;
use crate::browser_broker::TurnBrowser;
use crate::browser_daemon::BUSY_MESSAGE;
use crate::browser_worker::{live_turn_browser, LiveBrokerHost};
use crate::engine_scope::{in_engine_scope, scoped_child_env, HOST_LOCATION_ENV};
use crate::turn::harness::AbortSignal;
use crate::vault::{identity, store::Vault};

/// `AbortSignal.timeout(60_000)` on the host-side self command.
pub const SELF_TIMEOUT_MS: u64 = 60_000;
/// `(out + err).slice(0, 64 * 1024)`.
pub const SELF_OUTPUT_CAP: usize = 64 * 1024;

/// `readAllVaultValues` for an existing vault, per-row resilient: a row that
/// will not decrypt is skipped, never a blank for every other secret.
fn read_all_values(vault: &Vault) -> SandboxSecrets {
    let mut out = SandboxSecrets::new();
    for name in vault.list().unwrap_or_default() {
        // The two read-time guards TS `readAllVaultValues` applies before any
        // process env can see a row (#452 config-owned mirror, #576 routing).
        if crate::vault::resolve::is_config_owned_mirror(&name)
            || crate::vault::resolve::is_routing_name(&name)
        {
            continue;
        }
        if let Ok(Some(Ok(value))) = vault.get(&name) {
            out.insert(name, value);
        }
    }
    out
}

/// The persona's own runtime on the host. `run_self` shells back into this
/// binary (fixed argv, no shell); `secret` and `sandbox_secrets` read the
/// persona's vault; the session's browser is a host-side
/// [`TurnBrowser`]; the MCP hub stays unavailable until its area is ported.
pub struct PersonaHost {
    persona_dir: PathBuf,
    /// `None` = not tried yet; `Some(None)` = no usable vault; `Some(Some(v))`.
    vault: Mutex<Option<Option<Vault>>>,
    /// The open session's browser.
    browser: Mutex<Option<TurnBrowser<LiveBrokerHost>>>,
}

impl PersonaHost {
    pub fn new(persona_dir: impl Into<PathBuf>) -> Self {
        PersonaHost {
            persona_dir: persona_dir.into(),
            vault: Mutex::new(None),
            browser: Mutex::new(None),
        }
    }

    fn with_vault<R>(&self, f: impl FnOnce(&Vault) -> R) -> Option<R> {
        let mut guard = self.vault.lock().ok()?;
        if guard.is_none() {
            *guard = Some(open_vault(&self.persona_dir));
        }
        guard.as_ref().and_then(|v| v.as_ref()).map(f)
    }
}

/// Only an existing `vault.sqlite` with a readable `identity.json` opens;
/// never creates either.
fn open_vault(persona_dir: &Path) -> Option<Vault> {
    let secret = identity::read_secret(persona_dir)?;
    if !crate::vault::store::vault_path(persona_dir).is_file() {
        return None;
    }
    Vault::open_existing(persona_dir, &secret).ok()
}

impl SessionHost for PersonaHost {
    fn run_self(&self, args: &[String]) -> (i32, String) {
        let mut argv = self_command();
        argv.extend(args.iter().cloned());
        run_self_command(&argv, SELF_TIMEOUT_MS)
    }

    fn sandbox_secrets(&self) -> SandboxSecrets {
        self.with_vault(read_all_values).unwrap_or_default()
    }

    fn session_opened(&self, workspace: &Path, conversation: Option<&str>, signal: &AbortSignal) {
        if let Ok(mut browser) = self.browser.lock() {
            *browser = Some(live_turn_browser(
                &self.persona_dir,
                workspace,
                signal.clone(),
                conversation.map(str::to_string),
            ));
        }
    }

    fn browser_execute(&self, request: &Value) -> Result<Value, String> {
        // One operation at a time, never queued: same answer as the worker's.
        let mut browser = match self.browser.try_lock() {
            Ok(browser) => browser,
            Err(TryLockError::WouldBlock) => return Err(BUSY_MESSAGE.into()),
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
        };
        browser
            .as_mut()
            .ok_or("browser unavailable")?
            .execute(request.clone())
    }

    fn secret(&self, name: &str) -> Option<String> {
        self.with_vault(|v| v.get(name).ok().flatten()?.ok())
            .flatten()
    }

    fn fetch_fn(&self) -> Option<FetchFn> {
        None
    }

    fn close(&self) {
        let browser = match self.browser.lock() {
            Ok(mut guard) => guard.take(),
            Err(e) => e.into_inner().take(),
        };
        if let Some(mut browser) = browser {
            let _ = browser.close();
        }
        if let Ok(mut guard) = self.vault.lock() {
            *guard = Some(None);
        }
    }
}

/// Run the host-side command: inherited env minus `PHANTOMBOT_SECURITY_SESSION`
/// (the host runs for real, never forwards back into a session), stdin closed,
/// stdout + stderr captured, a 60 s timeout that kills it, the combined output
/// capped at [`SELF_OUTPUT_CAP`].
pub fn run_self_command(argv: &[String], timeout_ms: u64) -> (i32, String) {
    let Some((bin, args)) = argv.split_first() else {
        return (1, String::new());
    };
    let mut command = Command::new(bin);
    // An app's persona lives under the app's roots, not the host's.
    if in_engine_scope() {
        HOST_LOCATION_ENV.iter().for_each(|name| {
            command.env_remove(name);
        });
        command.envs(scoped_child_env());
    }
    let spawned = command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_remove(ENV_SECURITY_SESSION)
        .spawn();
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) => return (1, format!("spawn failed: {e}")),
    };
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_thread = std::thread::spawn(move || read_all(stdout));
    let err_thread = std::thread::spawn(move || read_all(stderr));
    let status = wait_with_timeout(&mut child, Duration::from_millis(timeout_ms));
    let out = out_thread.join().unwrap_or_default();
    let err = err_thread.join().unwrap_or_default();
    let code = match status {
        Some(s) => exit_code(s),
        None => 143,
    };
    let combined = format!("{out}{err}");
    (code, utf16_truncate(&combined, SELF_OUTPUT_CAP))
}

fn read_all<R: Read>(mut stream: Option<R>) -> String {
    let mut buf = Vec::new();
    if let Some(s) = stream.as_mut() {
        let _ = s.read_to_end(&mut buf);
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn wait_with_timeout(child: &mut Child, timeout: Duration) -> Option<std::process::ExitStatus> {
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => {}
            Err(_) => return None,
        }
        if start.elapsed() >= timeout {
            terminate(child);
            return child.wait().ok();
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The timeout kill: SIGTERM first (Bun's signal abort), SIGKILL after a
/// second of grace.
fn terminate(child: &mut Child) {
    #[cfg(unix)]
    {
        // SAFETY: plain syscall, no Rust state touched.
        let _ = unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => {}
                Err(_) => break,
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    let _ = child.kill();
}

#[cfg(unix)]
fn exit_code(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    match status.code() {
        Some(c) => c,
        None => 128 + status.signal().unwrap_or(0),
    }
}

#[cfg(not(unix))]
fn exit_code(status: std::process::ExitStatus) -> i32 {
    status.code().unwrap_or(0)
}

/// JS `s.slice(0, cap)` over UTF-16 code units (a lone cut surrogate is
/// dropped rather than emitted as U+FFFD).
fn utf16_truncate(s: &str, cap: usize) -> String {
    let mut units = 0usize;
    let mut out = String::new();
    for ch in s.chars() {
        let w = ch.len_utf16();
        if units + w > cap {
            break;
        }
        units += w;
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn sh(script: &str) -> Vec<String> {
        vec!["/bin/sh".to_string(), "-c".to_string(), script.to_string()]
    }

    #[test]
    fn run_self_combines_output_and_reports_the_exit_code() {
        let (code, output) = run_self_command(&sh("echo out; echo err >&2; exit 3"), 5_000);
        assert_eq!(code, 3);
        assert_eq!(output, "out\nerr\n");
    }

    #[test]
    fn run_self_strips_the_security_session_env_var() {
        // SAFETY: the var is set for the length of one spawn and restored.
        std::env::set_var(ENV_SECURITY_SESSION, "{\"url\":\"x\"}");
        let (code, output) = run_self_command(
            &sh(
                "if [ -n \"$PHANTOMBOT_SECURITY_SESSION\" ]; then echo leaked; else echo clean; fi",
            ),
            5_000,
        );
        std::env::remove_var(ENV_SECURITY_SESSION);
        assert_eq!(code, 0);
        assert_eq!(output, "clean\n");
    }

    #[test]
    fn run_self_kills_on_timeout_and_caps_the_output() {
        let (code, _) = run_self_command(&sh("sleep 5"), 150);
        assert_ne!(code, 0);
        let (code, output) = run_self_command(&sh("head -c 200000 /dev/zero | tr '\\0' x"), 5_000);
        assert_eq!(code, 0);
        assert_eq!(output.len(), SELF_OUTPUT_CAP);
    }

    fn persona_with_vault(key: [u8; 32], secrets: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let nsec: String = key.iter().map(|b| format!("{b:02x}")).collect();
        std::fs::write(
            dir.path().join("identity.json"),
            format!("{{\"nsec\":\"{nsec}\"}}"),
        )
        .unwrap();
        {
            let db = rusqlite::Connection::open(dir.path().join("vault.sqlite")).unwrap();
            db.execute_batch(
                "CREATE TABLE IF NOT EXISTS secrets (name TEXT PRIMARY KEY, nonce BLOB NOT NULL, ciphertext BLOB NOT NULL, updated_at TEXT NOT NULL);",
            )
            .unwrap();
        }
        let v = Vault::open_existing(dir.path(), &key).unwrap();
        for (name, value) in secrets {
            v.set(name, value).unwrap();
        }
        dir
    }

    #[test]
    fn sandbox_secrets_and_secret_read_an_existing_vault() {
        let dir = persona_with_vault([7u8; 32], &[("A", "one"), ("B", "two")]);
        let host = PersonaHost::new(dir.path());
        let secrets = host.sandbox_secrets();
        assert_eq!(secrets.get("A").map(String::as_str), Some("one"));
        assert_eq!(secrets.get("B").map(String::as_str), Some("two"));
        assert_eq!(host.secret("A").as_deref(), Some("one"));
        assert_eq!(host.secret("missing"), None);
        host.close();
        assert_eq!(host.secret("A"), None);
    }

    #[test]
    fn read_time_guards_withhold_mirror_and_routing_rows() {
        let dir = persona_with_vault(
            [7u8; 32],
            &[
                ("A", "one"),
                ("PHANTOMBOT_PERSONA", "kai"),
                ("PHANTOMBOT_PRIMARY_MODEL", "some/model"),
            ],
        );
        let host = PersonaHost::new(dir.path());
        let secrets = host.sandbox_secrets();
        assert_eq!(secrets.len(), 1);
        assert_eq!(secrets.get("A").map(String::as_str), Some("one"));
        assert_eq!(secrets.get("PHANTOMBOT_PERSONA"), None);
        assert_eq!(secrets.get("PHANTOMBOT_PRIMARY_MODEL"), None);
    }

    #[test]
    fn an_undecryptable_row_is_skipped_not_fatal() {
        let dir = persona_with_vault([7u8; 32], &[("A", "one")]);
        // Re-key the vault: every row is now foreign to the identity's key.
        {
            let v = Vault::open_existing(dir.path(), &[8u8; 32]).unwrap();
            v.set("B", "other").unwrap();
        }
        let host = PersonaHost::new(dir.path());
        let secrets = host.sandbox_secrets();
        assert_eq!(secrets.len(), 1);
        assert_eq!(secrets.get("A").map(String::as_str), Some("one"));
    }

    #[test]
    fn a_missing_vault_or_identity_is_empty_never_created() {
        let dir = tempfile::tempdir().unwrap();
        let host = PersonaHost::new(dir.path());
        assert!(host.sandbox_secrets().is_empty());
        assert_eq!(host.secret("A"), None);
        assert!(!dir.path().join("vault.sqlite").exists());
        assert!(!dir.path().join("identity.json").exists());
        // A host also works behind a trait object (Send + Sync).
        let _boxed: Arc<dyn SessionHost> = Arc::new(PersonaHost::new(dir.path()));
    }

    #[test]
    fn the_session_browser_opens_with_the_session_and_ends_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let host = PersonaHost::new(dir.path());
        let stop = serde_json::json!({ "action": "stop" });
        assert_eq!(
            host.browser_execute(&stop).unwrap_err(),
            "browser unavailable"
        );
        host.session_opened(dir.path(), Some("chat:1"), &AbortSignal::new());
        // Nothing was opened, so stopping launches nothing.
        assert_eq!(
            host.browser_execute(&stop).unwrap()["result"]["running"],
            false
        );
        let file = serde_json::json!({ "action": "open", "url": "file:///etc/passwd" });
        assert!(host.browser_execute(&file).unwrap_err().contains("http://"));
        host.close();
        assert_eq!(
            host.browser_execute(&stop).unwrap_err(),
            "browser unavailable"
        );
    }
}

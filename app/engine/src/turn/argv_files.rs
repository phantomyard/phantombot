//! Argv-length workaround (src/lib/harnessArgvFiles.ts), issue #426.
//!
//! Windows caps the whole command line at ~8,191 characters; Linux caps a
//! single argv string at MAX_ARG_STRLEN (131,071 bytes). A system prompt over
//! the limit is spilled to a persona-owned temp file and handed to the child
//! by reference (`--system-prompt-file` on claude, `--system-prompt <file>` on
//! pi). Temp dirs live under `<personaDir>/tmp`, never the shared `/tmp`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Linux's per-argv-string ceiling: MAX_ARG_STRLEN = 32 * PAGE_SIZE = 131,072
/// bytes, minus the NUL terminator.
pub const MAX_ARG_STRLEN_BYTES: u64 = 131_071;

/// Spill a single argv payload to a temp file once it exceeds this many bytes
/// (96 KB leaves ~35 KB of headroom under MAX_ARG_STRLEN).
pub const ARGV_SPILL_THRESHOLD_BYTES: u64 = 96 * 1024;

/// True when this argv payload must be spilled to a temp file.
///
/// `platform` is injectable (`std::env::consts::OS` in production): "windows"
/// spills unconditionally, everything else once `payload_bytes` crosses
/// `ARGV_SPILL_THRESHOLD_BYTES`.
pub fn argv_needs_temp_files(platform: &str, payload_bytes: Option<u64>) -> bool {
    if platform == "windows" {
        return true;
    }
    matches!(payload_bytes, Some(n) if n > ARGV_SPILL_THRESHOLD_BYTES)
}

/// Name prefixes of the temp dirs phantombot itself creates under a persona's
/// `tmp`. The startup sweep deletes ONLY entries matching one of these.
pub const OWNED_TMP_PREFIXES: [&str; 2] = ["phantombot-harness-", "phantombot-route-"];

/// Default sweep TTL: 24h — past any plausible live turn.
pub const PERSONA_TMP_SWEEP_MAX_AGE_MS: u64 = 24 * 3_600_000;

/// True when `name` is one of phantombot's own temp-dir names.
pub fn is_owned_tmp_entry(name: &str) -> bool {
    OWNED_TMP_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

/// A private temp directory for one harness invocation. Call [`cleanup`] in a
/// finally once the child has exited.
pub struct HarnessTempDir {
    pub dir: PathBuf,
    leaked: bool,
}

impl HarnessTempDir {
    /// Write `content` to `<dir>/<name>`; returns the absolute path.
    pub fn file(&self, name: &str, content: &str) -> io::Result<PathBuf> {
        let path = self.dir.join(name);
        fs::write(&path, content.as_bytes())?;
        Ok(path)
    }

    /// Remove the temp dir and everything in it. Best-effort, never panics.
    pub fn cleanup(&mut self) {
        if self.leaked {
            return;
        }
        self.leaked = true;
        let _ = remove_dir_retrying(&self.dir, 3);
    }
}

impl Drop for HarnessTempDir {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn remove_dir_retrying(dir: &Path, retries: u32) -> io::Result<()> {
    let mut last = Ok(());
    for attempt in 0..=retries {
        match fs::remove_dir_all(dir) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last = Err(e);
                if attempt < retries {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }
        }
    }
    last
}

/// Resolve a persona-owned temp directory (`<personaDir>/tmp`), creating it
/// if needed.
pub fn persona_tmp_dir(persona_dir: &Path) -> io::Result<PathBuf> {
    let dir = persona_dir.join("tmp");
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Create a private temp directory for a single harness invocation.
///
/// `base_dir` is the persona-owned tmp root (production callers always pass
/// one). `None` falls back to the shared system tmp, as TS does (with a warn).
pub fn create_harness_temp_dir(base_dir: Option<&Path>) -> io::Result<HarnessTempDir> {
    let base = match base_dir {
        Some(b) => {
            fs::create_dir_all(b)?;
            b.to_path_buf()
        }
        None => {
            crate::log::warn(
                "createHarnessTempDir: no persona tmp base given, falling back to the shared system tmp",
                &[(
                    "fallback",
                    serde_json::Value::String(std::env::temp_dir().to_string_lossy().to_string()),
                )],
            );
            std::env::temp_dir()
        }
    };
    // mkdtemp: 6 random chars, retry on collision.
    for _ in 0..100 {
        let suffix = random_suffix(6);
        let dir = base.join(format!("phantombot-harness-{suffix}"));
        match fs::create_dir(&dir) {
            Ok(()) => {
                return Ok(HarnessTempDir { dir, leaked: false });
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not create a unique harness temp dir",
    ))
}

fn random_suffix(n: usize) -> String {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let bytes: [u8; 16] = rand::random();
    (0..n)
        .map(|i| ALPHABET[(bytes[i % 16] as usize) % ALPHABET.len()] as char)
        .collect()
}

/// Aggressive startup sweep of a persona's temp dir: delete phantombot's OWN
/// temp dirs older than `max_age_ms` (default 24h). Prefix-gated and
/// age-gated; best-effort throughout.
pub fn cleanup_persona_tmp_dir(persona_dir: &Path, max_age_ms: Option<u64>) {
    let dir = persona_dir.join("tmp");
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    let max_age = max_age_ms.unwrap_or(PERSONA_TMP_SWEEP_MAX_AGE_MS);
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !is_owned_tmp_entry(&name) {
            continue;
        }
        let full = entry.path();
        let Ok(meta) = fs::metadata(&full) else {
            continue;
        };
        let Ok(mtime) = meta.modified() else {
            continue;
        };
        let mtime_ms = mtime
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        if now_ms.saturating_sub(mtime_ms) > max_age {
            let _ = remove_dir_retrying(&full, 2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn threshold_sits_below_max_arg_strlen() {
        const { assert!(ARGV_SPILL_THRESHOLD_BYTES < MAX_ARG_STRLEN_BYTES) };
    }

    #[test]
    fn windows_always_spills() {
        assert!(argv_needs_temp_files("windows", None));
        assert!(argv_needs_temp_files("windows", Some(10)));
    }

    #[test]
    fn posix_spills_only_over_the_threshold() {
        assert!(!argv_needs_temp_files("linux", None));
        assert!(!argv_needs_temp_files("linux", Some(0)));
        assert!(!argv_needs_temp_files(
            "linux",
            Some(ARGV_SPILL_THRESHOLD_BYTES)
        ));
        assert!(argv_needs_temp_files(
            "linux",
            Some(ARGV_SPILL_THRESHOLD_BYTES + 1)
        ));
        assert!(argv_needs_temp_files("macos", Some(200 * 1024)));
    }

    #[test]
    fn temp_dir_is_owned_under_the_base_and_cleaned_up() {
        let base = tempfile::tempdir().unwrap();
        let tmp_root = base.path().join("tmp");
        let mut t = create_harness_temp_dir(Some(&tmp_root)).unwrap();
        let name = t.dir.file_name().unwrap().to_string_lossy().to_string();
        assert!(name.starts_with("phantombot-harness-"));
        assert_eq!(t.dir.parent().unwrap(), tmp_root.as_path());
        let file = t.file("system-prompt.md", "hello").unwrap();
        assert!(file.exists());
        assert_eq!(fs::read_to_string(&file).unwrap(), "hello");
        let dir = t.dir.clone();
        t.cleanup();
        assert!(!dir.exists());
    }

    #[test]
    fn persona_tmp_dir_creates_and_sweeps_only_owned_old_entries() {
        let base = tempfile::tempdir().unwrap();
        let tmp_root = persona_tmp_dir(base.path()).unwrap();
        assert!(tmp_root.is_dir());
        let owned = tmp_root.join("phantombot-harness-old");
        let foreign = tmp_root.join("agent-scratch");
        fs::create_dir_all(&owned).unwrap();
        fs::create_dir_all(&foreign).unwrap();
        // max_age 0 => anything older than "now" is swept (needs >=1 ms reset).
        std::thread::sleep(std::time::Duration::from_millis(20));
        cleanup_persona_tmp_dir(base.path(), Some(0));
        assert!(!owned.exists());
        assert!(foreign.exists());
    }

    #[test]
    fn fresh_owned_dirs_survive_the_default_sweep() {
        let base = tempfile::tempdir().unwrap();
        let tmp_root = persona_tmp_dir(base.path()).unwrap();
        let owned = tmp_root.join("phantombot-harness-fresh");
        fs::create_dir_all(&owned).unwrap();
        cleanup_persona_tmp_dir(base.path(), None);
        assert!(owned.exists());
    }

    #[test]
    fn owned_prefix_matching() {
        assert!(is_owned_tmp_entry("phantombot-harness-abc"));
        assert!(is_owned_tmp_entry("phantombot-route-xyz"));
        assert!(!is_owned_tmp_entry("phantombot-harness"));
        assert!(!is_owned_tmp_entry("scratch.md"));
    }
}

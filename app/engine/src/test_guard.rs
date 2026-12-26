//! The test-side blast-radius guard (src/lib/testGuard.ts, issue #632,
//! generalising the state.json guard from the 2026-09-01 incident).
//!
//! Every choke point that OPENS or CREATES a persistent store calls
//! [`assert_test_writable`], so a test that resolves a store path at the real
//! host fails loud at the write site instead of mutating a live install with a
//! green run as the only evidence.
//!
//! Armed only by [`isolate_the_test_process`], which exists in test builds and
//! sets `PHANTOMBOT_TEST_ISOLATION_ROOT` — so this is inert in every shipped
//! binary and costs production nothing but one env read.
//!
//! Allowed: anything under the isolation root, or under the system temp dir —
//! the many suites that pin their own `mkdtemp` path must keep working. What
//! is forbidden is precisely the default resolution into a real XDG dir.

use std::path::MAIN_SEPARATOR;

use crate::paths;

/// The env var that arms the guard (set in test builds only).
pub const TEST_ISOLATION_ROOT_ENV: &str = "PHANTOMBOT_TEST_ISOLATION_ROOT";

/// `assertTestWritable(path, what)`: `Err` carries the exact TypeScript error
/// text when `path` resolves outside test isolation while the guard is armed.
///
/// Inert unless `PHANTOMBOT_TEST_ISOLATION_ROOT` is set (and non-empty).
pub fn assert_test_writable(path: &str, what: &str) -> Result<(), String> {
    let root = match std::env::var(TEST_ISOLATION_ROOT_ENV) {
        Ok(root) if !root.is_empty() => root,
        _ => return Ok(()),
    };
    // bun:sqlite's in-memory sentinel is not a path; resolving it would point
    // at the cwd. Nothing it writes survives the connection, so it is safe.
    if path == ":memory:" {
        return Ok(());
    }
    let target = paths::resolve(path);
    let sep = MAIN_SEPARATOR.to_string();
    let allowed = [
        format!("{}{sep}", paths::resolve(&root)),
        format!("{}{sep}", paths::resolve(&tmpdir())),
    ];
    if allowed
        .iter()
        .any(|prefix| target.starts_with(prefix.as_str()))
    {
        return Ok(());
    }
    Err(format!(
        "refusing to write {what} outside test isolation: {target}\n\
         A test reached a persistent-store code path while it resolved to the \
         real host (ambient XDG root, PHANTOMBOT_STATE, or an explicit path \
         into the developer's home). Point it at a temp dir in the test's own \
         hooks — or at the PHANTOMBOT_TEST_ISOLATION_ROOT the preload provides \
         — and restore any env you override."
    ))
}

/// `os.tmpdir()`: `TMPDIR` when set on Unix, else `/tmp`; the Windows temp
/// path elsewhere.
fn tmpdir() -> String {
    std::env::temp_dir().to_string_lossy().into_owned()
}

/// Gives this crate's test program a throwaway home before its first test
/// runs, whatever launched it (invariants 60 and 72). `=`, never "only if
/// unset": HOME is always set, and an engine-scoped shell injects the XDG
/// roots of a live install, so respecting the ambient value is the bug.
///
/// It runs before `main`, while the process has one thread, which is the only
/// moment the environment may be changed for every test at once.
#[cfg(test)]
#[ctor::ctor(unsafe)]
fn isolate_the_test_process() {
    let root = std::env::temp_dir().join(format!(
        "phantombot-test-isolation-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let home = root.join("home");
    if let Err(e) = std::fs::create_dir_all(&home) {
        eprintln!("test isolation: cannot create {}: {e}", home.display());
        std::process::exit(1);
    }
    std::env::set_var(TEST_ISOLATION_ROOT_ENV, &root);
    std::env::set_var("HOME", &home);
    std::env::set_var("ZDOTDIR", &home);
    // Windows takes the home directory from here, not from HOME.
    #[cfg(windows)]
    std::env::set_var("USERPROFILE", &home);
    for name in ["XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME"] {
        std::env::set_var(name, root.join(name.to_lowercase()));
    }
    for name in [
        "PHANTOMBOT_PERSONA",
        "PHANTOMBOT_STATE",
        "PHANTOMBOT_STATE_AUDIT",
        "PHANTOMBOT_ENGINE_SCOPE",
    ] {
        std::env::remove_var(name);
    }
    #[cfg(unix)]
    unsafe {
        libc::atexit(remove_isolation_root);
    }
}

/// Removes the throwaway root when the test program exits.
#[cfg(all(test, unix))]
extern "C" fn remove_isolation_root() {
    if let Some(root) = std::env::var_os(TEST_ISOLATION_ROOT_ENV) {
        if std::path::Path::new(&root).starts_with(std::env::temp_dir()) {
            let _ = std::fs::remove_dir_all(root);
        }
    }
}

#[cfg(test)]
mod startup {
    /// Every other test relies on this, on every platform. Nothing else would
    /// notice if the start-up hook were dropped.
    #[test]
    fn the_home_directory_is_throwaway() {
        let home = crate::paths::home();
        let root = home.parent().expect("a root above the home");
        let name = root.file_name().unwrap_or_default().to_string_lossy();
        assert!(
            name.starts_with("phantombot-test-isolation-"),
            "{}",
            home.display()
        );
        assert!(root.starts_with(std::env::temp_dir()), "{}", root.display());
    }
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;
    use std::sync::Mutex;

    // `PHANTOMBOT_TEST_ISOLATION_ROOT` is process-wide; serialise every test
    // that sets or clears it.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct Armed {
        previous: Option<std::ffi::OsString>,
    }

    impl Armed {
        fn set(root: &std::path::Path) -> Armed {
            let previous = std::env::var_os(TEST_ISOLATION_ROOT_ENV);
            std::env::set_var(TEST_ISOLATION_ROOT_ENV, root);
            Armed { previous }
        }
    }

    impl Drop for Armed {
        fn drop(&mut self) {
            match &self.previous {
                Some(v) => std::env::set_var(TEST_ISOLATION_ROOT_ENV, v),
                None => std::env::remove_var(TEST_ISOLATION_ROOT_ENV),
            }
        }
    }

    fn unique(tag: &str) -> std::path::PathBuf {
        let base = std::env::temp_dir().join(format!(
            "phantombot-test-guard-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    fn with_env_removed<T>(f: impl FnOnce() -> T) -> T {
        let previous = std::env::var_os(TEST_ISOLATION_ROOT_ENV);
        std::env::remove_var(TEST_ISOLATION_ROOT_ENV);
        let out = f();
        if let Some(v) = previous {
            std::env::set_var(TEST_ISOLATION_ROOT_ENV, v);
        }
        out
    }

    #[test]
    fn inert_without_the_isolation_root() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let result = with_env_removed(|| {
            assert_test_writable(
                "/home/someone/.local/share/phantombot/state.json",
                "state.json",
            )
        });
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn empty_root_is_unarmed() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let previous = std::env::var_os(TEST_ISOLATION_ROOT_ENV);
        std::env::set_var(TEST_ISOLATION_ROOT_ENV, "");
        let result = assert_test_writable(
            "/home/someone/.local/share/phantombot/state.json",
            "state.json",
        );
        if let Some(v) = previous {
            std::env::set_var(TEST_ISOLATION_ROOT_ENV, v);
        } else {
            std::env::remove_var(TEST_ISOLATION_ROOT_ENV);
        }
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn allows_paths_under_the_root_and_the_temp_dir() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = unique("allowed-root");
        let _armed = Armed::set(&root);
        assert_eq!(
            assert_test_writable(&root.join("state.json").to_string_lossy(), "state.json"),
            Ok(())
        );
        let temp = std::env::temp_dir().join("phantombot-test-guard-other-file.json");
        assert_eq!(
            assert_test_writable(&temp.to_string_lossy(), "state.json"),
            Ok(())
        );
    }

    #[test]
    fn refuses_a_real_xdg_path_with_the_ts_message() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = unique("refused-root");
        let armed = Armed::set(&root);
        let path = "/home/someone/.local/share/phantombot/state.json";
        let err = assert_test_writable(path, "state.json").unwrap_err();
        drop(armed);
        let expected = format!(
            "refusing to write state.json outside test isolation: {}\n\
             A test reached a persistent-store code path while it resolved to the \
             real host (ambient XDG root, PHANTOMBOT_STATE, or an explicit path \
             into the developer's home). Point it at a temp dir in the test's own \
             hooks — or at the PHANTOMBOT_TEST_ISOLATION_ROOT the preload provides \
             — and restore any env you override.",
            paths::resolve(path)
        );
        assert_eq!(err, expected);
    }

    #[test]
    fn the_in_memory_sentinel_is_always_allowed() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = unique("memory-root");
        let _armed = Armed::set(&root);
        assert_eq!(assert_test_writable(":memory:", "memory database"), Ok(()));
    }

    #[test]
    fn allowed_prefixes_end_in_the_separator() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // A lexical root outside the temp dir, so only the root can allow it.
        let root = "/opt/phantombot-test-isolation-root";
        let _armed = Armed::set(std::path::Path::new(root));
        assert_eq!(
            assert_test_writable(&format!("{root}/state.json"), "state.json"),
            Ok(())
        );
        // A sibling path sharing the root's text but not its directory must be
        // refused: the allowed prefix ends in the separator.
        assert!(assert_test_writable(&format!("{root}-evil/state.json"), "state.json").is_err());
    }
}

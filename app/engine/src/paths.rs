//! Where the engine keeps its state, resolved exactly as `config.ts` does
//! outside an engine scope (a command line run never has one), and
//! `path.resolve` for the paths a user types.

use std::path::{Path, PathBuf};

/// `homedir()`: `$HOME` on Unix (then the password database), `%USERPROFILE%`
/// on Windows.
pub fn home() -> PathBuf {
    #[allow(deprecated)] // Correct on every platform since Rust 1.85.
    std::env::home_dir().unwrap_or_default()
}

/// `xdgStateHome()`: a non-empty `XDG_STATE_HOME`, else `~/.local/state`.
pub fn xdg_state_home() -> PathBuf {
    if let Some(scoped) = crate::engine_scope::scoped_state_home() {
        return PathBuf::from(scoped);
    }
    match std::env::var_os("XDG_STATE_HOME") {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => home().join(".local").join("state"),
    }
}

/// `xdgConfigHome()`: a non-empty `XDG_CONFIG_HOME`, else `~/.config`.
pub fn xdg_config_home() -> PathBuf {
    if let Some(scoped) = crate::engine_scope::scoped_config_home() {
        return PathBuf::from(scoped);
    }
    match std::env::var_os("XDG_CONFIG_HOME") {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => home().join(".config"),
    }
}

/// `xdgDataHome()`: a non-empty `XDG_DATA_HOME`, else `~/.local/share`.
pub fn xdg_data_home() -> PathBuf {
    if let Some(scoped) = crate::engine_scope::scoped_data_home() {
        return PathBuf::from(scoped);
    }
    match std::env::var_os("XDG_DATA_HOME") {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => home().join(".local").join("share"),
    }
}

/// `hostLocationEnv(name) ?? <default>`: set (even to empty) wins.
pub fn host_location(name: &str, default: impl FnOnce() -> PathBuf) -> PathBuf {
    if crate::engine_scope::in_engine_scope() {
        return default();
    }
    std::env::var_os(name)
        .map(PathBuf::from)
        .unwrap_or_else(default)
}

/// `path.join` as the engine uses it for state files: plain concatenation
/// with the platform separator, so an empty base stays relative.
pub fn join(dir: &Path, name: &str) -> PathBuf {
    if dir.as_os_str().is_empty() {
        PathBuf::from(name)
    } else {
        dir.join(name)
    }
}

/// `path.resolve(p)`: absolute against the working directory, `.` and `..`
/// collapsed, no trailing separator, symlinks left alone.
#[cfg(not(windows))]
pub fn resolve(p: &str) -> String {
    let base = if p.starts_with('/') {
        String::new()
    } else {
        std::env::current_dir()
            .map(|d| d.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let mut parts: Vec<&str> = Vec::new();
    for seg in base.split('/').chain(p.split('/')) {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    format!("/{}", parts.join("/"))
}

/// `path.win32.resolve(p)`, via `GetFullPathNameW` (which also collapses `.`
/// and `..` and turns `/` into `\`), without the trailing separator Node
/// strips.
#[cfg(windows)]
pub fn resolve(p: &str) -> String {
    let full = std::path::absolute(if p.is_empty() {
        Path::new(".")
    } else {
        Path::new(p)
    })
    .map(|a| a.to_string_lossy().into_owned())
    .unwrap_or_else(|_| p.replace('/', "\\"));
    let trimmed = full.trim_end_matches('\\');
    // Keep a drive root (`C:\`) and a UNC share root whole.
    if trimmed.len() <= 2 || trimmed.ends_with(':') {
        format!("{trimmed}\\")
    } else {
        trimmed.to_string()
    }
}

/// Serialises tests that mutate process-wide environment variables.
#[cfg(test)]
pub(crate) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(all(test, not(windows)))]
mod tests {
    use super::{resolve, ENV_LOCK};

    #[test]
    fn resolve_is_posix_path_resolve() {
        assert_eq!(resolve("/tmp/x/"), "/tmp/x");
        assert_eq!(resolve("/tmp/./x/../y"), "/tmp/y");
        assert_eq!(resolve("//tmp//x"), "/tmp/x");
        assert_eq!(resolve("/.."), "/");
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(resolve("a/b"), format!("{}/a/b", cwd.display()));
        assert_eq!(resolve(""), cwd.display().to_string());
    }

    #[test]
    fn xdg_homes_and_host_locations_follow_an_engine_scope() {
        let scope = crate::engine_scope::EngineScope {
            config_home: "/engine/cfg".into(),
            data_home: "/engine/data".into(),
            state_home: "/engine/state".into(),
            log_sink: None,
            persona: None,
        };
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("PHANTOMBOT_HOST_PROBE_PATHS", "/host/audit");
        std::env::set_var("XDG_STATE_HOME", "/host/state");
        crate::engine_scope::run_in_engine_scope(scope, || {
            assert_eq!(
                super::xdg_config_home(),
                std::path::PathBuf::from("/engine/cfg")
            );
            assert_eq!(
                super::xdg_data_home(),
                std::path::PathBuf::from("/engine/data")
            );
            assert_eq!(
                super::xdg_state_home(),
                std::path::PathBuf::from("/engine/state")
            );
            assert_eq!(
                super::host_location("PHANTOMBOT_HOST_PROBE_PATHS", || "/fallback".into()),
                std::path::PathBuf::from("/fallback")
            );
        });
        assert_eq!(
            super::host_location("PHANTOMBOT_HOST_PROBE_PATHS", || "/fallback".into()),
            std::path::PathBuf::from("/host/audit")
        );
        assert_eq!(
            super::xdg_state_home(),
            std::path::PathBuf::from("/host/state")
        );
        std::env::remove_var("PHANTOMBOT_HOST_PROBE_PATHS");
        std::env::remove_var("XDG_STATE_HOME");
    }
}

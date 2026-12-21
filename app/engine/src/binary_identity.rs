//! `lib/binaryIdentity.ts`: "am I the real compiled phantombot binary?"
//!
//! The single gate every self-healing, filesystem-touching startup check hangs
//! off. True only when the executable's basename is exactly `phantombot` (or
//! `phantombot.exe` on Windows) — a dev `bun src/index.ts` run, a release
//! artifact name and the `phantombot.exe.old` self-update leftover all answer
//! false, so they never rewrite a host's units or editor config.

/// Executable basenames that mean "this process IS the shipped phantombot".
const PHANTOMBOT_EXEC_NAMES: [&str; 2] = ["phantombot", "phantombot.exe"];

/// Last path segment, splitting on BOTH separators regardless of host platform
/// (the Windows gate must behave the same when tested from Linux/macOS).
fn exec_basename(exec_path: &str) -> &str {
    exec_path.rsplit(['\\', '/']).next().unwrap_or("")
}

/// `isPhantombotBinary(execPath)`: exact, case-insensitive basename match.
pub fn is_phantombot_binary(exec_path: &str) -> bool {
    let base = exec_basename(exec_path).to_lowercase();
    PHANTOMBOT_EXEC_NAMES.contains(&base.as_str())
}

/// `isPhantombotBinary()` for the running process (`process.execPath`).
pub fn is_current_phantombot_binary() -> bool {
    match std::env::current_exe() {
        Ok(path) => path.to_str().is_some_and(is_phantombot_binary),
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_basenames_only() {
        assert!(is_phantombot_binary("/usr/local/bin/phantombot"));
        assert!(is_phantombot_binary(
            "C:\\Program Files\\phantombot\\phantombot.exe"
        ));
        assert!(is_phantombot_binary("PHANTOMBOT"));
        assert!(is_phantombot_binary("/opt/phantombot"));
        // bun / node dev runs are never the shipped binary
        assert!(!is_phantombot_binary("/usr/local/bin/bun"));
        assert!(!is_phantombot_binary("/usr/local/bin/node"));
        // release artifact and update leftover share the prefix only
        assert!(!is_phantombot_binary(
            "/home/x/phantombot-v1.1.194-windows-x64.exe"
        ));
        assert!(!is_phantombot_binary("/usr/local/bin/phantombot.exe.old"));
        assert!(!is_phantombot_binary(""));
        assert!(!is_phantombot_binary("/"));
    }

    #[test]
    fn both_separators_split_regardless_of_host() {
        assert!(is_phantombot_binary("C:\\pb\\bin\\phantombot.exe"));
        assert!(is_phantombot_binary("C:/pb/bin/phantombot.exe"));
        assert!(is_phantombot_binary("dir\\phantombot"));
    }
}

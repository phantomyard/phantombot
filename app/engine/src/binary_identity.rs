//! `lib/binaryIdentity.ts`: "am I the real compiled phantombot binary?"
//!
//! The single gate every self-healing, filesystem-touching startup check hangs
//! off. True only when the executable's basename is exactly `phantombot` (or
//! `phantombot.exe` on Windows) — a dev `bun src/index.ts` run, a release
//! artifact name and the `phantombot.exe.old` self-update leftover all answer
//! false, so they never rewrite a host's units or editor config.
//!
//! After S-last the one shipped binary is `phantomyard-ai` and `phantombot` is
//! its permanent alias, so both basenames count: the alias resolves to the new
//! name, which would otherwise answer false and silently disable the gate.

/// Executable basenames that mean "this process IS the shipped phantombot".
/// The `.com` names are the Windows console ones (item 15 point 4): the
/// engine-only build's launcher `bin\phantomyard-ai.com` is a hard link of the
/// installed binary, and the permanent alias is `bin\phantombot.com`.
const PHANTOMBOT_EXEC_NAMES: [&str; 6] = [
    "phantombot",
    "phantombot.exe",
    "phantombot.com",
    "phantomyard-ai",
    "phantomyard-ai.exe",
    "phantomyard-ai.com",
];

/// Last path segment, splitting on BOTH separators regardless of host platform
/// (the Windows gate must behave the same when tested from Linux/macOS).
fn exec_basename(exec_path: &str) -> &str {
    exec_path.rsplit(['\\', '/']).next().unwrap_or("")
}

/// A cargo build artefact lives under `target/debug` or `target/release`.
/// The workspace's desktop binary is ALREADY named `phantomyard-ai`, so a dev
/// run (`cargo run -- tick`, `tauri dev`) would otherwise match by name and
/// invert this gate's promise ("a dev run never rewrites a host's units").
pub(crate) fn is_dev_build_artifact(exec_path: &str) -> bool {
    let segs: Vec<&str> = exec_path
        .split(['\\', '/'])
        .filter(|s| !s.is_empty())
        .collect();
    segs.windows(2)
        .any(|w| w[0] == "target" && matches!(w[1], "debug" | "release"))
}

/// Whether `name` — a process image or executable basename, any case — is one
/// of the shipped phantombot executable names. Used where only the name is
/// known (the Windows process listing: `stop`/`restart` must find a daemon
/// started as `phantomyard-ai.exe` or through a `.com` launcher, not only
/// `phantombot.exe`).
pub fn is_phantombot_exec_name(name: &str) -> bool {
    PHANTOMBOT_EXEC_NAMES.contains(&name.to_lowercase().as_str())
}

/// `isPhantombotBinary(execPath)`: exact, case-insensitive basename match, and
/// never a cargo dev artefact (`target/{debug,release}`).
pub fn is_phantombot_binary(exec_path: &str) -> bool {
    if is_dev_build_artifact(exec_path) {
        return false;
    }
    let base = exec_basename(exec_path).to_lowercase();
    PHANTOMBOT_EXEC_NAMES.contains(&base.as_str())
}

/// `isPhantombotBinary()` for the running process (`process.execPath`),
/// falling back to the name called by (`argv[0]`) when the resolved executable
/// does not carry a shipped basename — a symlink or wrapper on PATH resolves
/// elsewhere, but the process was still invoked as `phantombot`.
pub fn is_current_phantombot_binary() -> bool {
    current_binary_is_phantombot(
        std::env::current_exe()
            .ok()
            .and_then(|p| p.to_str().map(str::to_owned))
            .as_deref(),
        std::env::args_os()
            .next()
            .and_then(|a| a.into_string().ok())
            .as_deref(),
    )
}

/// Testable core of [`is_current_phantombot_binary`].
pub fn current_binary_is_phantombot(exec_path: Option<&str>, argv0: Option<&str>) -> bool {
    exec_path.is_some_and(is_phantombot_binary)
        || argv0.is_some_and(|a| !a.is_empty() && is_phantombot_binary(a))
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

    #[test]
    fn the_renamed_shipped_binary_counts_too() {
        assert!(is_phantombot_binary("/usr/local/bin/phantomyard-ai"));
        assert!(is_phantombot_binary(
            "C:\\Program Files\\Phantomyard\\phantomyard-ai.exe"
        ));
        assert!(!is_phantombot_binary("/usr/local/bin/phantomyard-ai-old"));
    }

    #[test]
    fn the_windows_console_names_count_too() {
        // Running `phantombot` (or `phantomyard-ai`) in cmd after the first
        // run on Windows is `bin\<name>.com` (a hard link of the binary).
        assert!(is_phantombot_binary(
            "C:\\Users\\x\\AppData\\Local\\Phantomyard Desktop\\bin\\phantombot.com"
        ));
        assert!(is_phantombot_binary(
            "C:\\Users\\x\\AppData\\Local\\Phantomyard Desktop\\bin\\phantomyard-ai.com"
        ));
        assert!(!is_phantombot_binary("/usr/local/bin/phantombot.com.old"));
    }

    #[test]
    fn dev_build_artefacts_never_count() {
        assert!(!is_phantombot_binary(
            "/home/x/Projects/phantombot/app/target/debug/phantomyard-ai"
        ));
        assert!(!is_phantombot_binary(
            "/home/x/Projects/phantombot/app/target/release/phantomyard-ai"
        ));
        assert!(!is_phantombot_binary(
            "C:\\src\\phantombot\\app\\target\\debug\\phantomyard-ai.exe"
        ));
        // argv[0] cannot rescue a dev artefact either
        assert!(!current_binary_is_phantombot(
            Some("/repo/app/target/debug/phantomyard-ai"),
            Some("./target/debug/phantombot")
        ));
        // a directory merely named target beside another level still counts
        assert!(is_phantombot_binary("/opt/phantomyard/phantomyard-ai"));
    }

    #[test]
    fn the_call_name_rescues_an_unresolved_exec_path() {
        // alias resolves to the shipped name
        assert!(current_binary_is_phantombot(
            Some("/opt/phantomyard/phantomyard-ai"),
            Some("/usr/local/bin/phantombot")
        ));
        // wrapper/symlink resolved away from a shipped name: argv[0] decides
        assert!(current_binary_is_phantombot(
            Some("/tmp/interp/bun"),
            Some("/usr/local/bin/phantombot")
        ));
        // dev run: neither the interpreter nor the script counts
        assert!(!current_binary_is_phantombot(
            Some("/usr/local/bin/bun"),
            Some("src/index.ts")
        ));
        assert!(!current_binary_is_phantombot(None, Some("")));
        assert!(!current_binary_is_phantombot(None, None));
    }
}

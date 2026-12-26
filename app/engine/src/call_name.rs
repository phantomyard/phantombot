//! The name the binary was called by (S-last, app/PLAN.md).
//!
//! `phantombot` becomes a permanent alias of `phantomyard-ai`: scripts, tasks,
//! services and muscle memory keep calling `phantombot`. An invocation through
//! the alias must behave exactly like the phantombot CLI it replaced — never
//! the desktop app and never the front door's own help — so the front door
//! decides from the name it was called by, not from the path the OS resolved.

/// The file name of the permanent alias, without `.exe`.
pub const ALIAS_STEM: &str = "phantombot";

/// Whether `argv[0]` is the `phantombot` alias: `phantombot`, `phantombot.exe`,
/// with or without a directory, in any case (file names are case-insensitive
/// on Windows and macOS, and scripts do not agree on the case).
pub fn is_phantombot_alias(argv0: &str) -> bool {
    let base = argv0.rsplit(['/', '\\']).next().unwrap_or(argv0);
    strip_exe(base).eq_ignore_ascii_case(ALIAS_STEM)
}

/// Drop a trailing `.exe` regardless of case, without slicing a UTF-8
/// character in half on an arbitrary name.
fn strip_exe(name: &str) -> &str {
    let bytes = name.as_bytes();
    if bytes.len() >= 4 && bytes[bytes.len() - 4..].eq_ignore_ascii_case(b".exe") {
        // The last four bytes are ASCII (they compared equal to ".exe"), so
        // this is a character boundary.
        &name[..name.len() - 4]
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_phantombot_alias_is_the_name_called_by() {
        for name in [
            "phantombot",
            "/usr/local/bin/phantombot",
            "/home/supervisor/.local/bin/phantombot",
            "C:\\Users\\andrew\\.local\\bin\\phantombot.exe",
            "phantombot.exe",
            "PHANTOMBOT",
            "PhantomBot.EXE",
        ] {
            assert!(is_phantombot_alias(name), "{name}");
        }
    }

    #[test]
    fn every_other_name_is_not_the_alias() {
        for name in [
            "",
            "phantomyard-ai",
            "/Applications/Phantomyard.app/Contents/MacOS/phantomyard-ai",
            "phantomyard-ai.exe",
            "phantombot-host",
            "phantombot-host.exe",
            "phantombot2",
            "phansombot",
            "phantombot.exe.bak",
            "phantombot/",
            // A name ending in ".exe" cut mid-character must not panic.
            "phantoböt.exe",
            "phantoböt",
            "phantoböt.exé",
        ] {
            assert!(!is_phantombot_alias(name), "{name}");
        }
        // A trailing separator is an empty file name, not the alias.
        assert!(!is_phantombot_alias("phantombot\\"));
    }
}

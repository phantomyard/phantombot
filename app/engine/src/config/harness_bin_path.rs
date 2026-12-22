//! Persisted harness bin usability (src/lib/harnessBinPath.ts).
//!
//! `loadConfig` reads `state.harness_bins.<id>` ahead of the bare-name
//! default, so a once-resolved absolute path is sticky across platforms on a
//! shared machine (WSL/Git-Bash `/bin/claude` read back by a native Windows
//! run, #450). The rule is a PURE STRING TEST on path flavour, not a
//! filesystem check: a persisted bin that cannot be a path on this platform is
//! discarded so the resolver falls through to the bare-name default; a
//! well-formed path that merely does not exist is KEPT (a missing install is
//! reported against the configured path).

/// Path flavour strings used across the ported config helpers
/// (`NodeJS.Platform` values we ever branch on).
pub const PLATFORM_WIN32: &str = "win32";
pub const PLATFORM_DARWIN: &str = "darwin";
pub const PLATFORM_LINUX: &str = "linux";

/// `process.platform` for the host this binary runs on.
pub fn current_platform() -> &'static str {
    if cfg!(target_os = "windows") {
        PLATFORM_WIN32
    } else if cfg!(target_os = "macos") {
        PLATFORM_DARWIN
    } else {
        PLATFORM_LINUX
    }
}

fn drive_letter(bin: &str) -> bool {
    let b = bin.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

/// `isUsablePersistedBin(bin, platform)`.
pub fn is_usable_persisted_bin(bin: &str, platform: &str) -> bool {
    if bin.is_empty() {
        return false;
    }
    if platform == PLATFORM_WIN32 {
        // Windows-absolute means a drive letter (C:\...) or a UNC root
        // (\\host\share). A leading "/" or a lone "\" is a POSIX/WSL path.
        if drive_letter(bin) {
            return true;
        }
        if bin.starts_with("\\\\") {
            return true;
        }
        return !(bin.starts_with('/') || bin.starts_with('\\'));
    }
    // POSIX: a drive-letter or UNC path came from a Windows run.
    if drive_letter(bin) {
        return false;
    }
    if bin.starts_with("\\\\") {
        return false;
    }
    true
}

/// `usablePersistedBin(bin, platform)`: shaped for the `??` precedence chain,
/// so an unusable persisted value falls through instead of poisoning it.
pub fn usable_persisted_bin(bin: Option<&str>, platform: &str) -> Option<String> {
    let bin = bin?;
    is_usable_persisted_bin(bin, platform).then(|| bin.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_rejects_posix_rooted_paths() {
        assert!(!is_usable_persisted_bin("/bin/claude", "win32"));
        assert!(!is_usable_persisted_bin("/usr/local/bin/pi", "win32"));
        assert!(!is_usable_persisted_bin("\\bin\\claude", "win32"));
    }

    #[test]
    fn windows_keeps_drive_letter_and_unc_paths() {
        assert!(is_usable_persisted_bin(
            "C:\\Users\\a\\AppData\\npm\\claude.cmd",
            "win32"
        ));
        assert!(is_usable_persisted_bin("c:/tools/claude.cmd", "win32"));
        assert!(is_usable_persisted_bin(
            "\\\\server\\share\\claude.cmd",
            "win32"
        ));
    }

    #[test]
    fn posix_rejects_drive_letter_and_unc_paths() {
        assert!(!is_usable_persisted_bin("C:\\npm\\claude.cmd", "linux"));
        assert!(!is_usable_persisted_bin(
            "\\\\server\\share\\claude",
            "linux"
        ));
    }

    #[test]
    fn posix_keeps_absolute_paths() {
        assert!(is_usable_persisted_bin("/home/a/.bun/bin/claude", "linux"));
        assert!(is_usable_persisted_bin("/usr/bin/claude", "darwin"));
    }

    #[test]
    fn bare_names_stay_usable_on_both_platforms() {
        assert!(is_usable_persisted_bin("claude", "win32"));
        assert!(is_usable_persisted_bin("claude.cmd", "win32"));
        assert!(is_usable_persisted_bin("claude", "linux"));
    }

    #[test]
    fn empty_string_is_never_usable() {
        assert!(!is_usable_persisted_bin("", "linux"));
        assert!(!is_usable_persisted_bin("", "win32"));
    }

    #[test]
    fn well_formed_missing_path_is_kept() {
        assert!(is_usable_persisted_bin("/nonexistent/claude", "linux"));
    }

    #[test]
    fn usable_persisted_bin_passes_through_or_falls_through() {
        assert_eq!(
            usable_persisted_bin(Some("/usr/bin/claude"), "linux").as_deref(),
            Some("/usr/bin/claude")
        );
        assert_eq!(usable_persisted_bin(Some("/bin/claude"), "win32"), None);
        assert_eq!(usable_persisted_bin(None, "win32"), None);
    }
}

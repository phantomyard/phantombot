//! Windows untrusted scratch (`src/security/windowsScratch.ts`).
//!
//! Pure naming/SDDL half ported; the junction + DACL setup needs Win32 FFI
//! (advapi32/kernelbase) and is not ported yet — `prepare_windows_untrusted_scratch`
//! is a documented no-op seam so provisioning keeps falling back to the
//! profile scratch tree (PowerShell works there, git network-only).

use sha2::{Digest, Sha256};

pub const WINDOWS_SANDBOX_ROOT: &str = "phantom-sandbox";
/// Fixed per-host capability every sandbox carries.
pub const TRAVERSE_CAPABILITY: &str = "phantombotSandboxTraverse";
/// SYNCHRONIZE | FILE_READ_ATTRIBUTES: stat only; no list, no read.
pub const TRAVERSE_MASK: &str = "0x100080";
/// Authenticated Users on the shared root, this folder only: traverse, add a
/// subfolder, read attributes and the DACL. No listing.
const ROOT_USERS_MASK: &str = "0x1200a4";

/// SDDL of `C:\phantom-sandbox`: SYSTEM/Administrators full, Authenticated
/// Users may add their own folder but not list others, every sandbox may
/// traverse.
pub fn sandbox_root_sddl(capability: &str) -> String {
    format!(
        "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICIIO;FA;;;CO)\
         (A;;{ROOT_USERS_MASK};;;AU)(A;;{TRAVERSE_MASK};;;{capability})"
    )
}

/// Private to `user` (plus SYSTEM and Administrators), inherited below.
pub fn sandbox_user_sddl(user: &str, capability: &str) -> String {
    format!(
        "D:P(A;OICI;FA;;;{user})(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)\
         (A;;{TRAVERSE_MASK};;;{capability})"
    )
}

/// `<drive>\phantom-sandbox\<user SID>\<persona>-<hash of the persona dir>`.
pub fn windows_scratch_target(system_drive: &str, user_sid: &str, agent_dir: &str) -> String {
    let drive = system_drive.trim_end_matches(['\\', '/']);
    // win32.basename: trailing separators stripped, split on both separators.
    let trimmed = agent_dir.trim_end_matches(['\\', '/']);
    let base = trimmed.rsplit(['\\', '/']).next().unwrap_or("");
    let slug: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .take(40)
        .collect();
    let persona = if slug.is_empty() {
        "persona".to_string()
    } else {
        slug
    };
    let digest = Sha256::digest(agent_dir.to_lowercase().as_bytes());
    let tag: String = digest.iter().take(6).map(|b| format!("{b:02x}")).collect();
    format!("{drive}\\{WINDOWS_SANDBOX_ROOT}\\{user_sid}\\{persona}-{tag}")
}

/// Make `<persona>\scratch\untrusted` a junction into `C:\phantom-sandbox`.
///
/// FAIL-OPEN SEAM: the Win32 junction/DACL work is not ported yet; returns
/// false everywhere so the profile scratch tree stays in place (never throws).
pub fn prepare_windows_untrusted_scratch(
    _untrusted_root: &std::path::Path,
    _agent_dir: &std::path::Path,
) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_names_shape_and_case_insensitive_hash() {
        // Hash is over the lowercased agent dir; the persona slug keeps case.
        let lower = windows_scratch_target("C:\\", "S-1-5-21-1", "C:\\Users\\a\\personas\\omar");
        let upper = windows_scratch_target("C:", "S-1-5-21-1", "c:\\users\\a\\PERSONAS\\OMAR");
        assert_eq!(&lower[lower.len() - 12..], &upper[upper.len() - 12..]);
        assert_eq!(lower, "C:\\phantom-sandbox\\S-1-5-21-1\\omar-6e51e4f03ec2");
        assert!(upper.contains("\\OMAR-"));
        assert!(windows_scratch_target("C:", "S-1-5-21-1", "C:\\x\\")
            .starts_with("C:\\phantom-sandbox\\S-1-5-21-1\\x-"));
        assert_eq!(
            windows_scratch_target("C:", "S", ""),
            format!(
                "C:\\phantom-sandbox\\S\\persona-{}",
                Sha256::digest(b"")
                    .iter()
                    .take(6)
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>()
            )
        );
    }

    #[test]
    fn sddl_masks_match_typescript() {
        let root = sandbox_root_sddl("S-1-15-3-1");
        assert!(root.contains("(A;;0x1200a4;;;AU)"));
        assert!(root.contains("(A;;0x100080;;;S-1-15-3-1)"));
        let user = sandbox_user_sddl("S-1-5-21-9", "S-1-15-3-1");
        assert!(user.starts_with("D:P(A;OICI;FA;;;S-1-5-21-9)"));
    }

    #[test]
    fn prepare_is_a_fail_open_noop_for_now() {
        assert!(!prepare_windows_untrusted_scratch(
            std::path::Path::new("C:\\p\\scratch\\untrusted"),
            std::path::Path::new("C:\\p")
        ));
    }
}

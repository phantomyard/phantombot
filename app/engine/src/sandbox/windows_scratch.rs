//! Windows untrusted scratch (`src/security/windowsScratch.ts`).
//!
//! Untrusted scratch moves under `<SystemDrive>\phantom-sandbox` through a
//! junction, so PowerShell and git work in the sandbox without an admin step.
//! Named and laid out exactly as the TS module; any failure fails open (the
//! profile scratch stays in place and one line is logged once).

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
/// Idempotent and cheap when already in place. Never throws: on any failure
/// the profile scratch stays (fail open) and one line is logged.
pub fn prepare_windows_untrusted_scratch(
    untrusted_root: &std::path::Path,
    agent_dir: &std::path::Path,
) -> bool {
    #[cfg(windows)]
    {
        win::prepare(untrusted_root, agent_dir)
    }
    #[cfg(not(windows))]
    {
        let _ = (untrusted_root, agent_dir);
        false
    }
}

/// Whether an owner in SDDL (`O:...`) is this user or Administrators. SDDL
/// writes the built-in Administrator (RID 500) as `LA`, not as its SID.
#[cfg(any(windows, test))]
fn owned_by(owner: &str, user_sid: &str) -> bool {
    let is = |sddl: &str| owner.eq_ignore_ascii_case(sddl);
    is(&format!("O:{user_sid}")) || is("O:BA") || (user_sid.ends_with("-500") && is("O:LA"))
}

/// `REPARSE_DATA_BUFFER` for a directory junction to `target` (MS-FSCC
/// 2.1.2.4): the substitute name is the NT path, the print name the drive path.
/// Each ends in a zero that its length must not count, or Windows refuses the
/// buffer (error 4392).
#[cfg(any(windows, test))]
fn junction_reparse_buffer(target: &str) -> Vec<u8> {
    const TAG_MOUNT_POINT: u32 = 0xA000_0003;
    let sub: Vec<u16> = format!("\\??\\{target}")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let print: Vec<u16> = target.encode_utf16().chain(std::iter::once(0)).collect();
    let sub_bytes = ((sub.len() - 1) * 2) as u16;
    let print_bytes = ((print.len() - 1) * 2) as u16;
    let data_len = 8u16 + sub_bytes + 2 + print_bytes + 2;
    let mut buf: Vec<u8> = Vec::with_capacity(8 + data_len as usize);
    buf.extend_from_slice(&TAG_MOUNT_POINT.to_le_bytes());
    buf.extend_from_slice(&data_len.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes()); // Reserved
    buf.extend_from_slice(&0u16.to_le_bytes()); // SubstituteNameOffset
    buf.extend_from_slice(&sub_bytes.to_le_bytes());
    buf.extend_from_slice(&(sub_bytes + 2).to_le_bytes()); // PrintNameOffset
    buf.extend_from_slice(&print_bytes.to_le_bytes());
    for u in sub.iter().chain(print.iter()) {
        buf.extend_from_slice(&u.to_le_bytes());
    }
    buf
}

#[cfg(windows)]
mod win {
    use super::{
        owned_by, sandbox_root_sddl, sandbox_user_sddl, windows_scratch_target,
        TRAVERSE_CAPABILITY, WINDOWS_SANDBOX_ROOT,
    };
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};

    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_USER_CLASS: u32 = 1;
    const OWNER_SECURITY_INFORMATION: u32 = 0x0000_0001;
    const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;
    const SDDL_REVISION_1: u32 = 1;

    const GENERIC_WRITE: u32 = 0x4000_0000;
    const FILE_SHARE_READ: u32 = 1;
    const FILE_SHARE_WRITE: u32 = 2;
    const FILE_SHARE_DELETE: u32 = 4;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FSCTL_SET_REPARSE_POINT: u32 = 0x0009_00A4;

    #[link(name = "advapi32")]
    extern "system" {
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl: *const u16,
            revision: u32,
            sd: *mut *mut c_void,
            size: *mut u32,
        ) -> i32;
        fn ConvertSecurityDescriptorToStringSecurityDescriptorW(
            sd: *const c_void,
            revision: u32,
            secinfo: u32,
            out: *mut *mut u16,
            len: *mut u32,
        ) -> i32;
        fn GetFileSecurityW(
            name: *const u16,
            secinfo: u32,
            sd: *mut c_void,
            len: u32,
            needed: *mut u32,
        ) -> i32;
        fn SetFileSecurityW(name: *const u16, secinfo: u32, sd: *const c_void) -> i32;
        fn OpenProcessToken(process: *mut c_void, access: u32, token: *mut *mut c_void) -> i32;
        fn GetTokenInformation(
            token: *mut c_void,
            class: u32,
            info: *mut c_void,
            len: u32,
            ret: *mut u32,
        ) -> i32;
        fn ConvertSidToStringSidW(sid: *const c_void, out: *mut *mut u16) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn CloseHandle(h: *mut c_void) -> i32;
        fn LocalFree(p: *mut c_void) -> *mut c_void;
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            sa: *mut c_void,
            disposition: u32,
            flags: u32,
            template: *mut c_void,
        ) -> *mut c_void;
        fn DeviceIoControl(
            device: *mut c_void,
            code: u32,
            in_buf: *mut c_void,
            in_len: u32,
            out_buf: *mut c_void,
            out_len: u32,
            returned: *mut u32,
            overlapped: *mut c_void,
        ) -> i32;
        fn LoadLibraryW(name: *const u16) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const i8) -> *mut c_void;
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn wide_path(p: &Path) -> Vec<u16> {
        p.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    /// Copy a LocalAlloc'ed NUL-terminated wide string, then free it.
    unsafe fn take_wide(p: *mut u16) -> String {
        let mut len = 0usize;
        while *p.add(len) != 0 {
            len += 1;
        }
        let units = std::slice::from_raw_parts(p, len);
        let s = String::from_utf16_lossy(units);
        LocalFree(p as *mut c_void);
        s
    }

    fn check(ok: i32, what: &str) -> Result<(), String> {
        if ok != 0 {
            Ok(())
        } else {
            Err(format!(
                "{what} (Win32 {})",
                std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
            ))
        }
    }

    fn sid_string(sid: *const c_void) -> Result<String, String> {
        let mut out: *mut u16 = std::ptr::null_mut();
        unsafe {
            check(ConvertSidToStringSidW(sid, &mut out), "SID string")?;
            Ok(take_wide(out))
        }
    }

    fn user_sid() -> Result<String, String> {
        let mut token: *mut c_void = std::ptr::null_mut();
        unsafe {
            check(
                OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token),
                "process token",
            )?;
        }
        let mut info = [0usize; 32];
        let mut used: u32 = 0;
        let result = unsafe {
            match check(
                GetTokenInformation(
                    token,
                    TOKEN_USER_CLASS,
                    info.as_mut_ptr() as *mut c_void,
                    (info.len() * std::mem::size_of::<usize>()) as u32,
                    &mut used,
                ),
                "token user",
            ) {
                Ok(()) => sid_string(*(info.as_ptr() as *const *const c_void)),
                Err(e) => Err(e),
            }
        };
        unsafe {
            CloseHandle(token);
        }
        result
    }

    /// `DeriveCapabilitySidsFromName` (kernelbase, Windows 10+), resolved at
    /// runtime so the build links against kernel32 alone.
    fn capability_sid() -> Result<String, String> {
        type Derive = unsafe extern "system" fn(
            *const u16,
            *mut *mut c_void,
            *mut u32,
            *mut *mut c_void,
            *mut u32,
        ) -> i32;
        let derive: Derive = unsafe {
            let module = LoadLibraryW(wide("kernelbase.dll").as_ptr());
            if module.is_null() {
                return Err(format!(
                    "traverse capability (Win32 {})",
                    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
                ));
            }
            let sym = GetProcAddress(module, c"DeriveCapabilitySidsFromName".as_ptr());
            if sym.is_null() {
                return Err(format!(
                    "traverse capability (Win32 {})",
                    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
                ));
            }
            std::mem::transmute::<*mut c_void, Derive>(sym)
        };
        let mut group_sids: *mut c_void = std::ptr::null_mut();
        let mut group_count: u32 = 0;
        let mut sids: *mut c_void = std::ptr::null_mut();
        let mut sid_count: u32 = 0;
        unsafe {
            let name = wide(TRAVERSE_CAPABILITY);
            check(
                derive(
                    name.as_ptr(),
                    &mut group_sids,
                    &mut group_count,
                    &mut sids,
                    &mut sid_count,
                ),
                "traverse capability",
            )?;
        }
        let free = |list: *mut c_void, count: u32| unsafe {
            if list.is_null() {
                return;
            }
            let array = list as *const *mut c_void;
            for i in 0..count as usize {
                LocalFree(*array.add(i));
            }
            LocalFree(list);
        };
        let result = if sid_count >= 1 {
            let first = unsafe { *(sids as *const *const c_void) };
            sid_string(first)
        } else {
            Err("traverse capability SID".to_string())
        };
        free(group_sids, group_count);
        free(sids, sid_count);
        result
    }

    /// SDDL of one part of `path`'s descriptor (1 = owner, 4 = DACL).
    fn descriptor(path: &Path, part: u32) -> Result<String, String> {
        let name = wide_path(path);
        let mut needed: u32 = 0;
        unsafe {
            GetFileSecurityW(name.as_ptr(), part, std::ptr::null_mut(), 0, &mut needed);
        }
        let size = needed;
        if size == 0 {
            return Err(format!("read security of {}", path.display()));
        }
        // SECURITY_DESCRIPTOR needs pointer alignment.
        let mut sd = vec![0usize; (size as usize).div_ceil(std::mem::size_of::<usize>())];
        unsafe {
            check(
                GetFileSecurityW(
                    name.as_ptr(),
                    part,
                    sd.as_mut_ptr() as *mut c_void,
                    size,
                    &mut needed,
                ),
                &format!("read security of {}", path.display()),
            )?;
            let mut out: *mut u16 = std::ptr::null_mut();
            check(
                ConvertSecurityDescriptorToStringSecurityDescriptorW(
                    sd.as_mut_ptr() as *const c_void,
                    SDDL_REVISION_1,
                    part,
                    &mut out,
                    std::ptr::null_mut(),
                ),
                "descriptor string",
            )?;
            Ok(take_wide(out))
        }
    }

    /// Replace the DACL. SetFileSecurityW never re-walks children.
    fn set_dacl(path: &Path, sddl: &str) -> Result<(), String> {
        let sddl_w = wide(sddl);
        let mut sd: *mut c_void = std::ptr::null_mut();
        unsafe {
            check(
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl_w.as_ptr(),
                    SDDL_REVISION_1,
                    &mut sd,
                    std::ptr::null_mut(),
                ),
                "DACL descriptor",
            )?;
        }
        let name = wide_path(path);
        let result = unsafe {
            check(
                SetFileSecurityW(name.as_ptr(), DACL_SECURITY_INFORMATION, sd),
                &format!("set DACL of {}", path.display()),
            )
        };
        unsafe {
            LocalFree(sd);
        }
        result
    }

    /// Create directory junction `link` -> `target` (absolute).
    fn create_junction(link: &Path, target: &str) -> Result<(), String> {
        // A junction is an empty folder that is told where to point.
        std::fs::create_dir(link).map_err(|e| format!("create {} ({e})", link.display()))?;
        let name = wide_path(link);
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null_mut(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                std::ptr::null_mut(),
            )
        };
        if handle == (-1isize as *mut c_void) {
            return Err(format!(
                "open {} (Win32 {})",
                link.display(),
                std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
            ));
        }
        let mut buf = super::junction_reparse_buffer(target);
        let mut returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                handle,
                FSCTL_SET_REPARSE_POINT,
                buf.as_mut_ptr() as *mut c_void,
                buf.len() as u32,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        unsafe {
            CloseHandle(handle);
        }
        if ok == 0 {
            let _ = std::fs::remove_dir(link);
            return Err(format!("junction {} (Win32 {err})", link.display()));
        }
        Ok(())
    }

    fn mkdir_if_missing(path: &Path) -> Result<bool, String> {
        match std::fs::create_dir(path) {
            Ok(()) => Ok(true),
            Err(e)
                if e.kind() == std::io::ErrorKind::AlreadyExists
                    || e.raw_os_error() == Some(183)
                    || e.raw_os_error() == Some(80) =>
            {
                Ok(false)
            }
            Err(e) => Err(format!("create {} ({e})", path.display())),
        }
    }

    fn same(a: &str, b: &str) -> bool {
        a.to_lowercase() == b.to_lowercase()
    }

    static WARNED: AtomicBool = AtomicBool::new(false);

    fn warn_once(message: &str) {
        if !WARNED.swap(true, Ordering::SeqCst) {
            eprintln!(
                "phantombot: sandbox scratch stays in the profile ({message}); \
                 PowerShell works there, git only for network commands"
            );
        }
    }

    pub(super) fn prepare(untrusted_root: &Path, agent_dir: &Path) -> bool {
        match inner(untrusted_root, agent_dir) {
            Ok(ok) => ok,
            Err(message) => {
                warn_once(&message);
                false
            }
        }
    }

    fn inner(untrusted_root: &Path, agent_dir: &Path) -> Result<bool, String> {
        let user = user_sid()?;
        let drive = std::env::var("SystemDrive")
            .ok()
            .filter(|d| !d.is_empty())
            .unwrap_or_else(|| "C:".to_string());
        let agent = agent_dir.to_string_lossy();
        let target = windows_scratch_target(&drive, &user, &agent);
        if let (Ok(a), Ok(b)) = (
            std::fs::canonicalize(untrusted_root),
            std::fs::canonicalize(&target),
        ) {
            if same(&a.to_string_lossy(), &b.to_string_lossy()) {
                return Ok(true);
            }
        }
        let capability = capability_sid()?;
        let root = std::path::PathBuf::from(format!(
            "{}\\{WINDOWS_SANDBOX_ROOT}",
            drive.trim_end_matches(['\\', '/'])
        ));
        if mkdir_if_missing(&root)? {
            set_dacl(&root, &sandbox_root_sddl(&capability))?;
        }
        let user_dir = root.join(&user);
        mkdir_if_missing(&user_dir)?;
        // Another user may have created (squatted) this folder: never use it.
        // An elevated process's new folders are owned by Administrators.
        let owner = descriptor(&user_dir, OWNER_SECURITY_INFORMATION)?;
        if !owned_by(&owner, &user) {
            return Err(format!(
                "{} is not owned by this user ({owner})",
                user_dir.display()
            ));
        }
        set_dacl(&user_dir, &sandbox_user_sddl(&user, &capability))?;
        std::fs::create_dir_all(&target).map_err(|e| format!("create {target} ({e})"))?;
        let current = match std::fs::symlink_metadata(untrusted_root) {
            Ok(meta) => Some(meta),
            Err(_) => {
                let parent = untrusted_root.parent().unwrap_or(Path::new("."));
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("create {} ({e})", parent.display()))?;
                None
            }
        };
        if let Some(meta) = current {
            // A real dir still holding a running turn's files: switch next time.
            if !meta.file_type().is_symlink() {
                let mut entries = std::fs::read_dir(untrusted_root)
                    .map_err(|e| format!("read {} ({e})", untrusted_root.display()))?;
                if entries.next().is_some() {
                    return Ok(false);
                }
            }
            std::fs::remove_dir(untrusted_root)
                .map_err(|e| format!("remove {} ({e})", untrusted_root.display()))?;
        }
        create_junction(untrusted_root, &target)?;
        Ok(true)
    }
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
    fn a_scratch_folder_belongs_to_the_user_or_administrators() {
        let user = "S-1-5-21-1-2-3-1001";
        assert!(owned_by("O:S-1-5-21-1-2-3-1001", user));
        assert!(owned_by("O:BA", user));
        assert!(!owned_by("O:S-1-5-21-1-2-3-1002", user));
        assert!(!owned_by("O:LA", user));
        assert!(owned_by("O:LA", "S-1-5-21-1-2-3-500"));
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
    fn junction_buffer_is_a_mount_point_to_the_target() {
        let buf = junction_reparse_buffer("C:\\phantom-sandbox\\S-1\\omar-abc");
        let u32_at = |at: usize| u32::from_le_bytes(buf[at..at + 4].try_into().unwrap());
        let u16_at = |at: usize| u16::from_le_bytes(buf[at..at + 2].try_into().unwrap());
        assert_eq!(u32_at(0), 0xA000_0003);
        let data_len = u16_at(4) as usize;
        let (sub_len, print_len) = (u16_at(10) as usize, u16_at(14) as usize);
        // Both terminators are in the data, in neither length.
        assert_eq!(data_len, 8 + sub_len + 2 + print_len + 2);
        assert_eq!(8 + data_len, buf.len());
        assert_eq!(u16_at(8), 0); // SubstituteNameOffset
        assert_eq!(u16_at(12) as usize, sub_len + 2); // PrintNameOffset
        let wide_at = |at: usize, units: usize| {
            fn u16_from(buf: &[u8], at: usize) -> u16 {
                u16::from_le_bytes([buf[at], buf[at + 1]])
            }
            let mut v = Vec::new();
            for i in 0..units {
                v.push(u16_from(&buf, at + i * 2));
            }
            String::from_utf16(&v).unwrap()
        };
        let sub = wide_at(16, sub_len / 2 + 1);
        let print = wide_at(16 + sub_len + 2, print_len / 2 + 1);
        assert_eq!(sub, "\\??\\C:\\phantom-sandbox\\S-1\\omar-abc\0");
        assert_eq!(print, "C:\\phantom-sandbox\\S-1\\omar-abc\0");
    }

    #[cfg(not(windows))]
    #[test]
    fn prepare_is_a_noop_off_windows() {
        assert!(!prepare_windows_untrusted_scratch(
            std::path::Path::new("C:\\p\\scratch\\untrusted"),
            std::path::Path::new("C:\\p")
        ));
    }
}

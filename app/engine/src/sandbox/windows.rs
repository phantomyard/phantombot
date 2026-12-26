//! Windows' built-in AppContainer + kill-on-close Job (`src/security/windows.ts`).
//!
//! The platform-independent helpers (drive letters, stale-drive detection,
//! traverse ACE splicing, profile naming, NUL DACL check) are pure and tested
//! everywhere. The launcher itself is Win32 FFI and runs only in the clean
//! `__sandbox_exec` child on Windows.

use sha2::{Digest, Sha256};

pub use super::windows_scratch::{TRAVERSE_CAPABILITY, TRAVERSE_MASK};

/// Free drive letters, Z: first; A:-C: are never used.
pub fn free_drive_letters(logical_drives: u32) -> Vec<String> {
    let mut out = Vec::new();
    for i in (3..=25).rev() {
        if logical_drives & (1 << i) == 0 {
            out.push(format!("{}:", (b'A' + i as u8) as char));
        }
    }
    out
}

/// A drive-letter target left behind by a killed launcher (workspace gone).
pub fn is_stale_sandbox_drive(targets: &[String], exists: impl Fn(&str) -> bool) -> bool {
    if targets.len() != 1 || !targets[0].starts_with("\\??\\") {
        return false;
    }
    let path = &targets[0][4..];
    let lower = path.to_ascii_lowercase();
    let ours = lower.contains("\\phantom-sandbox")
        || lower.contains("\\scratch\\untrusted")
        || lower.contains("\\sandbox\\run-");
    ours && !exists(path)
}

/// Every parent of `folder`, drive root first, excluding `folder` itself.
pub fn windows_parents(folder: &str) -> Vec<String> {
    let trimmed = folder.trim_end_matches(['\\', '/']);
    let parts: Vec<&str> = trimmed
        .split(['\\', '/'])
        .filter(|s| !s.is_empty())
        .collect();
    if parts.len() < 2 {
        return Vec::new();
    }
    let drive = parts[0];
    let bytes = drive.as_bytes();
    if bytes.len() != 2 || bytes[1] != b':' || !bytes[0].is_ascii_alphabetic() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for i in 1..parts.len() {
        if i == 1 {
            out.push(format!("{drive}\\"));
        } else {
            out.push(format!("{}\\{}", drive, parts[1..i].join("\\")));
        }
    }
    out
}

/// The DACL SDDL with one explicit, non-inheritable traverse ACE for
/// `capability`, placed after the explicit ACEs (canonical order). Unchanged
/// when the ACE is already there or the DACL is absent/NULL.
pub fn with_traverse_ace(sddl: &str, capability: &str) -> String {
    let ace = format!("(A;;{TRAVERSE_MASK};;;{capability})");
    let Some(rest) = sddl.strip_prefix("D:") else {
        return sddl.to_string();
    };
    let flags_len = rest.bytes().take_while(|b| b.is_ascii_uppercase()).count();
    let (flags, tail) = rest.split_at(flags_len);
    // Tail must be a (possibly empty) run of `(...)` groups with no nesting.
    let mut aces: Vec<&str> = Vec::new();
    let mut rest_tail = tail;
    while !rest_tail.is_empty() {
        let Some(body) = rest_tail.strip_prefix('(') else {
            return sddl.to_string();
        };
        let Some(close) = body.find(')') else {
            return sddl.to_string();
        };
        if body[..close].contains('(') {
            return sddl.to_string();
        }
        aces.push(&rest_tail[..close + 2]);
        rest_tail = &body[close + 1..];
    }
    if tail
        .to_ascii_uppercase()
        .contains(&ace.to_ascii_uppercase())
    {
        return sddl.to_string();
    }
    if aces.is_empty() {
        return sddl.to_string();
    }
    let inherited = aces.iter().position(|a| {
        // /^\([^;]*;[^;]*ID/ — the ACE type field then the flags field ends in ID.
        let inner = &a[1..];
        let Some(p1) = inner.find(';') else {
            return false;
        };
        let Some(p2) = inner[p1 + 1..].find(';') else {
            return false;
        };
        inner[p1 + 1..p1 + 1 + p2].contains("ID")
    });
    let at = inherited.unwrap_or(aces.len());
    let mut joined = String::new();
    for (i, a) in aces.iter().enumerate() {
        if i == at {
            joined.push_str(&ace);
        }
        joined.push_str(a);
    }
    if at == aces.len() {
        joined.push_str(&ace);
    }
    format!("D:{flags}{joined}")
}

/// Strips a Windows verbatim prefix (`\\?\C:\...` → `C:\...`,
/// `\\?\UNC\s\share` → `\\s\share`), matching what Node's `realpathSync`
/// returns so canonicalized paths hash the same in creation and deletion.
pub fn strip_verbatim_prefix(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        path.to_string()
    }
}

/// The AppContainer profile name for a workspace (lowercased hash prefix).
pub fn windows_profile_name(workspace: &str) -> String {
    let normalized = strip_verbatim_prefix(workspace);
    let digest = Sha256::digest(normalized.to_lowercase().as_bytes());
    let hex: String = digest.iter().take(16).map(|b| format!("{b:02x}")).collect();
    format!("Phantombot.{hex}")
}

/// True when the NUL device's DACL lets AppContainers (ALL APPLICATION
/// PACKAGES) read and write it. git (and most MSYS/mingw tools) open NUL on
/// every start, so without this grant they cannot run inside the sandbox.
pub fn nul_grants_app_containers(sddl: &str) -> bool {
    let dacl = sddl.split("S:").next().unwrap_or("");
    let mut rest = dacl;
    while let Some(open) = rest.find('(') {
        let after = &rest[open + 1..];
        let Some(close) = after.find(')') else {
            break;
        };
        let ace = &after[..close];
        rest = &after[close + 1..];
        let fields: Vec<&str> = ace.split(';').collect();
        if fields.len() != 6 {
            continue;
        }
        if !fields[0].eq_ignore_ascii_case("A") {
            continue;
        }
        if !fields[3].is_empty() || !fields[4].is_empty() {
            continue;
        }
        if !(fields[5].eq_ignore_ascii_case("AC") || fields[5].eq_ignore_ascii_case("S-1-15-2-1")) {
            continue;
        }
        let rights = fields[2].to_ascii_uppercase();
        if rights == "FA" || rights == "GA" {
            return true;
        }
        if rights.contains("GR") && rights.contains("GW") {
            return true;
        }
        if let Some(hex) = rights.strip_prefix("0X") {
            if !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                if let Ok(value) = u64::from_str_radix(hex, 16) {
                    if value & 0x3 == 0x3 {
                        return true;
                    }
                }
            }
        }
    }
    false
}

static APP_CONTAINER_USABLE: std::sync::atomic::AtomicI8 = std::sync::atomic::AtomicI8::new(-1);

/// Test seam only: forces the NUL check result (None = real check).
pub fn set_windows_app_container_usable_for_tests(v: Option<bool>) {
    use std::sync::atomic::Ordering;
    APP_CONTAINER_USABLE.store(
        match v {
            Some(true) => 1,
            Some(false) => 0,
            None => -1,
        },
        Ordering::SeqCst,
    );
}

/// Reads NUL's DACL once per process; fails open (false) on any error.
pub fn windows_app_container_usable() -> bool {
    use std::sync::atomic::Ordering;
    let cached = APP_CONTAINER_USABLE.load(Ordering::SeqCst);
    if cached != -1 {
        return cached == 1;
    }
    // Forcing ON only makes runs stricter (CI exercises the shipped launcher on
    // builds whose NUL is closed). PHANTOMBOT_ is reserved: secrets can't set it.
    if std::env::var("PHANTOMBOT_WINDOWS_APPCONTAINER").as_deref() == Ok("force") {
        APP_CONTAINER_USABLE.store(1, Ordering::SeqCst);
        return true;
    }
    let usable = real_app_container_usable();
    APP_CONTAINER_USABLE.store(if usable { 1 } else { 0 }, Ordering::SeqCst);
    usable
}

#[cfg(not(windows))]
fn real_app_container_usable() -> bool {
    false
}

#[cfg(windows)]
fn real_app_container_usable() -> bool {
    win::app_container_usable().unwrap_or(false)
}

/// `deleteWindowsProfile`: best-effort AppContainer profile removal.
pub fn delete_windows_profile(workspace: &str) {
    #[cfg(windows)]
    win::delete_profile(&windows_profile_name(workspace));
    let _ = workspace;
}

/// Executed in a clean launcher subprocess; only stdio handles are inherited.
/// Returns the command's exit code.
pub fn windows_sandbox(workspace: &str, command: &str) -> Result<i32, String> {
    #[cfg(windows)]
    {
        win::sandbox(workspace, command)
    }
    #[cfg(not(windows))]
    {
        let _ = (workspace, command);
        Err("sandbox unavailable on this platform".to_string())
    }
}

/// `JOB_OBJECT_LIMIT_*` flags `src/security/windows.ts` writes into the job
/// (0x2000 | 0x200 | 0x8). `JobMemoryLimit` (2 GiB) is enforced only while
/// `JOB_OBJECT_LIMIT_JOB_MEMORY` is on, so the flag and the field travel together.
pub const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;
pub const JOB_OBJECT_LIMIT_JOB_MEMORY: u32 = 0x200;
pub const JOB_OBJECT_LIMIT_ACTIVE_PROCESS: u32 = 0x8;
pub const JOB_OBJECT_LIMIT_FLAGS: u32 = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
    | JOB_OBJECT_LIMIT_JOB_MEMORY
    | JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
pub const ACTIVE_PROCESS_LIMIT: u32 = 128;
pub const JOB_MEMORY_LIMIT_BYTES: usize = 2 * 1024 * 1024 * 1024;

/// Win32 `JOBOBJECT_BASIC_LIMIT_INFORMATION` layout (64-bit field sizes).
#[repr(C)]
pub struct JobObjectBasicLimitInformation {
    pub per_process_user_time_limit: i64,
    pub per_job_user_time_limit: i64,
    pub limit_flags: u32,
    pub minimum_working_set_size: usize,
    pub maximum_working_set_size: usize,
    pub active_process_limit: u32,
    pub affinity: usize,
    pub priority_class: u32,
    pub scheduling_class: u32,
}

/// Win32 `IO_COUNTERS` layout.
#[repr(C)]
pub struct IoCounters {
    pub read_operation_count: u64,
    pub write_operation_count: u64,
    pub other_operation_count: u64,
    pub read_transfer_count: u64,
    pub write_transfer_count: u64,
    pub other_transfer_count: u64,
}

/// Win32 `JOBOBJECT_EXTENDED_LIMIT_INFORMATION` layout (144 bytes on 64-bit).
#[repr(C)]
pub struct JobObjectExtendedLimitInformation {
    pub basic_limit_information: JobObjectBasicLimitInformation,
    pub io_info: IoCounters,
    pub process_memory_limit: usize,
    pub job_memory_limit: usize,
    pub peak_process_memory_used: usize,
    pub peak_job_memory_used: usize,
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::ffi::c_void;
    use std::path::Path;

    const GENERIC_ALL: u32 = 0x10000000;
    const WINSTA_ALL_ACCESS: u32 = 0x37f;
    const SDDL_REVISION_1: u32 = 1;
    const DACL_SECURITY_INFORMATION: u32 = 4;
    const LABEL_SECURITY_INFORMATION: u32 = 0x10;
    const SE_FILE_OBJECT: u32 = 1;
    const SE_KERNEL_OBJECT: u32 = 6;
    const TOKEN_QUERY: u32 = 0x8;
    const TOKEN_USER_CLASS: u32 = 1;
    const GRANT_ACCESS: u32 = 1;
    const TRUSTEE_IS_WELL_KNOWN_GROUP: u32 = 5;
    const OBJECT_INHERIT_ACE: u32 = 1;
    const CONTAINER_INHERIT_ACE: u32 = 2;
    const STARTF_USESTDHANDLES: u32 = 0x100;
    const CREATE_SUSPENDED: u32 = 0x4;
    const CREATE_UNICODE_ENVIRONMENT: u32 = 0x400;
    const EXTENDED_STARTUPINFO_PRESENT: u32 = 0x80000;
    const PROC_THREAD_ATTRIBUTE_HANDLE_LIST: usize = 0x20002;
    const PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES: usize = 0x20009;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
    const RAW: u32 = 1;
    const REMOVE: u32 = 2;
    const EXACT: u32 = 4;
    const QUIET: u32 = 8;

    #[repr(C)]
    struct SidAndAttributes {
        sid: *mut c_void,
        attributes: u32,
    }

    #[repr(C)]
    struct SecurityCapabilities {
        app_container_sid: *mut c_void,
        capabilities: *mut SidAndAttributes,
        capability_count: u32,
        /// Must be zero, or Windows refuses the structure (error 87).
        reserved: u32,
    }

    #[repr(C)]
    struct TrusteeW {
        p_multiple_trustee: *mut c_void,
        multiple_trustee_operation: u32,
        trustee_form: u32,
        trustee_type: u32,
        ptstr_name: *mut c_void,
    }

    #[repr(C)]
    struct ExplicitAccessW {
        grf_access_permissions: u32,
        grf_access_mode: u32,
        grf_inheritance: u32,
        _pad: u32,
        trustee: TrusteeW,
    }

    #[repr(C)]
    struct StartupInfoW {
        cb: u32,
        lp_reserved: *mut u16,
        lp_desktop: *mut u16,
        lp_title: *mut u16,
        dw_x: u32,
        dw_y: u32,
        dw_x_size: u32,
        dw_y_size: u32,
        dw_x_count_chars: u32,
        dw_y_count_chars: u32,
        dw_fill_attribute: u32,
        dw_flags: u32,
        w_show_window: u16,
        cb_reserved2: u16,
        lp_reserved2: *mut c_void,
        h_std_input: *mut c_void,
        h_std_output: *mut c_void,
        h_std_error: *mut c_void,
        lp_attribute_list: *mut c_void,
    }

    #[repr(C)]
    struct ProcessInformation {
        h_process: *mut c_void,
        h_thread: *mut c_void,
        dw_process_id: u32,
        dw_thread_id: u32,
    }

    type CreateAppContainerProfileFn = unsafe extern "system" fn(
        *const u16,
        *const u16,
        *const u16,
        *const c_void,
        u32,
        *mut *mut c_void,
    ) -> i32;
    type DeriveAppContainerSidFn = unsafe extern "system" fn(*const u16, *mut *mut c_void) -> i32;
    type DeleteAppContainerProfileFn = unsafe extern "system" fn(*const u16) -> i32;
    type DeriveCapabilitySidsFn = unsafe extern "system" fn(
        *const u16,
        *mut *mut c_void,
        *mut u32,
        *mut *mut c_void,
        *mut u32,
    ) -> i32;

    #[link(name = "advapi32")]
    extern "system" {
        fn GetNamedSecurityInfoW(
            name: *const u16,
            object_type: u32,
            security_info: u32,
            owner: *mut *mut c_void,
            group: *mut *mut c_void,
            dacl: *mut *mut c_void,
            sacl: *mut *mut c_void,
            sd: *mut *mut c_void,
        ) -> u32;
        fn SetNamedSecurityInfoW(
            name: *mut u16,
            object_type: u32,
            security_info: u32,
            owner: *const c_void,
            group: *const c_void,
            dacl: *const c_void,
            sacl: *const c_void,
        ) -> u32;
        fn SetEntriesInAclW(
            count: u32,
            entries: *const ExplicitAccessW,
            old_acl: *const c_void,
            new_acl: *mut *mut c_void,
        ) -> u32;
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl: *const u16,
            revision: u32,
            sd: *mut *mut c_void,
            size: *mut u32,
        ) -> i32;
        fn SetFileSecurityW(name: *const u16, info: u32, sd: *const c_void) -> i32;
        fn FreeSid(sid: *mut c_void) -> *mut c_void;
        fn ConvertStringSidToSidW(s: *const u16, sid: *mut *mut c_void) -> i32;
        fn ConvertSidToStringSidW(sid: *const c_void, out: *mut *mut u16) -> i32;
        fn ConvertSecurityDescriptorToStringSecurityDescriptorW(
            sd: *const c_void,
            revision: u32,
            info: u32,
            out: *mut *mut u16,
            len: *mut u32,
        ) -> i32;
        fn GetFileSecurityW(
            name: *const u16,
            info: u32,
            sd: *mut c_void,
            len: u32,
            needed: *mut u32,
        ) -> i32;
        fn OpenProcessToken(process: *mut c_void, access: u32, token: *mut *mut c_void) -> i32;
        fn GetTokenInformation(
            token: *mut c_void,
            class: u32,
            info: *mut c_void,
            len: u32,
            used: *mut u32,
        ) -> i32;
        fn GetSecurityInfo(
            handle: *mut c_void,
            object_type: u32,
            info: u32,
            owner: *mut *mut c_void,
            group: *mut *mut c_void,
            dacl: *mut *mut c_void,
            sacl: *mut *mut c_void,
            sd: *mut *mut c_void,
        ) -> u32;
    }

    #[link(name = "user32")]
    extern "system" {
        fn GetProcessWindowStation() -> *mut c_void;
        fn SetProcessWindowStation(station: *mut c_void) -> i32;
        fn CreateWindowStationW(
            name: *const u16,
            flags: u32,
            access: u32,
            sa: *const c_void,
        ) -> *mut c_void;
        fn CreateDesktopW(
            name: *const u16,
            device: *const u16,
            devmode: *const c_void,
            flags: u32,
            access: u32,
            sa: *const c_void,
        ) -> *mut c_void;
        fn CloseDesktop(desktop: *mut c_void) -> i32;
        fn CloseWindowStation(station: *mut c_void) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn LocalFree(p: *mut c_void) -> *mut c_void;
        fn InitializeProcThreadAttributeList(
            list: *mut c_void,
            count: u32,
            flags: u32,
            size: *mut usize,
        ) -> i32;
        fn UpdateProcThreadAttribute(
            list: *mut c_void,
            flags: u32,
            attribute: usize,
            value: *const c_void,
            size: usize,
            previous: *mut c_void,
            return_size: *mut usize,
        ) -> i32;
        fn DeleteProcThreadAttributeList(list: *mut c_void);
        fn CreateProcessW(
            app: *const u16,
            command_line: *mut u16,
            process_attrs: *const c_void,
            thread_attrs: *const c_void,
            inherit_handles: i32,
            creation_flags: u32,
            env: *const c_void,
            cwd: *const u16,
            startup: *mut StartupInfoW,
            info: *mut ProcessInformation,
        ) -> i32;
        fn GetStdHandle(index: i32) -> *mut c_void;
        fn SetHandleInformation(handle: *mut c_void, mask: u32, flags: u32) -> i32;
        fn CreateJobObjectW(sa: *const c_void, name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(
            job: *mut c_void,
            class: u32,
            info: *const c_void,
            len: u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
        fn ResumeThread(thread: *mut c_void) -> u32;
        fn WaitForSingleObject(handle: *mut c_void, ms: u32) -> u32;
        fn GetExitCodeProcess(process: *mut c_void, code: *mut u32) -> i32;
        fn TerminateProcess(process: *mut c_void, code: u32) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn GetCurrentProcess() -> *mut c_void;
        fn GetLongPathNameW(short: *const u16, long: *mut u16, len: u32) -> u32;
        fn DefineDosDeviceW(flags: u32, device: *const u16, target: *const u16) -> i32;
        fn QueryDosDeviceW(device: *const u16, target: *mut u16, len: u32) -> u32;
        fn GetLogicalDrives() -> u32;
        fn CreateMutexW(sa: *const c_void, initial: i32, name: *const u16) -> *mut c_void;
        fn ReleaseMutex(mutex: *mut c_void) -> i32;
        fn LoadLibraryW(name: *const u16) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const i8) -> *mut c_void;
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            sa: *const c_void,
            disposition: u32,
            flags: u32,
            template: *mut c_void,
        ) -> *mut c_void;
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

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

    fn last_error() -> u32 {
        std::io::Error::last_os_error().raw_os_error().unwrap_or(0) as u32
    }

    fn check(ok: bool, operation: &str) -> Result<(), String> {
        if ok {
            Ok(())
        } else {
            Err(format!(
                "sandbox unavailable: {operation} (Win32 {})",
                last_error()
            ))
        }
    }

    fn load_proc(module: &str, name: &std::ffi::CStr) -> Result<*mut c_void, String> {
        unsafe {
            let handle = LoadLibraryW(wide(module).as_ptr());
            if handle.is_null() {
                return Err(format!(
                    "sandbox unavailable: {module} (Win32 {})",
                    last_error()
                ));
            }
            let sym = GetProcAddress(handle, name.as_ptr());
            if sym.is_null() {
                return Err(format!(
                    "sandbox unavailable: {module}!{} (Win32 {})",
                    name.to_string_lossy(),
                    last_error()
                ));
            }
            Ok(sym)
        }
    }

    /// `windowsSandbox` (`windows.ts`): the AppContainer launcher.
    pub fn sandbox(given: &str, command: &str) -> Result<i32, String> {
        let home = super::super::neutral_sandbox_home().map_err(|e| e.to_string())?;
        let result = sandbox_in_home(given, command, &home);
        super::super::discard_sandbox_home(&home);
        result
    }

    fn sandbox_in_home(given: &str, command: &str, home: &Path) -> Result<i32, String> {
        if !matches!(std::env::consts::ARCH, "x86_64" | "aarch64") {
            return Err("unsupported Windows sandbox architecture".to_string());
        }
        let given_w = wide(given);
        let workspace = unsafe {
            let mut out = vec![0u16; 32768];
            let n = GetLongPathNameW(given_w.as_ptr(), out.as_mut_ptr(), 32768);
            if n > 0 && n < 32768 {
                String::from_utf16_lossy(&out[..n as usize])
            } else {
                given.to_string()
            }
        };
        let ws_w = wide(&workspace);

        // Profile: create once, derive its SID on every later run.
        let create_profile: CreateAppContainerProfileFn =
            unsafe { std::mem::transmute(load_proc("userenv.dll", c"CreateAppContainerProfile")?) };
        let derive_container: DeriveAppContainerSidFn = unsafe {
            std::mem::transmute(load_proc(
                "userenv.dll",
                c"DeriveAppContainerSidFromAppContainerName",
            )?)
        };
        let name = wide(&super::windows_profile_name(given));
        let mut sid_out: *mut c_void = std::ptr::null_mut();
        let created = unsafe {
            create_profile(
                name.as_ptr(),
                name.as_ptr(),
                name.as_ptr(),
                std::ptr::null(),
                0,
                &mut sid_out,
            ) == 0
        };
        if !created && unsafe { derive_container(name.as_ptr(), &mut sid_out) } != 0 {
            return Err("sandbox unavailable: AppContainer profile".to_string());
        }
        let sid = sid_out;
        check(!sid.is_null(), "AppContainer SID")?;

        let mut net_sid: *mut c_void = std::ptr::null_mut();
        let result = (|| -> Result<i32, String> {
            if created {
                configure_new_workspace(&workspace, &ws_w, sid)?;
            }
            // Anything that loads user32 dies with STATUS_DLL_INIT_FAILED
            // unless the AppContainer can open its window station and desktop.
            // Private per run; fail open.
            let surface = private_desktop(sid).ok();
            let drive = map_drive(&workspace);
            let traverse = traverse_capability()?;
            grant_parents(&workspace, &traverse.text);
            launch(
                &workspace,
                command,
                home,
                sid,
                traverse.sid,
                surface.as_ref(),
                drive.as_ref(),
                &mut net_sid,
            )
        })();
        if !net_sid.is_null() {
            unsafe {
                LocalFree(net_sid);
            }
        }
        unsafe {
            FreeSid(sid);
        }
        result
    }

    fn configure_new_workspace(
        workspace: &str,
        ws_w: &[u16],
        sid: *mut c_void,
    ) -> Result<(), String> {
        let mut old_acl: *mut c_void = std::ptr::null_mut();
        let mut descriptor: *mut c_void = std::ptr::null_mut();
        let status = unsafe {
            GetNamedSecurityInfoW(
                ws_w.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut old_acl,
                std::ptr::null_mut(),
                &mut descriptor,
            )
        };
        check(status == 0, "read workspace ACL")?;
        let mut acl: *mut c_void = std::ptr::null_mut();
        let entry = ExplicitAccessW {
            grf_access_permissions: 0x1301bf,
            grf_access_mode: GRANT_ACCESS,
            grf_inheritance: OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE,
            _pad: 0,
            trustee: TrusteeW {
                p_multiple_trustee: std::ptr::null_mut(),
                multiple_trustee_operation: 0,
                trustee_form: 0,
                trustee_type: TRUSTEE_IS_WELL_KNOWN_GROUP,
                ptstr_name: sid,
            },
        };
        let entry_result = (|| -> Result<(), String> {
            check(
                unsafe { SetEntriesInAclW(1, &entry, old_acl, &mut acl) } == 0,
                "workspace ACL entry",
            )?;
            let mut name = wide(workspace);
            check(
                unsafe {
                    SetNamedSecurityInfoW(
                        name.as_mut_ptr(),
                        SE_FILE_OBJECT,
                        DACL_SECURITY_INFORMATION,
                        std::ptr::null(),
                        std::ptr::null(),
                        acl,
                        std::ptr::null(),
                    )
                } == 0,
                "workspace ACL",
            )
        })();
        unsafe {
            if !acl.is_null() {
                LocalFree(acl);
            }
            if !descriptor.is_null() {
                LocalFree(descriptor);
            }
        }
        entry_result?;
        let low = security_descriptor("S:(ML;OICI;NW;;;LW)").map_err(|e| e.to_string())?;
        let integrity = check(
            unsafe { SetFileSecurityW(ws_w.as_ptr(), LABEL_SECURITY_INFORMATION, low) } != 0,
            "workspace integrity",
        );
        unsafe {
            LocalFree(low);
        }
        integrity
    }

    fn security_descriptor(sddl: &str) -> Result<*mut c_void, String> {
        let mut sd: *mut c_void = std::ptr::null_mut();
        let sddl_w = wide(sddl);
        check(
            unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl_w.as_ptr(),
                    SDDL_REVISION_1,
                    &mut sd,
                    std::ptr::null_mut(),
                ) != 0
            },
            "security descriptor",
        )?;
        Ok(sd)
    }

    fn sid_string(sid: *const c_void) -> Result<String, String> {
        let mut out: *mut u16 = std::ptr::null_mut();
        check(
            unsafe { ConvertSidToStringSidW(sid, &mut out) } != 0,
            "SID string",
        )?;
        Ok(unsafe { take_wide(out) })
    }

    fn user_sid() -> Result<String, String> {
        let mut token: *mut c_void = std::ptr::null_mut();
        check(
            unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } != 0,
            "process token",
        )?;
        let mut info = [0usize; 32];
        let mut used: u32 = 0;
        let result = unsafe {
            if GetTokenInformation(
                token,
                TOKEN_USER_CLASS,
                info.as_mut_ptr() as *mut c_void,
                (info.len() * std::mem::size_of::<usize>()) as u32,
                &mut used,
            ) != 0
            {
                sid_string(*(info.as_ptr() as *const *const c_void))
            } else {
                Err(format!(
                    "sandbox unavailable: token user (Win32 {})",
                    last_error()
                ))
            }
        };
        unsafe {
            CloseHandle(token);
        }
        result
    }

    struct Surface {
        name: Vec<u16>,
        desktop: *mut c_void,
        station: *mut c_void,
    }

    impl Drop for Surface {
        fn drop(&mut self) {
            unsafe {
                CloseDesktop(self.desktop);
                CloseWindowStation(self.station);
            }
        }
    }

    fn private_desktop(container: *mut c_void) -> Result<Surface, String> {
        let sddl = format!(
            "D:P(A;;GA;;;{})(A;;GA;;;{})(A;;GA;;;SY)S:(ML;;NW;;;LW)",
            user_sid()?,
            sid_string(container)?
        );
        let descriptor = security_descriptor(&sddl)?;
        // SECURITY_ATTRIBUTES: nLength (u32), lpSecurityDescriptor (ptr), bInheritHandle.
        let mut sa = [0u8; 24];
        sa[0..4].copy_from_slice(&24u32.to_le_bytes());
        sa[8..16].copy_from_slice(&(descriptor as usize as u64).to_le_bytes());
        let station_name = format!(
            "Phantombot-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0)
                ^ (descriptor as usize as u64)
        );
        let station_w = wide(&station_name);
        let previous = unsafe { GetProcessWindowStation() };
        let mut winsta: *mut c_void = std::ptr::null_mut();
        let mut desktop: *mut c_void = std::ptr::null_mut();
        let result = (|| -> Result<(), String> {
            winsta = unsafe {
                CreateWindowStationW(
                    station_w.as_ptr(),
                    0,
                    WINSTA_ALL_ACCESS,
                    sa.as_ptr() as *const c_void,
                )
            };
            check(!winsta.is_null(), "window station")?;
            check(
                unsafe { SetProcessWindowStation(winsta) } != 0,
                "enter window station",
            )?;
            let created = unsafe {
                CreateDesktopW(
                    wide("Default").as_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                    GENERIC_ALL,
                    sa.as_ptr() as *const c_void,
                )
            };
            unsafe {
                if !previous.is_null() {
                    SetProcessWindowStation(previous);
                }
            }
            desktop = created;
            check(!desktop.is_null(), "desktop")
        })();
        unsafe {
            LocalFree(descriptor);
        }
        if let Err(e) = result {
            unsafe {
                if !desktop.is_null() {
                    CloseDesktop(desktop);
                }
                if !winsta.is_null() {
                    CloseWindowStation(winsta);
                }
            }
            return Err(e);
        }
        Ok(Surface {
            name: wide(&format!("{station_name}\\Default")),
            desktop,
            station: winsta,
        })
    }

    struct TraverseCapability {
        sid: *mut c_void,
        text: String,
        list: *mut c_void,
        count: u32,
    }

    impl Drop for TraverseCapability {
        fn drop(&mut self) {
            unsafe {
                free_sid_list(self.list, self.count);
            }
        }
    }

    unsafe fn free_sid_list(list: *mut c_void, count: u32) {
        if list.is_null() {
            return;
        }
        let array = list as *const *mut c_void;
        for i in 0..count as usize {
            LocalFree(*array.add(i));
        }
        LocalFree(list);
    }

    fn traverse_capability() -> Result<TraverseCapability, String> {
        let derive: DeriveCapabilitySidsFn = unsafe {
            std::mem::transmute(load_proc(
                "kernelbase.dll",
                c"DeriveCapabilitySidsFromName",
            )?)
        };
        let mut group_sids: *mut c_void = std::ptr::null_mut();
        let mut group_count: u32 = 0;
        let mut sids: *mut c_void = std::ptr::null_mut();
        let mut sid_count: u32 = 0;
        let name = wide(TRAVERSE_CAPABILITY);
        check(
            unsafe {
                derive(
                    name.as_ptr(),
                    &mut group_sids,
                    &mut group_count,
                    &mut sids,
                    &mut sid_count,
                )
            } != 0,
            "traverse capability",
        )?;
        unsafe {
            free_sid_list(group_sids, group_count);
        }
        if sid_count < 1 {
            unsafe {
                free_sid_list(sids, sid_count);
            }
            return Err("sandbox unavailable: traverse capability SID".to_string());
        }
        let capability = unsafe { *(sids as *const *mut c_void) };
        let text = sid_string(capability)?;
        Ok(TraverseCapability {
            sid: capability,
            text,
            list: sids,
            count: sid_count,
        })
    }

    fn read_dacl(path: &str) -> Option<String> {
        let name_w = wide(path);
        let mut needed: u32 = 0;
        unsafe {
            GetFileSecurityW(
                name_w.as_ptr(),
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                0,
                &mut needed,
            );
        }
        let size = needed;
        if size == 0 {
            return None;
        }
        let mut sd = vec![0usize; (size as usize).div_ceil(std::mem::size_of::<usize>())];
        unsafe {
            if GetFileSecurityW(
                name_w.as_ptr(),
                DACL_SECURITY_INFORMATION,
                sd.as_mut_ptr() as *mut c_void,
                size,
                &mut needed,
            ) == 0
            {
                return None;
            }
            let mut out: *mut u16 = std::ptr::null_mut();
            if ConvertSecurityDescriptorToStringSecurityDescriptorW(
                sd.as_mut_ptr() as *const c_void,
                SDDL_REVISION_1,
                DACL_SECURITY_INFORMATION,
                &mut out,
                std::ptr::null_mut(),
            ) == 0
            {
                return None;
            }
            Some(take_wide(out))
        }
    }

    fn grant_parents(folder: &str, capability: &str) {
        for parent in super::windows_parents(folder) {
            let lower = parent.to_ascii_lowercase();
            if !(lower.contains("\\phantom-sandbox\\") || lower.ends_with("\\phantom-sandbox")) {
                continue;
            }
            let Some(sddl) = read_dacl(&parent) else {
                continue;
            };
            let next = super::with_traverse_ace(&sddl, capability);
            if next == sddl {
                continue;
            }
            let Ok(descriptor) = security_descriptor(&next) else {
                continue;
            };
            unsafe {
                SetFileSecurityW(
                    wide(&parent).as_ptr(),
                    DACL_SECURITY_INFORMATION,
                    descriptor,
                );
                LocalFree(descriptor);
            }
        }
    }

    struct DriveMap {
        root: String,
        letter: String,
        target: String,
    }

    impl Drop for DriveMap {
        fn drop(&mut self) {
            unsafe {
                DefineDosDeviceW(
                    RAW | REMOVE | EXACT | QUIET,
                    wide(&self.letter).as_ptr(),
                    wide(&self.target).as_ptr(),
                );
            }
        }
    }

    fn drive_targets(letter: &str) -> Vec<String> {
        let mut out = vec![0u16; 32768];
        let n = unsafe { QueryDosDeviceW(wide(letter).as_ptr(), out.as_mut_ptr(), 32768) };
        if n == 0 {
            return Vec::new();
        }
        out[..n as usize]
            .split(|u| *u == 0)
            .filter(|s| !s.is_empty())
            .map(String::from_utf16_lossy)
            .collect()
    }

    fn map_drive(workspace: &str) -> Option<DriveMap> {
        let target = format!("\\??\\{workspace}");
        let mutex = unsafe {
            CreateMutexW(
                std::ptr::null(),
                0,
                wide("Local\\phantombot-sandbox-drive").as_ptr(),
            )
        };
        if !mutex.is_null() {
            unsafe {
                WaitForSingleObject(mutex, 5000);
            }
        }
        let mut result = None;
        let mut listed = unsafe { GetLogicalDrives() };
        for i in 3..26u32 {
            if listed & (1 << i) == 0 {
                continue;
            }
            let letter = format!("{}:", (b'A' + i as u8) as char);
            let old = drive_targets(&letter);
            if super::is_stale_sandbox_drive(&old, |p| Path::new(p).exists()) {
                unsafe {
                    DefineDosDeviceW(
                        RAW | REMOVE | EXACT | QUIET,
                        wide(&letter).as_ptr(),
                        wide(&old[0]).as_ptr(),
                    );
                }
            }
        }
        listed = unsafe { GetLogicalDrives() };
        for letter in super::free_drive_letters(listed) {
            let ok = unsafe {
                DefineDosDeviceW(RAW | QUIET, wide(&letter).as_ptr(), wide(&target).as_ptr())
            } != 0;
            if !ok {
                continue;
            }
            let now = drive_targets(&letter);
            if now.len() == 1 && now[0].eq_ignore_ascii_case(&target) {
                result = Some(DriveMap {
                    root: format!("{letter}\\"),
                    letter,
                    target: target.clone(),
                });
                break;
            }
            unsafe {
                DefineDosDeviceW(
                    RAW | REMOVE | EXACT | QUIET,
                    wide(&letter).as_ptr(),
                    wide(&target).as_ptr(),
                );
            }
        }
        if !mutex.is_null() {
            unsafe {
                ReleaseMutex(mutex);
                CloseHandle(mutex);
            }
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn launch(
        workspace: &str,
        command: &str,
        home: &Path,
        sid: *mut c_void,
        traverse_sid: *mut c_void,
        surface: Option<&Surface>,
        drive: Option<&DriveMap>,
        net_sid_out: &mut *mut c_void,
    ) -> Result<i32, String> {
        let mut attrs_size: usize = 0;
        unsafe {
            InitializeProcThreadAttributeList(std::ptr::null_mut(), 2, 0, &mut attrs_size);
        }
        let mut attrs_buf = vec![0usize; attrs_size.div_ceil(std::mem::size_of::<usize>())];
        let attrs = attrs_buf.as_mut_ptr() as *mut c_void;
        check(
            unsafe { InitializeProcThreadAttributeList(attrs, 2, 0, &mut attrs_size) } != 0,
            "process attributes",
        )?;
        let cleanup_attrs = |attrs: *mut c_void| unsafe {
            DeleteProcThreadAttributeList(attrs);
        };

        // GHSA-w7w8: untrusted turns need outbound network. internetClient
        // (S-1-15-3-1) only: AppContainer still cannot reach the host's loopback.
        let net_sid_w = wide("S-1-15-3-1");
        check(
            unsafe { ConvertStringSidToSidW(net_sid_w.as_ptr(), net_sid_out) } != 0,
            "network capability",
        )
        .inspect_err(|_| cleanup_attrs(attrs))?;
        let capability_list = [
            SidAndAttributes {
                sid: *net_sid_out,
                attributes: 4,
            },
            SidAndAttributes {
                sid: traverse_sid,
                attributes: 4,
            },
        ];
        let capabilities = SecurityCapabilities {
            app_container_sid: sid,
            capabilities: capability_list.as_ptr() as *mut SidAndAttributes,
            capability_count: 2,
            reserved: 0,
        };

        let mut handles: Vec<*mut c_void> = Vec::new();
        let mut std_handles = [std::ptr::null_mut::<c_void>(); 3];
        let setup = (|| -> Result<(), String> {
            for (i, slot) in std_handles.iter_mut().enumerate() {
                let handle = unsafe { GetStdHandle(-10 - i as i32) };
                check(!handle.is_null(), "stdio handle")?;
                check(
                    unsafe { SetHandleInformation(handle, 1, 1) } != 0,
                    "stdio inheritance",
                )?;
                *slot = handle;
                if !handles.contains(&handle) {
                    handles.push(handle);
                }
            }
            Ok(())
        })();
        if let Err(e) = setup {
            cleanup_attrs(attrs);
            return Err(e);
        }

        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        check(!job.is_null(), "job").inspect_err(|_| cleanup_attrs(attrs))?;
        let result = (|| -> Result<i32, String> {
            let mut limits = std::mem::MaybeUninit::<JobObjectExtendedLimitInformation>::zeroed();
            let limits = unsafe { limits.assume_init_mut() };
            limits.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_FLAGS;
            limits.basic_limit_information.active_process_limit = ACTIVE_PROCESS_LIMIT;
            limits.job_memory_limit = JOB_MEMORY_LIMIT_BYTES;
            check(
                unsafe {
                    SetInformationJobObject(
                        job,
                        JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                        limits as *const _ as *const c_void,
                        std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
                    )
                } != 0,
                "job limits",
            )?;
            check(
                unsafe {
                    UpdateProcThreadAttribute(
                        attrs,
                        0,
                        PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
                        &capabilities as *const _ as *const c_void,
                        std::mem::size_of::<SecurityCapabilities>(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    )
                } != 0,
                "AppContainer attributes",
            )?;
            check(
                unsafe {
                    UpdateProcThreadAttribute(
                        attrs,
                        0,
                        PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                        handles.as_ptr() as *const c_void,
                        handles.len() * std::mem::size_of::<*mut c_void>(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    )
                } != 0,
                "stdio-only handle list",
            )?;

            let proc_env: std::collections::BTreeMap<String, String> = std::env::vars_os()
                .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
                .collect();
            let context = super::super::sandbox_context_from_env(&proc_env);
            let env = super::super::sandbox_environment(
                workspace,
                &home.to_string_lossy(),
                Some(&proc_env),
                &[],
                &context,
            );
            let mut env_units: Vec<u16> = Vec::new();
            for (k, v) in &env {
                env_units.extend(format!("{k}={v}").encode_utf16());
                env_units.push(0);
            }
            env_units.push(0);
            let system_root = env
                .get("SystemRoot")
                .cloned()
                .unwrap_or_else(|| "C:\\Windows".to_string());
            let executable = format!("{system_root}\\System32\\cmd.exe");
            let mut command_line = wide(&format!("\"{executable}\" /d /s /c \"{command}\""));
            let cwd_w = wide(drive.map(|d| d.root.as_str()).unwrap_or(workspace));
            let mut startup = std::mem::MaybeUninit::<StartupInfoW>::zeroed();
            let startup = unsafe { startup.assume_init_mut() };
            startup.cb = std::mem::size_of::<StartupInfoW>() as u32;
            startup.dw_flags = STARTF_USESTDHANDLES;
            startup.lp_attribute_list = attrs;
            let desktop_w = surface.map(|s| s.name.clone());
            if let Some(ref desktop) = desktop_w {
                startup.lp_desktop = desktop.as_ptr() as *mut u16;
            }
            startup.h_std_input = std_handles[0];
            startup.h_std_output = std_handles[1];
            startup.h_std_error = std_handles[2];
            let mut info = std::mem::MaybeUninit::<ProcessInformation>::zeroed();
            let info = unsafe { info.assume_init_mut() };
            let executable_w = wide(&executable);
            check(
                unsafe {
                    CreateProcessW(
                        executable_w.as_ptr(),
                        command_line.as_mut_ptr(),
                        std::ptr::null(),
                        std::ptr::null(),
                        1,
                        CREATE_SUSPENDED
                            | CREATE_UNICODE_ENVIRONMENT
                            | EXTENDED_STARTUPINFO_PRESENT,
                        env_units.as_ptr() as *const c_void,
                        cwd_w.as_ptr(),
                        startup,
                        info,
                    )
                } != 0,
                "AppContainer process",
            )?;
            let process_handle = info.h_process;
            let thread = info.h_thread;
            let wait = (|| -> Result<i32, String> {
                if unsafe { AssignProcessToJobObject(job, process_handle) } == 0 {
                    unsafe {
                        TerminateProcess(process_handle, 126);
                    }
                    return Err("sandbox unavailable: job assignment".to_string());
                }
                check(
                    unsafe { ResumeThread(thread) } != 0xffffffff,
                    "resume sandbox",
                )?;
                check(
                    unsafe { WaitForSingleObject(process_handle, 0xffffffff) } == 0,
                    "wait sandbox",
                )?;
                let mut exit: u32 = 0;
                check(
                    unsafe { GetExitCodeProcess(process_handle, &mut exit) } != 0,
                    "exit code",
                )?;
                Ok(exit as i32)
            })();
            unsafe {
                CloseHandle(thread);
                CloseHandle(process_handle);
            }
            wait
        })();
        unsafe {
            CloseHandle(job);
            cleanup_attrs(attrs);
        }
        result
    }

    pub fn delete_profile(name: &str) {
        let Ok(sym) = load_proc("userenv.dll", c"DeleteAppContainerProfile") else {
            return;
        };
        let delete: DeleteAppContainerProfileFn = unsafe { std::mem::transmute(sym) };
        let name_w = wide(name);
        unsafe {
            delete(name_w.as_ptr());
        }
    }

    /// NUL's DACL lets AppContainers read+write (see `nul_grants_app_containers`).
    pub fn app_container_usable() -> Option<bool> {
        unsafe {
            let h = CreateFileW(
                wide("\\\\.\\NUL").as_ptr(),
                0x20000, // READ_CONTROL
                7,       // share all
                std::ptr::null(),
                3, // OPEN_EXISTING
                0,
                std::ptr::null_mut(),
            );
            if h.is_null() || h == (-1isize as *mut c_void) {
                return None;
            }
            let mut sd: *mut c_void = std::ptr::null_mut();
            let status = GetSecurityInfo(
                h,
                SE_KERNEL_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut sd,
            );
            if status != 0 || sd.is_null() {
                CloseHandle(h);
                return None;
            }
            let mut text: *mut u16 = std::ptr::null_mut();
            let converted = ConvertSecurityDescriptorToStringSecurityDescriptorW(
                sd,
                SDDL_REVISION_1,
                DACL_SECURITY_INFORMATION,
                &mut text,
                std::ptr::null_mut(),
            ) != 0;
            let result = if converted {
                let mut len = 0usize;
                while *text.add(len) != 0 {
                    len += 1;
                }
                let s = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
                Some(super::nul_grants_app_containers(&s))
            } else {
                None
            };
            if !text.is_null() {
                LocalFree(text as *mut c_void);
            }
            LocalFree(sd);
            CloseHandle(h);
            result
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_drive_letters_prefers_z_and_skips_a_to_c() {
        assert_eq!(free_drive_letters(0)[0], "Z:");
        assert_eq!(free_drive_letters(0).len(), 23);
        assert!(!free_drive_letters(0).contains(&"C:".to_string()));
        let mut used = 0u32;
        used |= 1 << 25; // Z:
        used |= 1 << 24; // Y:
        let letters = free_drive_letters(used);
        assert_eq!(letters[0], "X:");
        assert_eq!(letters.len(), 21);
    }

    #[test]
    fn stale_drive_detection() {
        let gone = |_: &str| false;
        let there = |_: &str| true;
        assert!(is_stale_sandbox_drive(
            &["\\??\\C:\\phantom-sandbox\\S-1-5-21\\x".to_string()],
            gone
        ));
        assert!(is_stale_sandbox_drive(
            &["\\??\\C:\\Users\\a\\scratch\\untrusted\\t1".to_string()],
            gone
        ));
        assert!(is_stale_sandbox_drive(
            &["\\??\\C:\\Users\\a\\sandbox\\run-1".to_string()],
            gone
        ));
        assert!(!is_stale_sandbox_drive(
            &["\\??\\C:\\phantom-sandbox\\x".to_string()],
            there
        ));
        assert!(!is_stale_sandbox_drive(
            &["\\??\\C:\\Users\\a\\project".to_string()],
            gone
        ));
        assert!(!is_stale_sandbox_drive(
            &[
                "\\??\\C:\\phantom-sandbox\\x".to_string(),
                "\\??\\C:\\phantom-sandbox\\y".to_string()
            ],
            gone
        ));
        assert!(!is_stale_sandbox_drive(
            &["C:\\phantom-sandbox\\x".to_string()],
            gone
        ));
    }

    #[test]
    fn parents_are_drive_root_first() {
        assert_eq!(
            windows_parents("C:\\phantom-sandbox\\S-1\\omar-ab\\x"),
            vec![
                "C:\\".to_string(),
                "C:\\phantom-sandbox".to_string(),
                "C:\\phantom-sandbox\\S-1".to_string(),
                "C:\\phantom-sandbox\\S-1\\omar-ab".to_string()
            ]
        );
        assert_eq!(windows_parents("C:\\a\\b\\"), windows_parents("C:\\a\\b"));
        assert!(windows_parents("C:\\").is_empty());
        assert!(windows_parents("C:").is_empty());
        assert!(windows_parents("relative\\path").is_empty());
        assert!(windows_parents("").is_empty());
        assert_eq!(
            windows_parents("D:/x/y"),
            vec!["D:\\".to_string(), "D:\\x".to_string()]
        );
    }

    #[test]
    fn traverse_ace_is_spliced_before_inherited_aces() {
        let base = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICIIO;FA;;;CO)(A;0x1200a4;;;AU)";
        let out = with_traverse_ace(base, "S-1-15-3-99");
        assert!(out.ends_with("(A;;0x100080;;;S-1-15-3-99)"));
        // Idempotent.
        assert_eq!(with_traverse_ace(&out, "S-1-15-3-99"), out);
        // Explicit ordering: defaulted-ID ACEs go first, then the traverse ACE.
        assert_eq!(
            with_traverse_ace("D:P(A;OICI;FA;;;SY)", "S-1-15-3-1"),
            "D:P(A;OICI;FA;;;SY)(A;;0x100080;;;S-1-15-3-1)"
        );
        assert_eq!(
            with_traverse_ace("D:P(A;OICI;FA;;;SY)(A;OICIIOID;FA;;;CO)", "S-1-15-3-1"),
            "D:P(A;OICI;FA;;;SY)(A;;0x100080;;;S-1-15-3-1)(A;OICIIOID;FA;;;CO)"
        );
        // Unchanged when the DACL is absent, NULL or unparseable.
        assert_eq!(with_traverse_ace("D:P", "S-1-15-3-1"), "D:P");
        assert_eq!(with_traverse_ace("D:", "S-1-15-3-1"), "D:");
        assert_eq!(
            with_traverse_ace("S:(ML;;NW;;;LW)", "S-1-15-3-1"),
            "S:(ML;;NW;;;LW)"
        );
        assert_eq!(with_traverse_ace("garbage", "S-1-15-3-1"), "garbage");
    }

    #[test]
    fn profile_name_hashes_lowercased_workspace() {
        let a = windows_profile_name("C:\\Users\\A\\Scratch\\untrusted\\t1");
        let b = windows_profile_name("c:\\users\\a\\scratch\\UNTRUSTED\\t1");
        assert_eq!(a, b);
        assert!(a.starts_with("Phantombot."));
        assert_eq!(a.len(), "Phantombot.".len() + 32);
        assert_ne!(
            a,
            windows_profile_name("C:\\Users\\A\\Scratch\\untrusted\\t2")
        );
    }

    #[test]
    fn profile_name_strips_verbatim_prefix() {
        assert_eq!(
            windows_profile_name(r"\\?\C:\Users\A\x"),
            windows_profile_name(r"C:\Users\A\x")
        );
        assert_eq!(
            windows_profile_name(r"\\?\UNC\server\share\x"),
            windows_profile_name(r"\\server\share\x")
        );
    }

    #[test]
    fn nul_dacl_grants_app_containers_only_when_open() {
        // Windows 11 26H2: ALL APPLICATION PACKAGES full control.
        assert!(nul_grants_app_containers(
            "D:(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;S-1-15-2-1)(A;;FA;;;AC)"
        ));
        // Generic read+write.
        assert!(nul_grants_app_containers("D:(A;;GRGW;;;AC)"));
        // Raw mask 0x3 = FILE_READ_DATA | FILE_WRITE_DATA.
        assert!(nul_grants_app_containers("D:(A;;0x3;;;S-1-15-2-1)"));
        // Read-only, or the SACL part only.
        assert!(!nul_grants_app_containers("D:(A;;FR;;;AC)"));
        assert!(!nul_grants_app_containers("D:(A;;FA;;;SY)"));
        assert!(!nul_grants_app_containers("D:(A;;FA;;;SY)S:(A;;FA;;;AC)"));
        assert!(!nul_grants_app_containers(""));
    }

    #[test]
    fn usable_seam_forces_the_result() {
        set_windows_app_container_usable_for_tests(Some(true));
        assert!(windows_app_container_usable());
        set_windows_app_container_usable_for_tests(Some(false));
        assert!(!windows_app_container_usable());
        set_windows_app_container_usable_for_tests(None);
        #[cfg(not(windows))]
        assert!(!windows_app_container_usable());
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn job_limit_flags_and_layout_match_ts() {
        use std::mem::{offset_of, size_of};
        // src/security/windows.ts:604 writes 0x2000 | 0x200 | 0x8; 0x200 is
        // JOB_OBJECT_LIMIT_JOB_MEMORY, which is what makes JobMemoryLimit bite.
        assert_eq!(JOB_OBJECT_LIMIT_FLAGS, 0x2000 | 0x200 | 0x8);
        assert_ne!(JOB_OBJECT_LIMIT_FLAGS & JOB_OBJECT_LIMIT_JOB_MEMORY, 0);
        assert_eq!(JOB_MEMORY_LIMIT_BYTES, 2 * 1024 * 1024 * 1024);
        assert_eq!(size_of::<JobObjectExtendedLimitInformation>(), 144);
        let basic = offset_of!(JobObjectExtendedLimitInformation, basic_limit_information);
        assert_eq!(basic, 0);
        assert_eq!(
            basic + offset_of!(JobObjectBasicLimitInformation, limit_flags),
            16
        );
        assert_eq!(
            basic + offset_of!(JobObjectBasicLimitInformation, active_process_limit),
            40
        );
        assert_eq!(
            offset_of!(JobObjectExtendedLimitInformation, job_memory_limit),
            120
        );
    }
}

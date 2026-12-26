//! The Linux sandbox launcher (src/security/linux.ts): Landlock (ABI 3) for
//! the filesystem and a seccomp-BPF filter whose opens are brokered through a
//! user-notification listener so the supervisor can hand back only the
//! child's own `/proc/self/{maps,statm,status,stat,limits,cgroup}`.
//!
//! Runs only in the clean self-exec child (`__sandbox_exec`), immediately
//! before `execv`. Nothing here may allocate or touch the filesystem between
//! installing the notification filter and handing the listener over: an open
//! without a supervisor blocks on our own notification.

use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::sync::{Mutex, OnceLock};

use super::linux_notify::AlignedControl;

/// The Linux filesystem rights this sandbox manages: everything through
/// REFER (1<<13) and TRUNCATE (1<<14) — 15 bits, Landlock ABI 3.
pub const LANDLOCK_HANDLED_ACCESS_FS: u64 = (1 << 15) - 1;

/// Access bits (include/uapi/linux/landlock.h, ABI 1–3).
pub const LL_EXECUTE: u64 = 1 << 0;
pub const LL_WRITE_FILE: u64 = 1 << 1;
pub const LL_READ_FILE: u64 = 1 << 2;
pub const LL_READ_DIR: u64 = 1 << 3;
pub const LL_READ: u64 = LL_EXECUTE | LL_READ_FILE | LL_READ_DIR;
pub const LL_WRITE_DEVICE: u64 = LL_WRITE_FILE | LL_READ_FILE;
pub const LL_READ_FILE_ONLY: u64 = LL_EXECUTE | LL_READ_FILE;

// Landlock and close_range syscalls share their numbers on x86_64 and arm64
// (asm-generic).
const SYS_LANDLOCK_CREATE_RULESET: libc::c_long = 444;
const SYS_LANDLOCK_ADD_RULE: libc::c_long = 445;
const SYS_LANDLOCK_RESTRICT_SELF: libc::c_long = 446;
const SYS_CLOSE_RANGE: libc::c_long = 436;
const LANDLOCK_CREATE_RULESET_VERSION: libc::c_long = 1;
const LANDLOCK_RULE_PATH_BENEATH: libc::c_long = 1;

/// Read-only system directories (execute + read file + read dir).
pub const SYSTEM_READ_PATHS: [&str; 11] = [
    "/usr/bin",
    "/usr/sbin",
    "/usr/lib",
    "/usr/lib64",
    "/usr/libexec",
    "/usr/include",
    "/usr/share",
    "/bin",
    "/sbin",
    "/lib",
    "/lib64",
];

/// Individual files read-only (file read only; GHSA-w7w8: untrusted turns
/// need DNS resolution and TLS roots).
pub const SYSTEM_READ_FILES: [&str; 13] = [
    "/etc/ld.so.cache",
    "/etc/localtime",
    "/proc/stat",
    "/sys/devices/system/cpu/online",
    "/etc/resolv.conf",
    "/etc/hosts",
    "/etc/host.conf",
    "/etc/nsswitch.conf",
    "/etc/gai.conf",
    "/etc/services",
    "/etc/protocols",
    "/etc/passwd",
    "/etc/group",
];

/// More read-only trees (TLS roots, local tool installs).
pub const SYSTEM_READ_DIRS: [&str; 6] = [
    "/etc/ssl",
    "/etc/ca-certificates",
    "/etc/pki",
    "/usr/local/bin",
    "/usr/local/lib",
    "/usr/local/share",
];

/// Character devices the command may read and write.
pub const SYSTEM_DEVICES: [&str; 4] = ["/dev/null", "/dev/zero", "/dev/random", "/dev/urandom"];

/// Syscalls refused with EPERM on x86_64: host IPC, process inspection,
/// namespace escapes, legacy clone flags (GHSA-w7w8). Networking stays
/// available for AF_INET/AF_INET6.
const BLOCKED_X64: &[u32] = &[
    62, 141, 142, 144, 203, 314, 101, 103, 109, 112, 154, 165, 166, 167, 168, 169, 172, 173, 200,
    234, 248, 249, 250, 272, 298, 300, 303, 304, 308, 310, 311, 312, 321, 323, 424, 425, 426, 427,
    428, 429, 430, 431, 432, 433, 434, 438, 440, 442, 443, 448, 449, 450, 451, 452, 453, 454, 455,
    456, 457, 458, 459, 460, 461, 462, 463, 464, 465, 466,
];
const BLOCKED_ARM64: &[u32] = &[
    129, 140, 118, 119, 122, 274, 117, 116, 154, 157, 39, 40, 224, 225, 142, 130, 131, 217, 218,
    219, 97, 241, 262, 264, 265, 268, 270, 271, 272, 280, 282, 424, 425, 426, 427, 428, 429, 430,
    431, 432, 433, 434, 438, 440, 442, 443, 448, 449, 450, 451, 452, 453, 454, 455, 456, 457, 458,
    459, 460, 461, 462, 463, 464, 465, 466,
];
/// SysV IPC (not path-mediated by Landlock).
const SYSV_X64: &[u32] = &[29, 30, 31, 64, 65, 66, 67, 68, 69, 70, 71];
const SYSV_ARM64: &[u32] = &[186, 187, 188, 189, 190, 191, 192, 193, 194, 195, 196, 197];

// seccomp return values.
const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
const SECCOMP_RET_USER_NOTIF: u32 = 0x7fc0_0000;
const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;

// BPF opcodes used here.
const BPF_LD_W_ABS: u16 = 0x20;
const BPF_JMP_JEQ_K: u16 = 0x15;
const BPF_JMP_JSET_K: u16 = 0x45;
const BPF_RET_K: u16 = 0x06;

// seccomp_data offsets.
const OFF_NR: u32 = 0;
const OFF_ARCH: u32 = 4;
const OFF_ARG0_LOW: u32 = 16;

const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;
const AUDIT_ARCH_AARCH64: u32 = 0xc000_00b7;

const SECCOMP_SET_MODE_FILTER: libc::c_long = 1;
const SECCOMP_FILTER_FLAG_NEW_LISTENER: libc::c_long = 8;

const RLIMIT_CPU_VALUE: u64 = 120;
const RLIMIT_FSIZE_VALUE: u64 = 1024 * 1024 * 1024;
const RLIMIT_NPROC_VALUE: u64 = 4096;
const RLIMIT_NOFILE_VALUE: u64 = 4096;

/// One classic BPF instruction (struct sock_filter).
pub type BpfInsn = libc::sock_filter;

fn insn(code: u16, jt: u8, jf: u8, k: u32) -> BpfInsn {
    BpfInsn { code, jt, jf, k }
}

/// Build the seccomp-BPF program for the given architecture.
///
/// `x64` selects the x86_64 syscall numbers and audit arch; arm64 otherwise.
pub fn seccomp_filter(x64: bool) -> Vec<BpfInsn> {
    let mut out: Vec<BpfInsn> = Vec::with_capacity(128);
    // Check the architecture (x86_64 vs arm64) and the x32 bit.
    out.push(insn(BPF_LD_W_ABS, 0, 0, OFF_ARCH));
    out.push(insn(
        BPF_JMP_JEQ_K,
        1,
        0,
        if x64 {
            AUDIT_ARCH_X86_64
        } else {
            AUDIT_ARCH_AARCH64
        },
    ));
    out.push(insn(BPF_RET_K, 0, 0, SECCOMP_RET_KILL_PROCESS));
    out.push(insn(BPF_LD_W_ABS, 0, 0, OFF_NR));
    out.push(insn(BPF_JMP_JSET_K, 0, 1, 0x4000_0000));
    out.push(insn(BPF_RET_K, 0, 0, SECCOMP_RET_KILL_PROCESS));
    // clone3 -> ENOSYS so libc falls back to clone.
    out.push(insn(BPF_JMP_JEQ_K, 0, 1, 435));
    out.push(insn(BPF_RET_K, 0, 0, SECCOMP_RET_ERRNO | 38));

    let mut blocked: Vec<u32> = if x64 {
        BLOCKED_X64.to_vec()
    } else {
        BLOCKED_ARM64.to_vec()
    };
    if x64 {
        blocked.extend_from_slice(SYSV_X64);
    } else {
        blocked.extend_from_slice(SYSV_ARM64);
    }
    let mut seen: Vec<u32> = Vec::with_capacity(blocked.len());
    for nr in blocked {
        if seen.contains(&nr) {
            continue;
        }
        seen.push(nr);
        out.push(insn(BPF_JMP_JEQ_K, 0, 1, nr));
        out.push(insn(BPF_RET_K, 0, 0, SECCOMP_RET_ERRNO | 1));
    }

    // socket(domain): only AF_INET (2) and AF_INET6 (10); anything else is
    // EAFNOSUPPORT. The low 32 bits of args[0] sit at offset 16.
    out.push(insn(BPF_JMP_JEQ_K, 0, 5, if x64 { 41 } else { 198 }));
    out.push(insn(BPF_LD_W_ABS, 0, 0, OFF_ARG0_LOW));
    out.push(insn(BPF_JMP_JEQ_K, 2, 0, 2));
    out.push(insn(BPF_JMP_JEQ_K, 1, 0, 10));
    out.push(insn(BPF_RET_K, 0, 0, SECCOMP_RET_ERRNO | 97));
    out.push(insn(BPF_LD_W_ABS, 0, 0, OFF_NR));

    // prlimit64(pid != 0) could lower another host process's limits.
    out.push(insn(BPF_JMP_JEQ_K, 0, 3, if x64 { 302 } else { 261 }));
    out.push(insn(BPF_LD_W_ABS, 0, 0, OFF_ARG0_LOW));
    out.push(insn(BPF_JMP_JEQ_K, 1, 0, 0));
    out.push(insn(BPF_RET_K, 0, 0, SECCOMP_RET_ERRNO | 1));
    out.push(insn(BPF_LD_W_ABS, 0, 0, OFF_NR));

    // open / openat / openat2 go to the supervisor for the /proc bridge.
    let opens: &[u32] = if x64 { &[2, 257, 437] } else { &[56, 437] };
    for nr in opens {
        out.push(insn(BPF_JMP_JEQ_K, 0, 1, *nr));
        out.push(insn(BPF_RET_K, 0, 0, SECCOMP_RET_USER_NOTIF));
    }

    // Reject namespace flags on old clone; ordinary threads/forks still work.
    out.push(insn(BPF_JMP_JEQ_K, 0, 3, if x64 { 56 } else { 220 }));
    out.push(insn(BPF_LD_W_ABS, 0, 0, OFF_ARG0_LOW));
    out.push(insn(BPF_JMP_JSET_K, 0, 1, 0x7e02_0080));
    out.push(insn(BPF_RET_K, 0, 0, SECCOMP_RET_ERRNO | 1));

    out.push(insn(BPF_RET_K, 0, 0, SECCOMP_RET_ALLOW));
    out
}

/// The Landlock ruleset attribute (struct landlock_ruleset_attr, 8 bytes).
pub fn landlock_ruleset_attr(handled: u64) -> [u8; 8] {
    handled.to_le_bytes()
}

/// The Landlock path-beneath rule (struct landlock_path_beneath_attr, 16
/// bytes including the kernel's trailing padding).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PathBeneathAttr {
    pub allowed_access: u64,
    pub parent_fd: i32,
    pub _pad: i32,
}

impl PathBeneathAttr {
    pub fn new(allowed_access: u64, parent_fd: i32) -> Self {
        Self {
            allowed_access,
            parent_fd,
            _pad: 0,
        }
    }
}

#[repr(C)]
struct CapHeader {
    version: u32,
    pid: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CapData {
    effective: [u32; 2],
    permitted: [u32; 2],
    inheritable: [u32; 2],
}

fn arch_x64() -> bool {
    cfg!(target_arch = "x86_64")
}

fn supported_arch() -> bool {
    cfg!(any(target_arch = "x86_64", target_arch = "aarch64"))
}

fn capset_nr() -> libc::c_long {
    if arch_x64() {
        126
    } else {
        91
    }
}

fn seccomp_nr() -> libc::c_long {
    if arch_x64() {
        317
    } else {
        277
    }
}

/// Why Landlock ABI 3 is unusable on this kernel, or `None` when usable.
/// Probed once per process (landlock_create_ruleset VERSION restricts
/// nothing). Raspberry Pi OS kernels are built without
/// CONFIG_SECURITY_LANDLOCK (#795).
pub fn linux_landlock_missing() -> Option<String> {
    static PROBE: OnceLock<Option<String>> = OnceLock::new();
    let forced = LANDLOCK_FOR_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    if forced.is_some() {
        return forced.clone();
    }
    PROBE.get_or_init(probe_landlock).clone()
}

static LANDLOCK_FOR_TESTS: Mutex<Option<String>> = Mutex::new(None);

/// Test seam only: pretends Landlock is missing for this reason (None = real check).
pub fn set_linux_landlock_for_tests(missing: Option<&str>) {
    *LANDLOCK_FOR_TESTS.lock().unwrap_or_else(|e| e.into_inner()) = missing.map(str::to_string);
}

fn probe_landlock() -> Option<String> {
    if !supported_arch() {
        return Some(format!(
            "unsupported sandbox architecture: {}",
            std::env::consts::ARCH
        ));
    }
    // SAFETY: landlock_create_ruleset(NULL, 0, VERSION) only reads the ABI.
    let abi = unsafe {
        libc::syscall(
            SYS_LANDLOCK_CREATE_RULESET,
            std::ptr::null::<libc::c_void>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    } as i32;
    if abi < 0 {
        Some(
            "this kernel has no Landlock (built without CONFIG_SECURITY_LANDLOCK, or landlock missing from the boot lsm= list)"
                .to_string(),
        )
    } else if abi < 3 {
        Some(format!(
            "this kernel has Landlock ABI {abi}; ABI 3 (kernel 6.2+) is required"
        ))
    } else {
        None
    }
}

fn check(value: libc::c_long, operation: &str) -> Result<libc::c_long, String> {
    if value < 0 {
        Err(format!("sandbox unavailable: {operation}"))
    } else {
        Ok(value)
    }
}

fn add_landlock_path(
    ruleset_fd: i32,
    path: &str,
    access: u64,
    required: bool,
) -> Result<(), String> {
    let resolved = match std::fs::canonicalize(path) {
        Ok(p) => p,
        Err(_) => {
            if required {
                return Err(format!("sandbox path missing: {path}"));
            }
            return Ok(());
        }
    };
    let Ok(c_path) = CString::new(resolved.as_os_str().as_bytes()) else {
        return Ok(());
    };
    // SAFETY: c_path is a valid NUL-terminated string; O_PATH|O_CLOEXEC opens
    // a path handle without read permission on the target itself.
    let p = check(
        unsafe { libc::open(c_path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) } as libc::c_long,
        "open sandbox path",
    )? as i32;
    let rule = PathBeneathAttr::new(access, p);
    // SAFETY: rule is a valid path_beneath attr for the ruleset fd.
    let added = check(
        unsafe {
            libc::syscall(
                SYS_LANDLOCK_ADD_RULE,
                ruleset_fd,
                LANDLOCK_RULE_PATH_BENEATH,
                &rule as *const PathBeneathAttr,
                0,
            )
        },
        "add path rule",
    );
    // SAFETY: p is our own open fd.
    unsafe { libc::close(p) };
    added.map(|_| ())
}

/// Confine and exec the command in the sandbox.
///
/// Returns the error message when the sandbox cannot be installed (the
/// caller prints it and exits 126); on success the process is replaced by
/// `executable` and this function never returns.
pub fn linux_sandbox(
    workspace: &str,
    executable: &str,
    argv: &[String],
    read_paths: &[String],
) -> Result<(), String> {
    if !supported_arch() {
        return Err("unsupported sandbox architecture".to_string());
    }
    let x64 = arch_x64();

    // SAFETY: landlock_create_ruleset(NULL, 0, VERSION) only reads the ABI.
    let abi = check(
        unsafe {
            libc::syscall(
                SYS_LANDLOCK_CREATE_RULESET,
                std::ptr::null::<libc::c_void>(),
                0usize,
                LANDLOCK_CREATE_RULESET_VERSION,
            )
        },
        "Landlock",
    )?;
    // ABI 3 handles REFER and TRUNCATE. No optimistic downgrade to weaker rules.
    if abi < 3 {
        return Err("sandbox unavailable: Landlock ABI 3 required".to_string());
    }
    let attr = landlock_ruleset_attr(LANDLOCK_HANDLED_ACCESS_FS);
    // SAFETY: attr is an 8-byte landlock_ruleset_attr.
    let ruleset_fd = check(
        unsafe { libc::syscall(SYS_LANDLOCK_CREATE_RULESET, attr.as_ptr(), attr.len(), 0) },
        "create ruleset",
    )? as i32;

    for p in SYSTEM_READ_PATHS {
        add_landlock_path(ruleset_fd, p, LL_READ, false)?;
    }
    for p in SYSTEM_READ_FILES {
        add_landlock_path(ruleset_fd, p, LL_READ_FILE, false)?;
    }
    for p in SYSTEM_READ_DIRS {
        add_landlock_path(ruleset_fd, p, LL_READ, false)?;
    }
    for p in SYSTEM_DEVICES {
        add_landlock_path(ruleset_fd, p, LL_WRITE_DEVICE, false)?;
    }
    // The owner's model: tool dirs and SSH public keys, read-only. A file
    // rule may carry only file rights (Landlock rejects READ_DIR on a file).
    for p in read_paths {
        let is_dir = match std::fs::metadata(p) {
            Ok(m) => m.is_dir(),
            Err(_) => continue,
        };
        let access = if is_dir { LL_READ } else { LL_READ_FILE_ONLY };
        add_landlock_path(ruleset_fd, p, access, false)?;
    }
    // The ONLY writable path: the turn's scratch workspace.
    add_landlock_path(ruleset_fd, workspace, LANDLOCK_HANDLED_ACCESS_FS, true)?;
    add_landlock_path(ruleset_fd, executable, LL_READ_FILE_ONLY, true)?;

    // Drop every capability (capset with header 0x20080522 and zeroed data).
    let cap_header = CapHeader {
        version: 0x2008_0522,
        pid: 0,
    };
    let cap_data = CapData {
        effective: [0, 0],
        permitted: [0, 0],
        inheritable: [0, 0],
    };
    check(
        unsafe {
            libc::syscall(
                capset_nr(),
                &cap_header as *const CapHeader,
                &cap_data as *const CapData,
            )
        },
        "drop capabilities",
    )?;
    // SAFETY: prctl(PR_SET_NO_NEW_PRIVS) takes scalar arguments.
    check(
        unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } as libc::c_long,
        "no_new_privs",
    )?;
    // SAFETY: ruleset_fd is our open Landlock ruleset.
    check(
        unsafe { libc::syscall(SYS_LANDLOCK_RESTRICT_SELF, ruleset_fd, 0) },
        "restrict self",
    )?;
    // SAFETY: ruleset_fd is no longer needed.
    unsafe { libc::close(ruleset_fd) };

    let limit = |resource: libc::__rlimit_resource_t, value: u64| -> Result<(), String> {
        let rlim = libc::rlimit {
            rlim_cur: value as libc::rlim_t,
            rlim_max: value as libc::rlim_t,
        };
        // SAFETY: rlim is a valid rlimit struct.
        check(
            unsafe { libc::setrlimit(resource, &rlim) } as libc::c_long,
            "resource limit",
        )?;
        Ok(())
    };
    limit(libc::RLIMIT_CPU, RLIMIT_CPU_VALUE)?;
    limit(libc::RLIMIT_FSIZE, RLIMIT_FSIZE_VALUE)?;
    limit(libc::RLIMIT_CORE, 0)?;
    limit(libc::RLIMIT_NPROC, RLIMIT_NPROC_VALUE)?;
    limit(libc::RLIMIT_NOFILE, RLIMIT_NOFILE_VALUE)?;

    // Everything the install->send window needs is built first: once the
    // notification filter is installed, any open on an allocation slow path
    // would block on our own listener until the supervisor has it.
    let filter = seccomp_filter(x64);
    let prog = libc::sock_fprog {
        len: filter.len() as libc::c_ushort,
        filter: filter.as_ptr() as *mut libc::sock_filter,
    };

    let exec_c = CString::new(executable.as_bytes())
        .map_err(|_| "invalid sandbox executable".to_string())?;
    let args_c: Vec<CString> = std::iter::once(executable)
        .chain(argv.iter().map(String::as_str))
        .map(|s| CString::new(s.as_bytes()).map_err(|_| "invalid sandbox argument".to_string()))
        .collect::<Result<Vec<_>, _>>()?;
    let mut arg_ptrs: Vec<*const libc::c_char> = args_c.iter().map(|a| a.as_ptr()).collect();
    arg_ptrs.push(std::ptr::null());

    // The listener transfer message (SCM_RIGHTS over fd 3, fixed buffers).
    let mut byte: u8 = 1;
    let mut iov = libc::iovec {
        iov_base: &mut byte as *mut u8 as *mut libc::c_void,
        iov_len: 1,
    };
    let mut control = AlignedControl([0u8; 24]);
    let mut msg: libc::msghdr = {
        // SAFETY: all-zero msghdr is the valid empty value.
        unsafe { std::mem::zeroed() }
    };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.0.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen = control.0.len();
    // cmsghdr { cmsg_len: 20, level: SOL_SOCKET, type: SCM_RIGHTS }, fd at 16.
    control.0[0..8].copy_from_slice(&20u64.to_ne_bytes());
    control.0[8..12].copy_from_slice(&libc::SOL_SOCKET.to_ne_bytes());
    control.0[12..16].copy_from_slice(&libc::SCM_RIGHTS.to_ne_bytes());

    // SAFETY: prog describes the still-live filter Vec.
    let listener = unsafe {
        libc::syscall(
            seccomp_nr(),
            SECCOMP_SET_MODE_FILTER,
            SECCOMP_FILTER_FLAG_NEW_LISTENER,
            &prog as *const libc::sock_fprog,
        )
    };
    if listener >= 0 {
        // No allocation, no filesystem access, no dlopen past this point.
        control.0[16..20].copy_from_slice(&(listener as i32).to_ne_bytes());
        // SAFETY: msg and its buffers live on this stack.
        let sent = unsafe { libc::sendmsg(3, &msg, 0) };
        if sent != 1 {
            return Err("sandbox listener transfer failed".to_string());
        }
    }
    check(listener, "seccomp notification")?;
    // Close every inherited descriptor (3..=u32::MAX), in particular any host
    // socket or directory descriptor the launcher was started with.
    // SAFETY: close_range takes scalar arguments.
    check(
        unsafe { libc::syscall(SYS_CLOSE_RANGE, 3i64, u32::MAX as i64, 0i64) },
        "close inherited descriptors",
    )?;

    // SAFETY: exec_c and arg_ptrs are valid NUL-terminated argv arrays.
    unsafe { libc::execv(exec_c.as_ptr(), arg_ptrs.as_ptr()) };
    Err(format!(
        "sandbox exec failed: {}",
        io::Error::last_os_error()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seccomp_filter_starts_with_arch_check_and_ends_with_allow() {
        let f = seccomp_filter(true);
        assert_eq!(f[0].code, BPF_LD_W_ABS);
        assert_eq!(f[0].k, OFF_ARCH);
        assert_eq!(f[1].code, BPF_JMP_JEQ_K);
        assert_eq!(f[1].k, AUDIT_ARCH_X86_64);
        assert_eq!(f[2].k, SECCOMP_RET_KILL_PROCESS);
        let last = f.last().unwrap();
        assert_eq!(last.code, BPF_RET_K);
        assert_eq!(last.k, SECCOMP_RET_ALLOW);
    }

    #[test]
    fn seccomp_filter_uses_the_arm64_syscall_numbers_on_arm64() {
        let x = seccomp_filter(true);
        let a = seccomp_filter(false);
        assert!(x.iter().any(|i| i.k == 41)); // socket x64
        assert!(a.iter().any(|i| i.k == 198)); // socket arm64
        assert!(a.iter().any(|i| i.k == AUDIT_ARCH_AARCH64));
        let notif_x = x.iter().filter(|i| i.k == SECCOMP_RET_USER_NOTIF).count();
        let notif_a = a.iter().filter(|i| i.k == SECCOMP_RET_USER_NOTIF).count();
        assert_eq!(notif_x, 3);
        assert_eq!(notif_a, 2);
    }

    #[test]
    fn seccomp_filter_blocks_sysv_ipc_and_returns_enosys_for_clone3() {
        for x64 in [true, false] {
            let f = seccomp_filter(x64);
            assert!(f.iter().any(|i| i.k == (SECCOMP_RET_ERRNO | 38)));
            let ipc: &[u32] = if x64 { SYSV_X64 } else { SYSV_ARM64 };
            for nr in ipc {
                assert!(f.iter().any(|i| i.code == BPF_JMP_JEQ_K && i.k == *nr));
            }
            assert!(f.iter().any(|i| i.code == BPF_JMP_JEQ_K && i.k == 435));
        }
    }

    #[test]
    fn seccomp_filter_checks_socket_family_and_limits() {
        let f = seccomp_filter(true);
        assert!(f.iter().any(|i| i.k == (SECCOMP_RET_ERRNO | 97)));
        assert!(f.iter().any(|i| i.k == 0x4000_0000)); // x32 bit
        assert!(f.iter().any(|i| i.k == 0x7e02_0080)); // namespace flags
        assert!(f.iter().any(|i| i.code == BPF_JMP_JEQ_K && i.k == 302));
    }

    #[test]
    fn landlock_handles_all_rights_through_truncate() {
        assert_eq!(LANDLOCK_HANDLED_ACCESS_FS, 0x7fff);
        assert_eq!(
            landlock_ruleset_attr(0x7fff),
            [0xff, 0x7f, 0, 0, 0, 0, 0, 0]
        );
        let attr = PathBeneathAttr::new(LL_READ, 7);
        assert_eq!(std::mem::size_of::<PathBeneathAttr>(), 16);
        assert_eq!(attr.parent_fd, 7);
        assert_eq!(attr._pad, 0);
    }

    #[test]
    fn access_bits_match_the_owner_model() {
        assert_eq!(LL_READ, 0b1101);
        assert_eq!(LL_WRITE_DEVICE, 0b0110);
        assert_eq!(LL_READ_FILE_ONLY, 0b0101);
        assert_eq!(SYSTEM_DEVICES.len(), 4);
        assert!(SYSTEM_READ_FILES.contains(&"/etc/resolv.conf"));
        assert!(SYSTEM_READ_DIRS.contains(&"/etc/ssl"));
        assert!(SYSTEM_READ_PATHS.contains(&"/lib64"));
    }
}

//! The supervisor half of the Linux sandbox (src/security/linux-notify.ts):
//! the parent owns the seccomp user-notification listener the confined child
//! hands over via SCM_RIGHTS and answers the child's open/openat/openat2
//! notifications. Only the child's own `/proc/self/{maps,statm,status,stat,
//! limits,cgroup}` may be opened through it; every other open is continued
//! (Landlock still enforces it) and everything else is refused.

#![cfg(target_os = "linux")]

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::os::unix::io::{AsRawFd, RawFd};

/// A control-message buffer aligned for struct cmsghdr (size_t aligned).
#[repr(C, align(8))]
pub struct AlignedControl(pub [u8; 24]);

const SECCOMP_IOCTL_NOTIF_RECV: u64 = 0xc050_2100;
const SECCOMP_IOCTL_NOTIF_SEND: u64 = 0xc018_2101;
const SECCOMP_IOCTL_NOTIF_ADDFD: u64 = 0x4018_2103;

/// SECCOMP_USER_NOTIF_FLAG_CONTINUE: let Landlock decide the open.
const SECCOMP_USER_NOTIF_FLAG_CONTINUE: u32 = 1;
/// SECCOMP_ADDFD_FLAG_SEND: install the fd and reply in one ioctl.
const SECCOMP_ADDFD_FLAG_SEND: u32 = 2;

const MAX_PATH_READ: usize = 4096;

/// `struct seccomp_data` (64 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SeccompData {
    pub nr: i32,
    pub arch: u32,
    pub instruction_pointer: u64,
    pub args: [u64; 6],
}

/// `struct seccomp_notif` (80 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SeccompNotif {
    pub id: u64,
    pub pid: u32,
    pub flags: u32,
    pub data: SeccompData,
}

/// `struct seccomp_notif_resp` (24 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SeccompNotifResp {
    pub id: u64,
    pub val: i64,
    pub error: i32,
    pub flags: u32,
}

/// `struct seccomp_notif_addfd` (24 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SeccompNotifAddfd {
    pub id: u64,
    pub flags: u32,
    pub srcfd: u32,
    pub newfd: u32,
    pub newfd_flags: u32,
}

/// Create a socketpair for the listener hand-over (SOCK_CLOEXEC).
pub fn socket_pair() -> Result<(RawFd, RawFd), String> {
    let mut fds = [0i32; 2];
    // SAFETY: fds is a valid two-int array.
    let r = unsafe {
        libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
            0,
            fds.as_mut_ptr(),
        )
    };
    if r < 0 {
        return Err("sandbox supervisor socket unavailable".to_string());
    }
    Ok((fds[0], fds[1]))
}

/// Which `args[i]` of a notification holds the pathname pointer: `open`
/// (x86_64 nr 2) puts it in args[0]; openat/openat2 in args[1].
pub fn path_arg_index(nr: i32, x64: bool) -> usize {
    if x64 && nr == 2 {
        0
    } else {
        1
    }
}

/// The /proc compatibility file a path names, if any. Only the child's own
/// `/proc/self` (or `/proc/thread-self`) runtime files are brokered.
pub fn proc_compat_file(path: &str) -> Option<&str> {
    let rest = path
        .strip_prefix("/proc/self/")
        .or_else(|| path.strip_prefix("/proc/thread-self/"))?;
    match rest {
        "maps" | "statm" | "status" | "stat" | "limits" | "cgroup" => Some(rest),
        _ => None,
    }
}

/// Receive the listener fd sent by the child, if it has arrived yet.
///
/// `Ok(None)` means nothing is pending (the socket is read non-blocking);
/// `Err` is a malformed hand-over.
pub fn receive_listener(socket: RawFd) -> Result<Option<RawFd>, String> {
    let mut byte: u8 = 0;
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
    // MSG_CMSG_CLOEXEC | MSG_DONTWAIT
    // SAFETY: msg and its buffers are valid for the duration of the call.
    let n = unsafe {
        libc::recvmsg(
            socket,
            &mut msg,
            libc::MSG_CMSG_CLOEXEC | libc::MSG_DONTWAIT,
        )
    };
    if n < 0 {
        return Ok(None);
    }
    let cmsg_len = u64::from_ne_bytes(control.0[0..8].try_into().unwrap());
    let level = i32::from_ne_bytes(control.0[8..12].try_into().unwrap());
    let kind = i32::from_ne_bytes(control.0[12..16].try_into().unwrap());
    if n != 1 || cmsg_len != 20 || level != libc::SOL_SOCKET || kind != libc::SCM_RIGHTS {
        return Err("sandbox listener missing".to_string());
    }
    let fd = i32::from_ne_bytes(control.0[16..20].try_into().unwrap());
    Ok(Some(fd))
}

/// Bounded native poll: answer the child's open notifications until it exits
/// (`stopped()` is true) or the listener reports no more notifications.
/// Yields between batches to keep the runtime responsive.
pub fn supervise_proc(listener: RawFd, stopped: &dyn Fn() -> bool) {
    // SAFETY: fcntl(F_SETFL) takes scalar arguments.
    let _ = unsafe { libc::fcntl(listener, libc::F_SETFL, libc::O_NONBLOCK) };
    let mut pfd = libc::pollfd {
        fd: listener,
        events: libc::POLLIN,
        revents: 0,
    };
    let x64 = cfg!(target_arch = "x86_64");
    let mut iterations: u64 = 0;
    while !stopped() {
        iterations += 1;
        if iterations % 16 == 0 {
            std::thread::yield_now();
        }
        // SAFETY: pfd is one valid pollfd entry.
        let ready = unsafe { libc::poll(&mut pfd, 1, 1) };
        if ready <= 0 {
            std::thread::yield_now();
            continue;
        }
        if pfd.revents & libc::POLLIN == 0 {
            break;
        }
        let mut note: SeccompNotif = {
            // SAFETY: all-zero notif is the valid empty value.
            unsafe { std::mem::zeroed() }
        };
        // SAFETY: note is a valid seccomp_notif output buffer.
        if unsafe { libc::ioctl(listener, SECCOMP_IOCTL_NOTIF_RECV as _, &mut note) } < 0 {
            std::thread::yield_now();
            continue;
        }
        let id = note.id;
        let pid = note.pid;
        let idx = path_arg_index(note.data.nr, x64);
        let pointer = note.data.args[idx];
        let path = read_child_path(pid, pointer).unwrap_or_default();

        let compatibility = proc_compat_file(&path).map(str::to_owned);
        if let Some(name) = compatibility {
            let mut installed = false;
            if let Ok(source) = File::open(format!("/proc/{pid}/{name}")) {
                let add = SeccompNotifAddfd {
                    id,
                    flags: SECCOMP_ADDFD_FLAG_SEND,
                    srcfd: source.as_raw_fd() as u32,
                    newfd: 0,
                    newfd_flags: libc::O_CLOEXEC as u32,
                };
                // SAFETY: add is a valid seccomp_notif_addfd.
                if unsafe { libc::ioctl(listener, SECCOMP_IOCTL_NOTIF_ADDFD as _, &add) } >= 0 {
                    installed = true;
                }
                // source closes here on drop; the kernel holds its own ref.
            }
            if installed {
                continue;
            }
            // Reply EACCES: the file could not be handed over; no broader
            // /proc permission is ever granted.
            let response = SeccompNotifResp {
                id,
                val: 0,
                error: -13,
                flags: 0,
            };
            // SAFETY: response is a valid seccomp_notif_resp.
            let _ = unsafe { libc::ioctl(listener, SECCOMP_IOCTL_NOTIF_SEND as _, &response) };
        } else {
            // CONTINUE never bypasses Landlock, including a changed path
            // pointer copied by the kernel at reply time.
            let response = SeccompNotifResp {
                id,
                val: 0,
                error: 0,
                flags: SECCOMP_USER_NOTIF_FLAG_CONTINUE,
            };
            // SAFETY: response is a valid seccomp_notif_resp.
            let _ = unsafe { libc::ioctl(listener, SECCOMP_IOCTL_NOTIF_SEND as _, &response) };
        }
    }
    // SAFETY: listener is ours to close.
    unsafe { libc::close(listener) };
}

fn read_child_path(pid: u32, pointer: u64) -> Option<String> {
    let mem = File::open(format!("/proc/{pid}/mem")).ok()?;
    let mut bytes = [0u8; MAX_PATH_READ];
    let n = mem.read_at(&mut bytes, pointer).ok()? as usize;
    let end = bytes[..n].iter().position(|&b| b == 0)?;
    Some(String::from_utf8_lossy(&bytes[..end]).into_owned())
}

/// Test-only: send one fd with SCM_RIGHTS over a socket (the launcher builds
/// its own zero-allocation copy of this path).
#[cfg(test)]
fn send_fd(socket: RawFd, fd: RawFd) -> bool {
    let mut byte: u8 = 1;
    let mut iov = libc::iovec {
        iov_base: &mut byte as *mut u8 as *mut libc::c_void,
        iov_len: 1,
    };
    let mut control = AlignedControl([0u8; 24]);
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.0.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen = control.0.len();
    control.0[0..8].copy_from_slice(&20u64.to_ne_bytes());
    control.0[8..12].copy_from_slice(&(libc::SOL_SOCKET).to_ne_bytes());
    control.0[12..16].copy_from_slice(&(libc::SCM_RIGHTS).to_ne_bytes());
    control.0[16..20].copy_from_slice(&fd.to_ne_bytes());
    let sent = unsafe { libc::sendmsg(socket, &msg, 0) };
    sent == 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_struct_sizes_match_the_ioctl_contracts() {
        assert_eq!(std::mem::size_of::<SeccompNotif>(), 80);
        assert_eq!(std::mem::size_of::<SeccompNotifResp>(), 24);
        assert_eq!(std::mem::size_of::<SeccompNotifAddfd>(), 24);
        assert_eq!(std::mem::size_of::<AlignedControl>(), 24);
        assert_eq!(std::mem::align_of::<AlignedControl>(), 8);
    }

    #[test]
    fn path_argument_index_matches_open_and_openat() {
        assert_eq!(path_arg_index(2, true), 0); // open
        assert_eq!(path_arg_index(257, true), 1); // openat
        assert_eq!(path_arg_index(437, true), 1); // openat2
        assert_eq!(path_arg_index(56, false), 1); // arm64 openat
        assert_eq!(path_arg_index(437, false), 1);
    }

    #[test]
    fn only_the_childs_own_proc_runtime_files_are_brokered() {
        for name in ["maps", "statm", "status", "stat", "limits", "cgroup"] {
            assert_eq!(proc_compat_file(&format!("/proc/self/{name}")), Some(name));
            assert_eq!(
                proc_compat_file(&format!("/proc/thread-self/{name}")),
                Some(name)
            );
        }
        for path in [
            "/proc/self/environ",
            "/proc/1/maps",
            "/proc/self/root/etc/shadow",
            "/etc/passwd",
            "",
        ] {
            assert_eq!(proc_compat_file(path), None);
        }
    }

    #[test]
    fn listener_fd_transfer_round_trips_over_a_socket_pair() {
        let (a, b) = socket_pair().expect("socketpair");
        let mut pipe = [0i32; 2];
        // SAFETY: pipe is a valid two-int array.
        assert_eq!(unsafe { libc::pipe(pipe.as_mut_ptr()) }, 0);
        assert!(send_fd(a, pipe[0]));
        let received = receive_listener(b).expect("recv").expect("one fd");
        // SAFETY: single-byte write into our pipe.
        assert_eq!(
            unsafe { libc::write(pipe[1], b"x".as_ptr() as *const _, 1) },
            1
        );
        let mut buf = [0u8; 1];
        // SAFETY: single-byte read from the transferred fd.
        assert_eq!(
            unsafe { libc::read(received, buf.as_mut_ptr() as *mut _, 1) },
            1
        );
        assert_eq!(buf[0], b'x');
        // SAFETY: closing our own test fds.
        unsafe {
            libc::close(received);
            libc::close(pipe[0]);
            libc::close(pipe[1]);
            libc::close(a);
            libc::close(b);
        }
    }

    #[test]
    fn receive_listener_returns_none_when_nothing_is_pending() {
        let (a, b) = socket_pair().expect("socketpair");
        assert!(matches!(receive_listener(b), Ok(None)));
        // SAFETY: closing our own test fds.
        unsafe {
            libc::close(a);
            libc::close(b);
        }
    }
}

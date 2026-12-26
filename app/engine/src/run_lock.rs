#![allow(dead_code)] // wired into the run/tick entry points by the next R4 chunk.

//! `lib/runLock.ts`, ported: the single-instance OS advisory lock for
//! `phantombot run` and `phantombot tick`.
//!
//! The lock is the kernel's, not a PID file: an exclusive `flock` on POSIX
//! (LockFileEx on Windows) held for the process lifetime and released by the
//! OS even on SIGKILL, so there is no stale-lock state to reclaim and no
//! TOCTOU race. The PID written into the file is informational only.
//!
//! The file is never deleted on release: unlinking it would hand out a new
//! inode and let two starters lock different objects.

use std::path::{Path, PathBuf};

/// A held lock. Dropping it releases the lock and closes the handle.
#[derive(Debug)]
pub struct LockHandle {
    pub path: PathBuf,
    #[cfg(unix)]
    fd: i32,
    #[cfg(windows)]
    handle: Option<std::os::windows::io::OwnedHandle>,
    released: bool,
}

impl LockHandle {
    /// Release the lock. Idempotent; dropping the handle does the same.
    pub fn release(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        #[cfg(unix)]
        unsafe {
            libc::flock(self.fd, libc::LOCK_UN);
            libc::close(self.fd);
        }
        #[cfg(windows)]
        {
            // Closing the handle releases the LockFileEx lock.
            self.handle.take();
        }
    }
}

impl Drop for LockHandle {
    fn drop(&mut self) {
        self.release();
    }
}

/// Another process holds the lock; `pid` is the holder's recorded PID when
/// readable (informational only).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockConflict {
    pub path: PathBuf,
    pub pid: Option<i32>,
}

/// `defaultLockPath`: `$XDG_RUNTIME_DIR/phantombot.run.lock`, `%TEMP%` on
/// Windows, else a user-scoped dir under `$HOME` (never `/tmp`, #365).
pub fn default_lock_path() -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(v) if !v.is_empty() => PathBuf::from(v).join("phantombot.run.lock"),
        _ => {
            #[cfg(windows)]
            {
                std::env::temp_dir().join("phantombot.run.lock")
            }
            #[cfg(not(windows))]
            {
                let uid = unsafe { libc::getuid() };
                crate::paths::home()
                    .join(".cache")
                    .join("phantombot")
                    .join("run")
                    .join(format!("phantombot-{uid}.run.lock"))
            }
        }
    }
}

/// `defaultTickLockPath`: `$XDG_STATE_HOME/phantombot/tick.lock`.
pub fn default_tick_lock_path() -> PathBuf {
    crate::paths::xdg_state_home()
        .join("phantombot")
        .join("tick.lock")
}

fn lock_payload() -> String {
    format!("{}\n", std::process::id())
}

fn read_holder_pid(path: &Path) -> Option<i32> {
    let text = std::fs::read_to_string(path).ok()?;
    let first = text.lines().next().unwrap_or("").trim();
    let n: i32 = first.parse().ok()?;
    if n > 0 {
        Some(n)
    } else {
        None
    }
}

/// `acquireRunLock`: an exclusive non-blocking OS lock on `path`.
pub fn acquire_run_lock(path: &Path) -> Result<LockHandle, LockConflict> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    #[cfg(unix)]
    {
        acquire_posix(path)
    }
    #[cfg(windows)]
    {
        acquire_windows(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        Err(LockConflict {
            path: path.to_path_buf(),
            pid: None,
        })
    }
}

#[cfg(unix)]
fn acquire_posix(path: &Path) -> Result<LockHandle, LockConflict> {
    use std::os::unix::ffi::OsStrExt;
    let conflict = |pid: Option<i32>| LockConflict {
        path: path.to_path_buf(),
        pid,
    };
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|_| conflict(None))?;
    // O_CLOEXEC so the lock fd never leaks into spawned children.
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_CREAT | libc::O_RDWR | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        return Err(conflict(None));
    }
    // LOCK_NB: the only expected failure is "held". Retry a couple of times
    // to ride out EINTR; a genuinely held lock fails closed.
    let mut rc = -1;
    for _ in 0..3 {
        rc = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            break;
        }
        if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            break;
        }
    }
    if rc != 0 {
        let pid = read_holder_pid(path);
        unsafe { libc::close(fd) };
        return Err(conflict(pid));
    }
    // We hold the lock. Record our PID (informational only).
    let payload = lock_payload();
    unsafe {
        libc::ftruncate(fd, 0);
        let _ = libc::write(fd, payload.as_ptr() as *const libc::c_void, payload.len());
    }
    Ok(LockHandle {
        path: path.to_path_buf(),
        fd,
        released: false,
    })
}

#[cfg(windows)]
fn acquire_windows(path: &Path) -> Result<LockHandle, LockConflict> {
    use std::ffi::c_void;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, IntoRawHandle, OwnedHandle};

    // Lock a single byte at a high sentinel offset (legal beyond EOF), so the
    // PID at offset 0 stays readable by a conflicting starter.
    const LOCK_OFFSET_LOW: u32 = 0x4000_0000;
    const LOCK_OFFSET_HIGH: u32 = 0;
    const LOCKFILE_FAIL_IMMEDIATELY: u32 = 0x0000_0001;
    const LOCKFILE_EXCLUSIVE_LOCK: u32 = 0x0000_0002;

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        h_event: *mut c_void,
    }

    extern "system" {
        fn LockFileEx(
            h_file: *mut c_void,
            flags: u32,
            reserved: u32,
            bytes_low: u32,
            bytes_high: u32,
            overlapped: *mut Overlapped,
        ) -> i32;
    }

    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(path)
        .map_err(|_| LockConflict {
            path: path.to_path_buf(),
            pid: None,
        })?;
    let mut ov = Overlapped {
        internal: 0,
        internal_high: 0,
        offset: LOCK_OFFSET_LOW,
        offset_high: LOCK_OFFSET_HIGH,
        h_event: std::ptr::null_mut(),
    };
    let rc = unsafe {
        LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut ov,
        )
    };
    if rc == 0 {
        let pid = read_holder_pid(path);
        return Err(LockConflict {
            path: path.to_path_buf(),
            pid,
        });
    }
    let handle = unsafe { OwnedHandle::from_raw_handle(file.into_raw_handle()) };
    let _ = std::fs::write(path, lock_payload());
    Ok(LockHandle {
        path: path.to_path_buf(),
        handle: Some(handle),
        released: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_acquire_conflicts_and_release_frees_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tick.lock");
        let mut first = acquire_run_lock(&path).unwrap();
        let conflict = acquire_run_lock(&path).unwrap_err();
        assert_eq!(conflict.path, path);
        assert_eq!(conflict.pid, Some(std::process::id() as i32));
        first.release();
        let again = acquire_run_lock(&path).unwrap();
        drop(again);
    }

    #[test]
    fn lock_file_records_holder_pid() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.lock");
        let _h = acquire_run_lock(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, format!("{}\n", std::process::id()));
    }

    #[test]
    fn default_paths_are_user_scoped() {
        let tick = default_tick_lock_path();
        assert!(tick.ends_with("phantombot/tick.lock"));
        let run = default_lock_path();
        assert!(run.ends_with("phantombot.run.lock"));
    }
}

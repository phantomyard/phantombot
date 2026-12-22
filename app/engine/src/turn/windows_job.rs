//! Windows Job Object support for process-tree ownership
//! (src/lib/windowsJob.ts + `windowsKillTree` in src/lib/processGroup.ts).
//!
//! A PID walk (`taskkill /T`) is inherently racy: a child can escape between
//! enumeration and termination, or a recycled PID can identify a new process.
//! `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` gives the parent an OS-owned lifetime
//! boundary instead. This module is deliberately a no-op off Windows.

/// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
pub const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

/// A kill-on-close Job Object holding the harness child's process tree.
///
/// `assign` puts a pid in the job; `close` releases the handle, which kills
/// every process still in the job. Both are safe to call more than once.
pub struct WindowsJob {
    #[cfg(windows)]
    handle: std::sync::Mutex<Option<JobHandle>>,
}

#[cfg(windows)]
struct JobHandle(*mut std::ffi::c_void);

// SAFETY: a job handle is kernel-owned; the Win32 calls that take it can run
// on any thread.
#[cfg(windows)]
unsafe impl Send for JobHandle {}

/// Create a kill-on-close job, or `None` when the host cannot provide one
/// (`createWindowsJob`).
pub fn create_windows_job() -> Option<WindowsJob> {
    #[cfg(windows)]
    {
        win::create().map(|h| WindowsJob {
            handle: std::sync::Mutex::new(Some(JobHandle(h))),
        })
    }
    #[cfg(not(windows))]
    {
        None
    }
}

impl WindowsJob {
    /// Put `pid` in the job (`assign`). False when the job is closed, the pid
    /// is not a positive integer, or `OpenProcess` / `AssignProcessToJobObject`
    /// refuses the process.
    pub fn assign(&self, pid: u32) -> bool {
        #[cfg(windows)]
        {
            if pid == 0 {
                return false;
            }
            let guard = self.handle.lock().unwrap();
            match guard.as_ref() {
                Some(h) => win::assign(h.0, pid),
                None => false,
            }
        }
        #[cfg(not(windows))]
        {
            let _ = pid;
            false
        }
    }

    /// Close the job handle once (`close`). Every process still in the job is
    /// killed by the kernel via `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
    pub fn close(&self) {
        #[cfg(windows)]
        {
            let mut guard = self.handle.lock().unwrap();
            if let Some(h) = guard.take() {
                win::close(h.0);
            }
        }
    }
}

impl Drop for WindowsJob {
    fn drop(&mut self) {
        self.close();
    }
}

/// `windowsKillTree`: force-terminate a Windows process tree via
/// `taskkill /PID <pid> /T /F`.
///
/// Always force (`/F`), ignoring the SIGTERM/SIGKILL distinction: a Windows
/// console process tree does not honour the graceful WM_CLOSE that `taskkill`
/// without `/F` sends, and `taskkill /T` without `/F` returns exit 128 against
/// a still-alive console tree — indistinguishable from "no such process".
/// With `/F`, exit 128 reliably means the PID genuinely doesn't exist, so it
/// maps to the POSIX ESRCH branch (false). A missing `taskkill` also returns
/// false: nothing was delivered. Any other failure logs and reports true, as
/// the TypeScript helper does (a signal was attempted; the caller's exit
/// poll then settles).
pub fn windows_kill_tree(pid: u32) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut cmd = std::process::Command::new("taskkill");
        cmd.args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        cmd.creation_flags(CREATE_NO_WINDOW);
        match cmd.status() {
            Ok(status) => match status.code() {
                Some(0) => true,
                // taskkill exits 128 ("process not found") when the tree is
                // already gone.
                Some(128) => false,
                other => {
                    // TS logs `error: (e as Error).message`; with
                    // `stdio: "ignore"` and a non-zero exit Node's message is
                    // exactly this line (verified against node).
                    let error = format!("Command failed: taskkill /PID {pid} /T /F");
                    crate::log::warn(
                        "processGroup: taskkill failed",
                        &[
                            ("pid", serde_json::json!(pid)),
                            ("status", serde_json::json!(other)),
                            ("error", serde_json::json!(error)),
                        ],
                    );
                    true
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                crate::log::warn(
                    "processGroup: taskkill not found on PATH",
                    &[("pid", serde_json::json!(pid))],
                );
                false
            }
            Err(e) => {
                crate::log::warn(
                    "processGroup: taskkill failed",
                    &[
                        ("pid", serde_json::json!(pid)),
                        ("error", serde_json::json!(e.to_string())),
                    ],
                );
                true
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
        false
    }
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;

    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: u32 = 9;
    const PROCESS_SET_QUOTA: u32 = 0x0100;
    const PROCESS_TERMINATE: u32 = 0x0001;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(sa: *const c_void, name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(
            job: *mut c_void,
            class: u32,
            info: *const c_void,
            len: u32,
        ) -> i32;
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    pub fn create() -> Option<*mut c_void> {
        // SAFETY: plain Win32 calls with null attributes and a stack buffer
        // that lives for the duration of the call.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return None;
            }
            // JOBOBJECT_EXTENDED_LIMIT_INFORMATION is 144 bytes on supported
            // Windows ABIs. LimitFlags is the third field of the nested basic
            // structure at byte offset 16; zero-fill preserves every other
            // limit.
            let mut info = [0u8; 144];
            info[16..20].copy_from_slice(&super::JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE.to_le_bytes());
            if SetInformationJobObject(
                job,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                info.as_ptr() as *const c_void,
                info.len() as u32,
            ) == 0
            {
                CloseHandle(job);
                return None;
            }
            Some(job)
        }
    }

    pub fn assign(job: *mut c_void, pid: u32) -> bool {
        // SAFETY: job is a live handle owned by WindowsJob; the process handle
        // returned by OpenProcess is closed right after the assignment.
        unsafe {
            let process = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
            if process.is_null() {
                return false;
            }
            let ok = AssignProcessToJobObject(job, process) != 0;
            CloseHandle(process);
            ok
        }
    }

    pub fn close(job: *mut c_void) {
        // SAFETY: job was created by CreateJobObjectW and is closed once.
        unsafe {
            CloseHandle(job);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_is_a_no_op_off_windows() {
        #[cfg(not(windows))]
        assert!(create_windows_job().is_none());
        #[cfg(not(windows))]
        assert!(!windows_kill_tree(std::process::id()));
    }

    #[cfg(windows)]
    #[test]
    fn creates_a_kill_on_close_job_and_assigns_a_child() {
        let job = create_windows_job().expect("job object");
        let mut child = std::process::Command::new("cmd")
            .args(["/C", "ping", "-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn child");
        assert!(job.assign(child.id()));
        job.close();
        // Closing the job kills every process still in it.
        let status = child.wait().expect("wait child");
        assert!(!status.success());
        // Closed jobs refuse further assignments. Spawn a FRESH live child:
        // asserting against the already-reaped pid would fail in OpenProcess
        // regardless and would not exercise the closed-job guard itself.
        let mut second = std::process::Command::new("cmd")
            .args(["/C", "ping", "-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn second child");
        assert!(!job.assign(second.id()));
        let _ = second.kill();
        let _ = second.wait();
    }

    #[cfg(windows)]
    #[test]
    fn windows_kill_tree_force_terminates_a_child_tree() {
        let mut child = std::process::Command::new("cmd")
            .args(["/C", "ping", "-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn child");
        assert!(windows_kill_tree(child.id()));
        let status = child.wait().expect("wait child");
        assert!(!status.success());
        // The pid is gone now: taskkill's exit 128 maps to false.
        assert!(!windows_kill_tree(child.id()));
    }
}

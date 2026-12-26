//! Windows: programs that outlive the command that started them.
//!
//! A child started by std inherits every inheritable handle of its parent, not
//! only the three it was given. When someone captures this command's output,
//! its own stdout is such a handle: a background worker then holds the pipe
//! open, and whoever reads it waits until the worker ends too.

use std::ffi::c_void;

const HANDLE_FLAG_INHERIT: u32 = 1;

#[link(name = "kernel32")]
extern "system" {
    fn GetStdHandle(which: u32) -> *mut c_void;
    fn SetHandleInformation(handle: *mut c_void, mask: u32, flags: u32) -> i32;
}

/// Call before starting such a program. Later children still get the stdio
/// they are given: std passes them its own inheritable copies.
pub fn keep_own_stdio_from_children() {
    for which in [-10i32, -11, -12] {
        // SAFETY: only changes a flag on this process's own standard handles;
        // a missing or invalid one makes the call fail, which is fine.
        unsafe {
            SetHandleInformation(GetStdHandle(which as u32), HANDLE_FLAG_INHERIT, 0);
        }
    }
}

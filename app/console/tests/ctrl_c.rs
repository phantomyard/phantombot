//! Review (Kai, #853): the launcher's Ctrl+C guard was the inherited
//! `SetConsoleCtrlHandler(NULL, TRUE)` ignore flag, so the app and its engine
//! never saw Ctrl+C. This runs the REAL launcher in a private console in
//! front of a stand-in app (this test binary, copied as phantomyard-ai.exe),
//! sends Ctrl+C to the whole console and needs two things: the app gets it,
//! and the launcher survives to hand back the app's exit code.
#![cfg(windows)]

use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use phantomyard_ai_console::{survive_ctrl_c, win};

const ROLE: &str = "PYAI_CTRL_C_ROLE";
const DIR: &str = "PYAI_CTRL_C_DIR";
const TEST: &str = "ctrl_c_reaches_the_app_through_the_launcher";
/// The stand-in app's exit code when Ctrl+C reached it.
const GOT_IT: i32 = 7;
const CREATE_NEW_CONSOLE: u32 = 0x10;

static SEEN: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn record(event: u32) -> i32 {
    if event == win::CTRL_C_EVENT {
        SEEN.store(true, Ordering::SeqCst);
        return 1;
    }
    0
}

fn wait_for(path: &Path, limit: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < limit {
        if path.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

fn me() -> PathBuf {
    std::env::current_exe().unwrap()
}

#[test]
fn ctrl_c_reaches_the_app_through_the_launcher() {
    let dir = PathBuf::from(std::env::var_os(DIR).unwrap_or_default());
    match std::env::var(ROLE).as_deref() {
        // The stand-in app, started by the launcher.
        Ok("app") => {
            // SAFETY: registers a plain function as this process's handler.
            unsafe { win::SetConsoleCtrlHandler(Some(record), 1) };
            std::fs::write(dir.join("ready"), b"").unwrap();
            let start = Instant::now();
            while !SEEN.load(Ordering::SeqCst) && start.elapsed() < Duration::from_secs(20) {
                std::thread::sleep(Duration::from_millis(20));
            }
            std::process::exit(if SEEN.load(Ordering::SeqCst) {
                GOT_IT
            } else {
                3
            });
        }
        // Owns the private console: starts the launcher, then presses Ctrl+C.
        Ok("driver") => {
            // SAFETY: plain Win32 calls on this process's own console.
            unsafe {
                // Start from normal Ctrl+C processing whatever the CI runner
                // passed down; the driver itself survives like the launcher.
                win::SetConsoleCtrlHandler(None, 0);
            }
            survive_ctrl_c();
            let mut launcher = Command::new(dir.join("phantomyard-ai.com"))
                .args([TEST, "--exact", "--test-threads=1"])
                .env(ROLE, "app")
                .spawn()
                .unwrap();
            if !wait_for(&dir.join("ready"), Duration::from_secs(20)) {
                let _ = launcher.kill();
                std::process::exit(4);
            }
            // SAFETY: Ctrl+C to every process on this private console.
            unsafe { win::GenerateConsoleCtrlEvent(win::CTRL_C_EVENT, 0) };
            let code = launcher.wait().unwrap().code().unwrap_or(5);
            std::process::exit(code);
        }
        _ => {}
    }

    // The test itself: lay out launcher + stand-in app as the installer does.
    let dir = std::env::temp_dir().join(format!("pyai-ctrl-c-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(
        env!("CARGO_BIN_EXE_phantomyard-ai-console"),
        dir.join("phantomyard-ai.com"),
    )
    .unwrap();
    std::fs::copy(me(), dir.join("phantomyard-ai.exe")).unwrap();

    use std::os::windows::process::CommandExt;
    let mut driver = Command::new(me())
        .args([TEST, "--exact", "--test-threads=1"])
        .env(ROLE, "driver")
        .env(DIR, &dir)
        .creation_flags(CREATE_NEW_CONSOLE)
        .spawn()
        .unwrap();
    let start = Instant::now();
    let code = loop {
        if let Some(status) = driver.try_wait().unwrap() {
            break status.code();
        }
        if start.elapsed() > Duration::from_secs(60) {
            let _ = driver.kill();
            break None;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let _ = std::fs::remove_dir_all(&dir);
    // 7: the app got Ctrl+C AND the launcher outlived it to pass 7 back.
    // 3: the app never saw Ctrl+C (the inherited ignore flag).
    // None/other: the launcher or driver died on Ctrl+C, or a timeout.
    assert_eq!(code, Some(GOT_IT), "launcher chain under Ctrl+C");
}

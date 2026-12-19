//! See lib.rs. A console-subsystem program (no `windows_subsystem`), which
//! is the whole point: the shell waits for it.

use std::{
    io::IsTerminal,
    process::{Command, Stdio},
};

use phantomyard_ai_console::{locate_app, opens_desktop, APP_EXE};

fn main() {
    // process::exit, not ExitCode: Windows exit codes are 32-bit.
    std::process::exit(run())
}

fn run() -> i32 {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let launcher = std::env::current_exe().unwrap_or_default();
    let Some(app) = locate_app(&launcher) else {
        eprintln!(
            "phantomyard-ai: {APP_EXE} is not next to {} or one folder up",
            launcher.display()
        );
        return 127;
    };
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let mut command = Command::new(&app);
    command.args(&args);

    if opens_desktop(&args, interactive) {
        // The app detaches from the console itself; do not hold the shell.
        return match command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(_) => 0,
            Err(err) => fail(&app, err),
        };
    }

    // Ctrl+C reaches the app and its engine through the shared console; this
    // launcher must outlive them to pass the exit code on.
    ignore_ctrl_c();
    match command.status() {
        Ok(status) => status.code().unwrap_or(1),
        Err(err) => fail(&app, err),
    }
}

fn fail(app: &std::path::Path, err: std::io::Error) -> i32 {
    eprintln!("phantomyard-ai: could not start {}: {err}", app.display());
    127
}

#[cfg(windows)]
fn ignore_ctrl_c() {
    #[link(name = "kernel32")]
    extern "system" {
        fn SetConsoleCtrlHandler(
            handler: Option<unsafe extern "system" fn(u32) -> i32>,
            add: i32,
        ) -> i32;
    }
    // SAFETY: a null handler with add=1 ignores Ctrl+C in this process only.
    unsafe {
        SetConsoleCtrlHandler(None, 1);
    }
}

#[cfg(not(windows))]
fn ignore_ctrl_c() {}

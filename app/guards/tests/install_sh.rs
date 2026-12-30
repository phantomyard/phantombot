//! install.sh's checklist, tested as a checklist — ported from
//! `tests/install-sh.test.ts`.
//!
//! The "Verifying" and service steps used to print a green tick
//! unconditionally — the verify block was a no-op `if` and the service
//! install ran under `>/dev/null 2>&1 || true`. Both would have reported
//! success for a zero-byte download or a service that never registered,
//! which is strictly worse than not checking, so each step gets a test that
//! the tick tracks reality.
//!
//! Every run gets its own tempdir HOME/SHELL/ZDOTDIR so a test can never
//! write the developer's real rc file (it did, twice: 2026-09-11 and
//! 2026-09-17).
//!
//! POSIX-only guard: it writes a `#!/bin/sh` stand-in and runs `sh install.sh`, so the
//! target is gated to unix — `cargo test --workspace` on a Windows checkout must
//! still compile (this suite never ran on Windows before either).
#![cfg(unix)]

use phantomyard_guards::repo_root;
use regex::Regex;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

struct Run {
    stdout: String,
    stderr: String,
    exit_code: i32,
}

/// Write an executable stand-in for the phantombot binary.
fn fake_bin(dir: &Path, body: &str) -> PathBuf {
    let p = dir.join("fake-phantombot");
    fs::write(&p, format!("#!/bin/sh\n{body}\n")).expect("write fake bin");
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).expect("chmod fake bin");
    p
}

fn run_installer(dev_bin: &Path, install_dir: &Path, home: &Path) -> Run {
    fs::create_dir_all(home).expect("create HOME");
    let out = Command::new("sh")
        .arg(repo_root().join("install.sh"))
        .env("HOME", home)
        .env("ZDOTDIR", home)
        .env("SHELL", "/bin/bash")
        .env("PHANTOMBOT_DEV_BIN", dev_bin)
        .env("PHANTOMBOT_INSTALL_DIR", install_dir)
        .env("PHANTOMBOT_SKIP_TUI", "1")
        .stdin(Stdio::null())
        .output()
        .expect("run install.sh");
    Run {
        stdout: String::from_utf8_lossy(&out.stdout).to_string(),
        stderr: String::from_utf8_lossy(&out.stderr).to_string(),
        exit_code: out.status.code().unwrap_or(-1),
    }
}

/// A throwaway HOME inside `dir` — never the developer's real one.
fn home_in(dir: &Path, name: &str) -> PathBuf {
    dir.join(name)
}

#[test]
fn verifying_runs_the_binary_and_fails_red_when_it_does_not_work() {
    let dir = tempfile::tempdir().unwrap();
    // The shape a truncated download or wrong-arch asset takes: the file is
    // there and executable, and it cannot run.
    let bin = fake_bin(
        dir.path(),
        "echo \"not an executable for this arch\" >&2\nexit 1",
    );
    let r = run_installer(&bin, &dir.path().join("bin"), &home_in(dir.path(), "home"));
    assert!(r.stdout.contains("Verifying"), "stdout: {}", r.stdout);
    assert!(
        !r.stdout.contains("Installation completed"),
        "stdout claimed success: {}",
        r.stdout
    );
    assert!(
        r.stderr.contains("--version failed"),
        "stderr: {}",
        r.stderr
    );
    assert_eq!(r.exit_code, 1);
}

#[test]
fn verifying_reports_the_version_it_actually_got_back() {
    let dir = tempfile::tempdir().unwrap();
    let bin = fake_bin(
        dir.path(),
        "if [ \"$1\" = \"--version\" ]; then echo \"phantombot 9.9.9\"; fi\nexit 0",
    );
    let r = run_installer(&bin, &dir.path().join("bin"), &home_in(dir.path(), "home"));
    assert!(
        r.stdout.contains("phantombot 9.9.9"),
        "stdout: {}",
        r.stdout
    );
    assert!(
        r.stdout.contains("Installation completed successfully."),
        "stdout: {}",
        r.stdout
    );
    assert_eq!(r.exit_code, 0);
}

#[test]
fn a_failed_service_install_is_surfaced_not_swallowed() {
    let dir = tempfile::tempdir().unwrap();
    // Verifies fine; the service registration is what fails.
    let bin = fake_bin(
        dir.path(),
        "if [ \"$1\" = \"--version\" ]; then echo \"phantombot 9.9.9\"; exit 0; fi\n\
         if [ \"$1\" = \"install\" ]; then echo \"systemctl: unit refused\" >&2; exit 3; fi\n\
         exit 0",
    );
    let r = run_installer(&bin, &dir.path().join("bin"), &home_in(dir.path(), "home"));
    assert!(
        r.stderr.contains("service install failed (exit 3)"),
        "stderr: {}",
        r.stderr
    );
    assert!(
        r.stderr.contains("systemctl: unit refused"),
        "stderr: {}",
        r.stderr
    );
    // The binary IS usable, so the installer must say so rather than claim
    // an unqualified success or pretend nothing happened.
    assert!(
        !r.stdout.contains("Installation completed successfully."),
        "stdout: {}",
        r.stdout
    );
    assert!(
        r.stdout.contains("the background service is not"),
        "stdout: {}",
        r.stdout
    );
}

#[test]
fn an_install_dir_containing_spaces_still_verifies_and_installs() {
    // `exec $PB_BIN` relied on word splitting, so a PHANTOMBOT_INSTALL_DIR
    // with a space in it split the binary path into two words and every call
    // site broke (review, Lena).
    let dir = tempfile::tempdir().unwrap();
    let bin = fake_bin(
        dir.path(),
        "if [ \"$1\" = \"--version\" ]; then echo \"phantombot 9.9.9\"; fi\nexit 0",
    );
    let install_dir = dir.path().join("My Programs").join("bin");
    let r = run_installer(&bin, &install_dir, &home_in(dir.path(), "home"));
    assert!(
        !r.stderr.contains("No such file or directory"),
        "stderr: {}",
        r.stderr
    );
    assert!(
        r.stdout.contains("phantombot 9.9.9"),
        "stdout: {}",
        r.stdout
    );
    assert!(
        r.stdout.contains("Installation completed successfully."),
        "stdout: {}",
        r.stdout
    );
    assert_eq!(r.exit_code, 0);
}

#[test]
fn path_setup_writes_only_the_sandboxed_homes_rc_file_once() {
    let dir = tempfile::tempdir().unwrap();
    let home = home_in(dir.path(), "home");
    let bin = fake_bin(
        dir.path(),
        "if [ \"$1\" = \"--version\" ]; then echo \"phantombot 9.9.9\"; fi\nexit 0",
    );
    let install_dir = dir.path().join("bin");
    assert_eq!(run_installer(&bin, &install_dir, &home).exit_code, 0);
    assert_eq!(run_installer(&bin, &install_dir, &home).exit_code, 0);

    let rc = fs::read_to_string(home.join(".bashrc")).expect("HOME/.bashrc");
    assert_eq!(rc.matches("# added by phantombot installer").count(), 1);
    assert!(rc.contains(install_dir.to_string_lossy().as_ref()));
}

#[test]
fn pb_bin_is_quoted_at_every_call_site() {
    let text = fs::read_to_string(repo_root().join("install.sh")).expect("install.sh");
    // An unquoted $PB_BIN is the bug itself.
    let unquoted = Regex::new(r#"[^"$]\$PB_BIN\b"#).unwrap();
    let hits: Vec<String> = text
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .filter(|l| unquoted.is_match(l))
        .map(|l| l.trim().to_string())
        .collect();
    assert!(hits.is_empty(), "unquoted $PB_BIN: {hits:#?}");
}

#[test]
fn the_success_line_never_carries_the_old_typo() {
    let text = fs::read_to_string(repo_root().join("install.sh")).expect("install.sh");
    assert!(!text.contains("succesfully"));
}

/// Phantomyard Desktop's copy in ~/.local/bin already is the phantombot; the
/// engine-only file must not take its place. No network: it stops before that.
#[cfg(target_os = "linux")]
#[test]
fn the_desktop_apps_own_copy_is_never_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let app = fake_bin(&bin, "echo 'phantombot probe: ok'");
    fs::rename(app, bin.join("phantomyard-ai")).unwrap();
    let out = Command::new("sh")
        .arg(repo_root().join("install.sh"))
        .env("PHANTOMBOT_INSTALL_DIR", &bin)
        .env("PHANTOMBOT_SKIP_TUI", "1")
        .env("HOME", dir.path())
        .env_remove("PHANTOMBOT_DEV_BIN")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success());
    assert!(said.contains("part of Phantomyard Desktop"), "{said}");
    assert!(!bin.join("phantombot").exists());
}

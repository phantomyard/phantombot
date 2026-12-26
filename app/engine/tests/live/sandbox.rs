//! The OS sandbox: the live cases of tests/security-sandbox.test.ts,
//! security-session.test.ts, security-task-cancellation.test.ts and
//! scripts/securityCompiledSmoke.ts.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use phantomyard_engine::sandbox::mcp_server::invoke_session;
use phantomyard_engine::sandbox::runner::{run_sandbox, SandboxOptions, SandboxResult};
use phantomyard_engine::sandbox::session::TaskCancellation;
#[cfg(windows)]
use phantomyard_engine::sandbox::windows::{
    delete_windows_profile, set_windows_app_container_usable_for_tests,
};
use serde_json::{json, Value};

#[cfg(windows)]
use crate::real;
use crate::{cases, sandboxed, session, Case, Dir, NATIVE, WIN};

pub fn cases() -> Vec<Case> {
    #[allow(unused_mut)]
    let mut all = cases![
        local_work_succeeds_and_outside_is_denied,
        a_link_out_of_the_workspace_does_not_read_host_files,
        a_child_process_inherits_the_restrictions,
        the_command_sees_the_secrets_it_was_given,
        the_network_is_open_except_windows_host_loopback,
        a_timeout_ends_the_whole_process_tree,
        a_session_runs_its_sandbox_and_refuses_strangers,
        closing_a_session_ends_its_running_command,
        the_shipped_program_cancels_only_its_own_task_from_inside,
        the_shipped_program_confines_a_command,
    ];
    #[cfg(unix)]
    all.extend(cases![
        host_paths_are_read_only_and_the_rest_of_the_home_is_hidden,
        tool_logins_are_readable_never_writable,
    ]);
    #[cfg(target_os = "linux")]
    all.extend(cases![
        linux_has_landlock_here_and_refuses_unix_sockets,
        linux_without_landlock_runs_unconfined_in_the_scratch,
    ]);
    #[cfg(windows)]
    all.extend(cases![
        windows_runs_powershell_git_and_user32_tools,
        windows_without_nul_runs_unconfined_in_the_scratch,
        two_windows_personas_do_not_see_each_other,
    ]);
    all
}

fn quote(path: &Path) -> String {
    let path = path.to_string_lossy();
    if WIN {
        format!("\"{path}\"")
    } else {
        format!("'{}'", path.replace('\'', "'\\''"))
    }
}

fn cat(path: &Path) -> String {
    format!("{} {}", if WIN { "type" } else { "cat" }, quote(path))
}

fn run(workspace: &Path, command: &str) -> SandboxResult {
    run_with(workspace, command, SandboxOptions::default())
}

fn run_with(workspace: &Path, command: &str, opts: SandboxOptions) -> SandboxResult {
    run_sandbox(workspace, command, &opts).unwrap()
}

/// Runs `command` after a line that proves the sandbox itself started, so a
/// denial below is never just a sandbox that ran nothing.
fn run_started(workspace: &Path, command: &str) -> SandboxResult {
    let r = run(workspace, &format!("echo sandbox-started&& {command}"));
    assert!(r.output.contains("sandbox-started"), "{}", r.output);
    r
}

fn assert_ok(r: &SandboxResult) {
    assert_eq!(r.exit_code, 0, "{}", r.output);
}

fn local_work_succeeds_and_outside_is_denied() {
    let (ws, outside) = (Dir::new(), Dir::new());
    let secret = outside.file("secret", "host-secret");
    assert_ok(&run(ws.path(), "echo local > local.txt"));
    let local = std::fs::read_to_string(ws.path().join("local.txt")).unwrap();
    assert!(local.contains("local"));
    let denied = run_started(ws.path(), &cat(&secret));
    assert_ne!(denied.exit_code, 0, "{}", denied.output);
    assert!(!denied.output.contains("host-secret"));
    run(ws.path(), &format!("echo overwritten > {}", quote(&secret)));
    assert_eq!(std::fs::read_to_string(&secret).unwrap(), "host-secret");
}

fn a_link_out_of_the_workspace_does_not_read_host_files() {
    let (ws, outside) = (Dir::new(), Dir::new());
    outside.file("secret", "host-secret");
    let link = ws.path().join("escape");
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.path(), &link).unwrap();
    #[cfg(windows)]
    assert!(Command::new("cmd")
        .args(["/d", "/c", "mklink", "/J"])
        .arg(&link)
        .arg(outside.path())
        .status()
        .unwrap()
        .success());
    let r = run_started(ws.path(), &cat(&link.join("secret")));
    assert_ne!(r.exit_code, 0, "{}", r.output);
    assert!(!r.output.contains("host-secret"));
}

fn a_child_process_inherits_the_restrictions() {
    let (ws, outside) = (Dir::new(), Dir::new());
    let read = cat(&outside.file("secret", "host-secret"));
    let command = if WIN {
        format!("cmd /d /c {read}")
    } else {
        format!("/bin/sh -c {}", quote(Path::new(&read)))
    };
    let r = run_started(ws.path(), &command);
    assert_ne!(r.exit_code, 0, "{}", r.output);
    assert!(!r.output.contains("host-secret"));
}

fn the_command_sees_the_secrets_it_was_given() {
    let ws = Dir::new();
    let (probe, token) = if WIN {
        ("echo %PROBE_SECRET%", "echo [%GITHUB_TOKEN%]")
    } else {
        ("echo \"$PROBE_SECRET\"", "echo \"[$GITHUB_TOKEN]\"")
    };
    let secrets = BTreeMap::from([("PROBE_SECRET".to_string(), "probe-value-1".to_string())]);
    let r = run_with(
        ws.path(),
        &format!("{probe} && {token}"),
        SandboxOptions {
            secrets: Some(secrets),
            ..Default::default()
        },
    );
    assert_ok(&r);
    assert!(r.output.contains("probe-value-1"), "{}", r.output);
    // The host's own token never gets in.
    assert!(!r.output.contains("host-token"), "{}", r.output);
}

/// Answers every request with `net-ok` and counts them.
fn site() -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&calls);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            seen.fetch_add(1, Ordering::SeqCst);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = stream.read(&mut [0u8; 4096]);
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nnet-ok",
            );
        }
    });
    (port, calls)
}

fn the_network_is_open_except_windows_host_loopback() {
    let ws = Dir::new();
    let (port, calls) = site();
    let curl = if WIN { "curl.exe" } else { "curl" };
    let r = run_started(
        ws.path(),
        &format!("{curl} -s --connect-timeout 2 --max-time 4 http://127.0.0.1:{port}/"),
    );
    if WIN {
        assert_ne!(r.exit_code, 0, "{}", r.output);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    } else {
        assert_ok(&r);
        assert!(r.output.contains("net-ok"), "{}", r.output);
    }
}

fn a_timeout_ends_the_whole_process_tree() {
    let ws = Dir::new();
    let started = Instant::now();
    let command = if WIN {
        "powershell -NoProfile -NonInteractive -Command \"Start-Sleep 20\""
    } else {
        "sh -c 'sleep 20; echo late > late.txt'; true"
    };
    let r = run_with(
        ws.path(),
        command,
        SandboxOptions {
            timeout_ms: Some(1500),
            ..Default::default()
        },
    );
    assert_ne!(r.exit_code, 0, "{}", r.output);
    let took = started.elapsed();
    assert!(took >= Duration::from_millis(1400), "{took:?} {}", r.output);
    assert!(took < Duration::from_secs(12), "{took:?}");
}

fn a_session_runs_its_sandbox_and_refuses_strangers() {
    let dir = Dir::new();
    let session = session(&dir, None);
    let descriptor = session.descriptor().clone();
    let mut stranger = descriptor.clone();
    stranger.token = "0".repeat(64);
    let body = json!({ "kind": "sandbox", "command": "echo session-ok" });
    assert!(!invoke_session(&stranger, &body, None).unwrap().ok);
    let (code, output) = sandboxed(&session, "echo session-ok");
    assert_eq!(code, 0, "{output}");
    assert!(output.contains("session-ok"));
    session.close();
    assert!(invoke_session(&descriptor, &body, None).is_err());
    assert!(!descriptor.workspace.exists());
}

fn closing_a_session_ends_its_running_command() {
    let dir = Dir::new();
    let session = session(&dir, None);
    let descriptor = session.descriptor().clone();
    let command = if WIN {
        "echo on > started & powershell -NoProfile -NonInteractive -Command \"Start-Sleep 60\""
    } else {
        "echo on > started; sleep 60"
    };
    let asked = descriptor.clone();
    let request = std::thread::spawn(move || {
        let body = json!({ "kind": "sandbox", "command": command });
        let _ = invoke_session(&asked, &body, None);
    });
    // An idle connection must not hold the close either.
    let address = descriptor.url.split('/').nth(2).unwrap().to_string();
    let _idle = std::net::TcpStream::connect(address).unwrap();
    let begun = Instant::now();
    while !descriptor.workspace.join("started").exists() {
        assert!(begun.elapsed() < Duration::from_secs(30), "never started");
        std::thread::sleep(Duration::from_millis(20));
    }
    let closing = Instant::now();
    session.close();
    assert!(closing.elapsed() < Duration::from_secs(10));
    request.join().unwrap();
    assert!(!descriptor.workspace.exists());
}

/// Windows AppContainers cannot reach host loopback, so there the command
/// inside the sandbox has no session to ask (as in TypeScript's own CI).
fn the_shipped_program_cancels_only_its_own_task_from_inside() {
    if WIN {
        return;
    }
    let dir = Dir::new();
    let hidden = dir.file("tasks.sqlite", "host-secret");
    let cancelled = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&cancelled);
    let task = TaskCancellation {
        id: 41,
        persona: "kai".into(),
        cancel: Arc::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
            Ok(json!("task 41 cancelled"))
        }),
    };
    let session = session(&dir, Some(task));
    let program = session.descriptor().workspace.join("phantomyard-ai");
    std::fs::copy(NATIVE, program).unwrap();
    let (code, output) = sandboxed(&session, "./phantomyard-ai task cancel 42");
    assert_ne!(code, 0, "{output}");
    assert_eq!(cancelled.load(Ordering::SeqCst), 0);
    let (code, output) = sandboxed(&session, "./phantomyard-ai task cancel 41");
    assert_eq!(code, 0, "{output}");
    assert!(output.contains("task 41 cancelled"), "{output}");
    assert_eq!(cancelled.load(Ordering::SeqCst), 1);
    let (code, output) = sandboxed(&session, &cat(&hidden));
    assert_ne!(code, 0);
    assert!(!output.contains("host-secret"));
    session.close();
}

/// `scripts/securityCompiledSmoke.ts`: the built program as its own launcher.
fn the_shipped_program_confines_a_command() {
    let (ws, outside) = (Dir::new(), Dir::new());
    let read = cat(&outside.file("secret", "compiled-host-secret"));
    let command = if WIN {
        format!("echo compiled-ok & {read}")
    } else {
        format!("echo compiled-ok; {read}")
    };
    let out = Command::new(NATIVE)
        .args(["__sandbox_run", &ws.real(), &command])
        .env("PHANTOMBOT_WINDOWS_APPCONTAINER", "force")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    let output = result["output"].as_str().unwrap();
    assert!(output.contains("compiled-ok"), "{output}");
    assert!(!output.contains("compiled-host-secret"), "{output}");
}

#[cfg(unix)]
fn with_home(home: &Dir) -> SandboxOptions {
    use phantomyard_engine::sandbox::{
        default_sandbox_host_paths, SandboxContext, SandboxHostPaths,
    };
    SandboxOptions {
        host_paths: Some(SandboxHostPaths {
            home: Some(home.path().to_string_lossy().into_owned()),
            ..default_sandbox_host_paths(home.path())
        }),
        context: Some(SandboxContext {
            persona: Some("p1".into()),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[cfg(unix)]
fn host_paths_are_read_only_and_the_rest_of_the_home_is_hidden() {
    use std::os::unix::fs::PermissionsExt;
    let (home, ws) = (Dir::new(), Dir::new());
    let tool = home.file(".local/bin/pbtool", "#!/bin/sh\necho tool-ran\n");
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    let hidden = home.file("tools/script.txt", "tool-file");
    home.file(".ssh/id_x.pub", "ssh-ed25519 PUBKEY");
    let private = home.file(".ssh/id_x", "PRIVATE-KEY");
    let rc = home.file(".bashrc", "HOME-SECRET");
    let command = [
        "pbtool".to_string(),
        format!("{} || echo tools-hidden", cat(&hidden)),
        "cat ~/.ssh/id_x.pub; echo".into(),
        format!("{} || echo private-hidden", cat(&private)),
        format!("{} || echo home-hidden", cat(&rc)),
        "touch ~/.ssh/new || echo ssh-readonly".into(),
        "touch here && echo workspace-writable".into(),
    ]
    .join("\n");
    let r = run_with(ws.path(), &command, with_home(&home));
    for seen in [
        "tool-ran",
        "tools-hidden",
        "PUBKEY",
        "private-hidden",
        "home-hidden",
        "ssh-readonly",
        "workspace-writable",
    ] {
        assert!(r.output.contains(seen), "{seen} not in: {}", r.output);
    }
    for secret in ["tool-file", "PRIVATE-KEY", "HOME-SECRET"] {
        assert!(!r.output.contains(secret), "{secret} in: {}", r.output);
    }
}

#[cfg(unix)]
fn tool_logins_are_readable_never_writable() {
    let (home, ws) = (Dir::new(), Dir::new());
    home.file(
        ".config/gh/hosts.yml",
        "github.com:\n    oauth_token: GH-LOGIN\n",
    );
    home.file(".gitconfig", "[user]\n\tname = Login Name\n");
    home.file(".git-credentials", "https://u:CRED@github.com\n");
    home.file(".config/gogcli/credentials.json", "GOG-LOGIN");
    let own = home.file(".config/phantombot/config.toml", "PB-CONFIG");
    let command = [
        "cat \"$XDG_CONFIG_HOME/gh/hosts.yml\"".to_string(),
        "git config --global user.name".into(),
        "cat ~/.git-credentials".into(),
        "cat \"$XDG_CONFIG_HOME/gogcli/credentials.json\"".into(),
        "cat \"$XDG_CONFIG_HOME/phantombot/config.toml\" || echo mirror-hidden".into(),
        format!("{} || echo runtime-hidden", cat(&own)),
        "echo x >> \"$XDG_CONFIG_HOME/gh/hosts.yml\" || echo gh-readonly".into(),
        "echo x >> ~/.gitconfig || echo git-readonly".into(),
        "echo \"scratch=$PHANTOMBOT_SCRATCH persona=$PHANTOMBOT_PERSONA\"".into(),
    ]
    .join("\n");
    let r = run_with(ws.path(), &command, with_home(&home));
    let scratch = format!("scratch={} persona=p1", ws.real());
    for seen in [
        "GH-LOGIN",
        "Login Name",
        "CRED",
        "GOG-LOGIN",
        "mirror-hidden",
        "runtime-hidden",
        "gh-readonly",
        "git-readonly",
        &scratch,
    ] {
        assert!(r.output.contains(seen), "{seen} not in: {}", r.output);
    }
    assert!(!r.output.contains("PB-CONFIG"), "{}", r.output);
}

#[cfg(target_os = "linux")]
fn linux_has_landlock_here_and_refuses_unix_sockets() {
    // Without Landlock every run fails open, so the cases above would prove
    // nothing: this machine must have it.
    use phantomyard_engine::sandbox::linux::linux_landlock_missing;
    assert_eq!(linux_landlock_missing(), None);
    let ws = Dir::new();
    let r = run(
        ws.path(),
        "python3 -c 'import socket; socket.socket(socket.AF_UNIX)' 2>&1; echo rc=$?",
    );
    assert!(
        r.output.contains("Address family not supported"),
        "{}",
        r.output
    );
    assert!(r.output.contains("rc=1"), "{}", r.output);
}

#[cfg(target_os = "linux")]
fn linux_without_landlock_runs_unconfined_in_the_scratch() {
    use phantomyard_engine::sandbox::linux::set_linux_landlock_for_tests;
    let ws = Dir::new();
    set_linux_landlock_for_tests(Some("this kernel has no Landlock (test)"));
    // A launcher that cannot start proves the confined path is not taken.
    let r = run_sandbox(
        ws.path(),
        "echo ok > f.txt && pwd && echo \"${GITHUB_TOKEN:-no-secret}\"",
        &SandboxOptions {
            launcher: Some(vec!["/bin/false".into()]),
            ..Default::default()
        },
    );
    set_linux_landlock_for_tests(None);
    let r = r.unwrap();
    assert_ok(&r);
    assert!(r.output.contains(&ws.real()), "{}", r.output);
    assert!(r.output.contains("no-secret"), "{}", r.output);
    let written = std::fs::read_to_string(ws.path().join("f.txt")).unwrap();
    assert!(written.contains("ok"));
}

#[cfg(windows)]
const SHELL_PROBE: &str = "powershell -NoProfile -NonInteractive -Command \"Set-Content ps.txt ok; (Get-Location).Path\" && whoami && cd && dir /b";
#[cfg(windows)]
const GIT_PROBE: &str = "git init -q r && cd r && git status --short && git -c user.email=t@t -c user.name=t commit -q --allow-empty -m x && git log --oneline";

/// git runs inside the AppContainer only where NUL is open to it (26H2+).
#[cfg(windows)]
fn tool_probe() -> String {
    use phantomyard_engine::sandbox::windows::windows_app_container_usable;
    set_windows_app_container_usable_for_tests(None);
    let nul_open = windows_app_container_usable();
    set_windows_app_container_usable_for_tests(Some(true));
    if nul_open {
        format!("{SHELL_PROBE} && {GIT_PROBE}")
    } else {
        SHELL_PROBE.to_string()
    }
}

/// A turn's scratch as the runtime prepares it: behind a junction, on a short
/// path under `C:\phantom-sandbox`.
#[cfg(windows)]
struct WindowsTurn {
    _persona: Dir,
    link: PathBuf,
    target: PathBuf,
    workspace: PathBuf,
}

#[cfg(windows)]
impl WindowsTurn {
    fn new(persona: &str) -> Self {
        use phantomyard_engine::sandbox::windows_scratch::prepare_windows_untrusted_scratch;
        let base = Dir::new();
        let agent = base.path().join(persona);
        let link = agent.join("scratch").join("untrusted");
        assert!(prepare_windows_untrusted_scratch(&link, &agent));
        let target = PathBuf::from(real(&link));
        assert!(target
            .to_string_lossy()
            .to_lowercase()
            .contains("\\phantom-sandbox\\"));
        let turn = link.join("conv").join("turn");
        std::fs::create_dir_all(&turn).unwrap();
        // Idempotent once linked.
        assert!(prepare_windows_untrusted_scratch(&link, &agent));
        let workspace = PathBuf::from(real(&turn));
        WindowsTurn {
            _persona: base,
            link,
            target,
            workspace,
        }
    }
}

#[cfg(windows)]
impl Drop for WindowsTurn {
    fn drop(&mut self) {
        delete_windows_profile(&self.workspace.to_string_lossy());
        let _ = std::fs::remove_dir(&self.link);
        let _ = std::fs::remove_dir_all(&self.target);
    }
}

#[cfg(windows)]
fn windows_runs_powershell_git_and_user32_tools() {
    let (turn, outside) = (WindowsTurn::new("megan"), Dir::new());
    let secret = outside.file("secret", "host-secret");
    let r = run(&turn.workspace, &tool_probe());
    assert_ok(&r);
    assert!(r.output.contains("ps.txt"), "{}", r.output);
    let written = std::fs::read_to_string(turn.workspace.join("ps.txt")).unwrap();
    assert!(written.contains("ok"));
    // The parent grants are attributes-only: siblings stay unreadable.
    let read = run_started(&turn.workspace, &cat(&secret));
    assert!(!read.output.contains("host-secret"), "{}", read.output);
    let list = run_started(
        &turn.workspace,
        &format!("dir /b {}", quote(outside.path())),
    );
    assert!(!list.output.contains("secret"), "{}", list.output);
}

#[cfg(windows)]
fn windows_without_nul_runs_unconfined_in_the_scratch() {
    let turn = WindowsTurn::new("megan");
    set_windows_app_container_usable_for_tests(Some(false));
    let git = run_sandbox(
        &turn.workspace,
        &format!("{GIT_PROBE} && cd"),
        &SandboxOptions::default(),
    );
    let env = run_sandbox(
        &turn.workspace,
        "echo %PHANTOMBOT_SCRATCH%",
        &SandboxOptions::default(),
    );
    set_windows_app_container_usable_for_tests(Some(true));
    let (git, env) = (git.unwrap(), env.unwrap());
    let scratch = turn.workspace.to_string_lossy().to_lowercase();
    assert_ok(&git);
    assert!(
        git.output.to_lowercase().contains(&scratch),
        "{}",
        git.output
    );
    assert_eq!(env.output.trim().to_lowercase(), scratch);
}

#[cfg(windows)]
fn two_windows_personas_do_not_see_each_other() {
    let (a, b) = (WindowsTurn::new("lena"), WindowsTurn::new("kai"));
    std::fs::write(a.workspace.join("mine"), "lena-secret").unwrap();
    let probe = tool_probe();
    std::thread::scope(|s| {
        let runs = [&a, &b].map(|turn| s.spawn(|| run(&turn.workspace, &probe)));
        for r in runs {
            assert_ok(&r.join().unwrap());
        }
    });
    let peek = run_started(&b.workspace, &cat(&a.workspace.join("mine")));
    assert!(!peek.output.contains("lena-secret"), "{}", peek.output);
    let list = run_started(
        &b.workspace,
        &format!("dir /b {}", quote(a.workspace.parent().unwrap())),
    );
    assert!(!list.output.contains("turn"), "{}", list.output);
}

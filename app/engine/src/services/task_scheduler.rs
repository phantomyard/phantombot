//! `lib/taskScheduler.ts`, ported: Windows Task Scheduler backend — the
//! `systemctl --user` / launchd analogue for phantombot on Windows.
//!
//! Mirrors the shape of `services/systemd.rs` and `services/launchd.rs` so the
//! per-platform dispatch in `maintenance_heal` can call any backend with the
//! same surface area. A [`SchtasksRunner`] indirection keeps this testable:
//! tests inject a fake runner instead of actually invoking `schtasks.exe`.
//!
//! Design constraints (from issue #201):
//! - NO admin. Registering a task in the CURRENT user's own tree via
//!   `schtasks /Create` needs no elevation.
//! - Two logon modes, chosen at `phantombot install` time and persisted in
//!   `windows-logon-<persona>.json` beside the launcher script:
//!   "interactive" (default): InteractiveToken principal; "password":
//!   LogonType Password — the always-on task gains a BootTrigger and runs
//!   whether or not anyone is logged on.
//! - Grant/identify the principal by SID, never by name.
//!
//! Task layout (all under a \Phantombot\ folder, persona-suffixed):
//!
//!   \Phantombot\phantombot-<persona>   — always-on `phantombot run` (keep-alive)
//!   \Phantombot\heartbeat-<persona>    — `phantombot heartbeat` (every 30 min)
//!   \Phantombot\tick-<persona>         — `phantombot tick` (every 60 s)
//!   \Phantombot\login-<persona>        — interactive login-fallback (password mode)

use crate::file_permissions::{current_user_name, current_user_sid};
use crate::log;
use crate::paths;
use regex::Regex;
use serde_json::Value;
use std::path::{Path, PathBuf};

pub const TASK_FOLDER: &str = "\\Phantombot";

/// Boot-machinery schema version (see taskScheduler.ts for the history).
pub const BOOT_SCHEMA_VERSION: u64 = 1;

/// Legacy task names (pre persona-scoping).
pub const LEGACY_TASK_NAMES: [&str; 4] = [
    "\\Phantombot\\phantombot",
    "\\Phantombot\\heartbeat",
    "\\Phantombot\\nightly",
    "\\Phantombot\\tick",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskNames {
    pub main: String,
    pub heartbeat: String,
    /// RETIRED — still resolved so install/heal/uninstall delete what an older
    /// install left behind.
    pub nightly: String,
    pub tick: String,
    pub login: String,
    /// `all` omits `login` (password mode only) and `nightly` (retired).
    pub all: Vec<String>,
}

pub fn task_names(persona: &str) -> TaskNames {
    let main = format!("{TASK_FOLDER}\\phantombot-{persona}");
    let heartbeat = format!("{TASK_FOLDER}\\heartbeat-{persona}");
    let nightly = format!("{TASK_FOLDER}\\nightly-{persona}");
    let tick = format!("{TASK_FOLDER}\\tick-{persona}");
    let login = format!("{TASK_FOLDER}\\login-{persona}");
    let all = vec![main.clone(), heartbeat.clone(), tick.clone()];
    TaskNames {
        main,
        heartbeat,
        nightly,
        tick,
        login,
        all,
    }
}

/// Resolve the persona this process belongs to: an explicit
/// `PHANTOMBOT_PERSONA` wins, otherwise the configured default persona.
pub fn current_persona_name() -> Result<String, String> {
    if let Ok(v) = std::env::var("PHANTOMBOT_PERSONA") {
        let t = v.trim();
        if !t.is_empty() {
            return Ok(t.to_string());
        }
    }
    crate::config::load(None)
        .map(|c| c.default_persona)
        .map_err(|e| e.to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskLogonMode {
    Interactive,
    Password,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskLogon {
    pub mode: TaskLogonMode,
    /// `COMPUTER\user` (or `DOMAIN\user`) — the /RU account.
    pub username: Option<String>,
}

impl Default for TaskLogon {
    fn default() -> Self {
        TaskLogon {
            mode: TaskLogonMode::Interactive,
            username: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskLogonWithPassword {
    pub logon: TaskLogon,
    pub password: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskLogonRecord {
    pub logon: TaskLogon,
    pub schema_version: u64,
}

fn base_dir() -> PathBuf {
    paths::xdg_data_home().join("phantombot")
}

fn logon_marker_path_in(base: &Path, persona: &str) -> PathBuf {
    base.join(format!("windows-logon-{persona}.json"))
}

fn legacy_logon_marker_path_in(base: &Path) -> PathBuf {
    base.join("windows-logon.json")
}

fn logon_marker_json(logon: &TaskLogon, schema_version: u64) -> String {
    let username = match &logon.username {
        Some(u) => {
            let escaped = serde_json::to_string(u).unwrap_or_else(|_| "\"\"".to_string());
            format!("  \"username\": {escaped},\n")
        }
        None => String::new(),
    };
    let mode = match logon.mode {
        TaskLogonMode::Interactive => "interactive",
        TaskLogonMode::Password => "password",
    };
    format!("{{\n  \"mode\": \"{mode}\",\n{username}  \"schemaVersion\": {schema_version}\n}}")
}

pub fn write_task_logon(
    persona: &str,
    logon: &TaskLogon,
    schema_version: u64,
) -> std::io::Result<()> {
    write_task_logon_in(&base_dir(), persona, logon, schema_version)
}

pub fn write_task_logon_in(
    base: &Path,
    persona: &str,
    logon: &TaskLogon,
    schema_version: u64,
) -> std::io::Result<()> {
    std::fs::create_dir_all(base)?;
    std::fs::write(
        logon_marker_path_in(base, persona),
        logon_marker_json(logon, schema_version),
    )
}

pub fn read_task_logon_record_in(base: &Path, persona: &str) -> TaskLogonRecord {
    for path in [
        logon_marker_path_in(base, persona),
        legacy_logon_marker_path_in(base),
    ] {
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let schema_version = parsed
            .get("schemaVersion")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if parsed.get("mode").and_then(Value::as_str) == Some("password") {
            if let Some(username) = parsed.get("username").and_then(Value::as_str) {
                return TaskLogonRecord {
                    logon: TaskLogon {
                        mode: TaskLogonMode::Password,
                        username: Some(username.to_string()),
                    },
                    schema_version,
                };
            }
        }
        if parsed.get("mode").and_then(Value::as_str) == Some("interactive") {
            return TaskLogonRecord {
                logon: TaskLogon {
                    mode: TaskLogonMode::Interactive,
                    username: None,
                },
                schema_version,
            };
        }
    }
    TaskLogonRecord {
        logon: TaskLogon::default(),
        schema_version: 0,
    }
}

pub fn read_task_logon_record(persona: &str) -> TaskLogonRecord {
    read_task_logon_record_in(&base_dir(), persona)
}

pub fn read_task_logon(persona: &str) -> TaskLogon {
    read_task_logon_record(persona).logon
}

pub fn boot_schema_needs_migration(installed_version: u64) -> bool {
    installed_version != BOOT_SCHEMA_VERSION
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskLabel {
    Phantombot,
    Heartbeat,
    Tick,
    Login,
}

impl TaskLabel {
    fn as_str(self) -> &'static str {
        match self {
            TaskLabel::Phantombot => "phantombot",
            TaskLabel::Heartbeat => "heartbeat",
            TaskLabel::Tick => "tick",
            TaskLabel::Login => "login",
        }
    }
}

pub fn task_logs_dir() -> PathBuf {
    base_dir().join("logs")
}

pub fn task_log_paths(label: TaskLabel) -> (String, String) {
    task_log_paths_in(&task_logs_dir(), label)
}

pub fn task_log_paths_in(logs_dir: &Path, label: TaskLabel) -> (String, String) {
    let base = logs_dir.join(label.as_str()).display().to_string();
    (format!("{base}.out.log"), format!("{base}.err.log"))
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

pub fn launcher_vbs_path(persona: &str) -> PathBuf {
    base_dir().join(format!("phantombot-launch-{persona}.vbs"))
}

pub fn legacy_launcher_vbs_path() -> PathBuf {
    base_dir().join("phantombot-launch.vbs")
}

/// The hidden-launcher script (ASCII-only, CRLF).
pub const LAUNCHER_VBS: &str =
    "' phantombot hidden launcher - generated by taskScheduler.ts. Do not edit.\r\n\
' Runs a phantombot subcommand with stdout/stderr redirected to log files,\r\n\
' with no visible console window (avoids the cmd.exe pop-up on every tick).\r\n\
' Args: 0=exe path  1=subcommand line  2=stdout log  3=stderr log\r\n\
Option Explicit\r\n\
Dim sh, a, q, cmd\r\n\
Set sh = CreateObject(\"WScript.Shell\")\r\n\
Set a = WScript.Arguments\r\n\
q = Chr(34)\r\n\
cmd = \"cmd /c \" & q & q & a(0) & q & \" \" & a(1) & _\r\n\
      \" 1>>\" & q & a(2) & q & \" 2>>\" & q & a(3) & q & q\r\n\
sh.Run cmd, 0, True\r\n";

fn write_launcher_vbs_in(base: &Path, persona: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(base)?;
    std::fs::write(
        base.join(format!("phantombot-launch-{persona}.vbs")),
        LAUNCHER_VBS,
    )
}

/// Build the `wscript.exe` argument string for a task's `<Exec>`.
pub fn build_launcher_arguments(
    bin_path: &str,
    args: &[&str],
    out_log: &str,
    err_log: &str,
    launcher_path: &str,
) -> String {
    let q = |s: &str| format!("\"{s}\"");
    [
        "//B".to_string(),
        q(launcher_path),
        q(bin_path),
        q(&args.join(" ")),
        q(out_log),
        q(err_log),
    ]
    .join(" ")
}

struct TaskXmlOptions<'a> {
    uri: &'a str,
    description: &'a str,
    sid: &'a str,
    persona: &'a str,
    label: TaskLabel,
    bin_path: &'a str,
    args: &'a [&'a str],
    triggers_xml: &'a str,
    execution_time_limit: &'a str,
    restart_on_failure: bool,
    logon: &'a TaskLogon,
}

fn generate_task_xml_in(base: &Path, home: &Path, opts: &TaskXmlOptions<'_>) -> String {
    let (out_log, err_log) = task_log_paths_in(&base.join("logs"), opts.label);
    let launcher = base.join(format!("phantombot-launch-{}.vbs", opts.persona));
    let exec_args = build_launcher_arguments(
        opts.bin_path,
        opts.args,
        &out_log,
        &err_log,
        &launcher.display().to_string(),
    );
    let working_dir = home.display().to_string();

    let restart = if opts.restart_on_failure {
        "    <RestartOnFailure>\n      <Interval>PT1M</Interval>\n      <Count>3</Count>\n    </RestartOnFailure>\n"
    } else {
        ""
    };

    let principal = match opts.logon.mode {
        TaskLogonMode::Password => {
            let user = opts
                .logon
                .username
                .as_deref()
                .unwrap_or(opts.sid);
            format!(
                "    <Principal id=\"Author\">\n      <UserId>{}</UserId>\n      <LogonType>Password</LogonType>\n      <RunLevel>LeastPrivilege</RunLevel>\n    </Principal>\n",
                xml_escape(user)
            )
        }
        TaskLogonMode::Interactive => format!(
            "    <Principal id=\"Author\">\n      <UserId>{}</UserId>\n      <LogonType>InteractiveToken</LogonType>\n      <RunLevel>LeastPrivilege</RunLevel>\n    </Principal>\n",
            xml_escape(opts.sid)
        ),
    };

    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\n\
<Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\n\
  <RegistrationInfo>\n\
    <Description>{desc}</Description>\n\
    <URI>{uri}</URI>\n\
  </RegistrationInfo>\n\
  <Triggers>\n\
{triggers}\
  </Triggers>\n\
  <Principals>\n\
{principal}\
  </Principals>\n\
  <Settings>\n\
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>\n\
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>\n\
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>\n\
    <AllowHardTerminate>true</AllowHardTerminate>\n\
    <StartWhenAvailable>true</StartWhenAvailable>\n\
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>\n\
    <IdleSettings>\n\
      <StopOnIdleEnd>false</StopOnIdleEnd>\n\
      <RestartOnIdle>false</RestartOnIdle>\n\
    </IdleSettings>\n\
    <AllowStartOnDemand>true</AllowStartOnDemand>\n\
    <Enabled>true</Enabled>\n\
    <Hidden>false</Hidden>\n\
    <RunOnlyIfIdle>false</RunOnlyIfIdle>\n\
    <WakeToRun>false</WakeToRun>\n\
    <ExecutionTimeLimit>{limit}</ExecutionTimeLimit>\n\
    <Priority>7</Priority>\n\
{restart}\
  </Settings>\n\
  <Actions Context=\"Author\">\n\
    <Exec>\n\
      <Command>wscript.exe</Command>\n\
      <Arguments>{exec_args}</Arguments>\n\
      <WorkingDirectory>{working_dir}</WorkingDirectory>\n\
    </Exec>\n\
  </Actions>\n\
</Task>\n",
        desc = xml_escape(opts.description),
        uri = xml_escape(opts.uri),
        triggers = opts.triggers_xml,
        principal = principal,
        limit = opts.execution_time_limit,
        restart = restart,
        exec_args = xml_escape(&exec_args),
        working_dir = xml_escape(&working_dir),
    )
}

const START_BOUNDARY: &str = "2020-01-01T00:00:00";

fn repeating_time_trigger(interval: &str) -> String {
    format!(
        "    <TimeTrigger>\n      <Enabled>true</Enabled>\n      <StartBoundary>{START_BOUNDARY}</StartBoundary>\n      <Repetition>\n        <Interval>{interval}</Interval>\n        <StopAtDurationEnd>false</StopAtDurationEnd>\n      </Repetition>\n    </TimeTrigger>\n"
    )
}

fn boot_trigger() -> String {
    "    <BootTrigger>\n      <Enabled>true</Enabled>\n    </BootTrigger>\n".to_string()
}

fn logon_trigger(sid: &str) -> String {
    format!(
        "    <LogonTrigger>\n      <Enabled>true</Enabled>\n      <UserId>{}</UserId>\n    </LogonTrigger>\n",
        xml_escape(sid)
    )
}

pub fn generate_phantombot_task_xml(
    sid: &str,
    bin_path: &str,
    persona: &str,
    logon: &TaskLogon,
) -> String {
    generate_phantombot_task_xml_in(&base_dir(), &paths::home(), sid, bin_path, persona, logon)
}

pub fn generate_phantombot_task_xml_in(
    base: &Path,
    home: &Path,
    sid: &str,
    bin_path: &str,
    persona: &str,
    logon: &TaskLogon,
) -> String {
    let mut triggers = String::new();
    if logon.mode == TaskLogonMode::Password {
        triggers.push_str(&boot_trigger());
    }
    triggers.push_str(&logon_trigger(sid));
    triggers.push_str(&repeating_time_trigger("PT1M"));
    let uri = task_names(persona).main;
    generate_task_xml_in(
        base,
        home,
        &TaskXmlOptions {
            uri: &uri,
            description: &format!("phantombot always-on agent (phantombot run) [{persona}]"),
            sid,
            persona,
            label: TaskLabel::Phantombot,
            bin_path,
            args: &["run", "--if-not-running"],
            triggers_xml: &triggers,
            execution_time_limit: "PT0S",
            restart_on_failure: true,
            logon,
        },
    )
}

pub fn generate_login_fallback_task_xml(sid: &str, bin_path: &str, persona: &str) -> String {
    generate_login_fallback_task_xml_in(&base_dir(), &paths::home(), sid, bin_path, persona)
}

pub fn generate_login_fallback_task_xml_in(
    base: &Path,
    home: &Path,
    sid: &str,
    bin_path: &str,
    persona: &str,
) -> String {
    let triggers = format!("{}{}", logon_trigger(sid), repeating_time_trigger("PT1M"));
    let uri = task_names(persona).login;
    generate_task_xml_in(
        base,
        home,
        &TaskXmlOptions {
            uri: &uri,
            description: &format!(
                "phantombot login-fallback daemon (interactive; recovers from a stale stored password) [{persona}]"
            ),
            sid,
            persona,
            label: TaskLabel::Login,
            bin_path,
            args: &["run", "--if-not-running"],
            triggers_xml: &triggers,
            execution_time_limit: "PT0S",
            restart_on_failure: true,
            logon: &TaskLogon::default(),
        },
    )
}

pub fn generate_heartbeat_task_xml(
    sid: &str,
    bin_path: &str,
    persona: &str,
    logon: &TaskLogon,
) -> String {
    generate_heartbeat_task_xml_in(&base_dir(), &paths::home(), sid, bin_path, persona, logon)
}

pub fn generate_heartbeat_task_xml_in(
    base: &Path,
    home: &Path,
    sid: &str,
    bin_path: &str,
    persona: &str,
    logon: &TaskLogon,
) -> String {
    let uri = task_names(persona).heartbeat;
    generate_task_xml_in(
        base,
        home,
        &TaskXmlOptions {
            uri: &uri,
            description: &format!("phantombot heartbeat (every 30 minutes) [{persona}]"),
            sid,
            persona,
            label: TaskLabel::Heartbeat,
            bin_path,
            args: &["heartbeat", "--persona", persona],
            triggers_xml: &repeating_time_trigger("PT30M"),
            execution_time_limit: "PT1H",
            restart_on_failure: false,
            logon,
        },
    )
}

pub fn generate_tick_task_xml(
    sid: &str,
    bin_path: &str,
    persona: &str,
    logon: &TaskLogon,
) -> String {
    generate_tick_task_xml_in(&base_dir(), &paths::home(), sid, bin_path, persona, logon)
}

pub fn generate_tick_task_xml_in(
    base: &Path,
    home: &Path,
    sid: &str,
    bin_path: &str,
    persona: &str,
    logon: &TaskLogon,
) -> String {
    let uri = task_names(persona).tick;
    generate_task_xml_in(
        base,
        home,
        &TaskXmlOptions {
            uri: &uri,
            description: &format!("phantombot tick (every 60 seconds) [{persona}]"),
            sid,
            persona,
            label: TaskLabel::Tick,
            bin_path,
            args: &["tick"],
            triggers_xml: &repeating_time_trigger("PT1M"),
            execution_time_limit: "PT1H",
            restart_on_failure: false,
            logon,
        },
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchtasksResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl SchtasksResult {
    pub fn ok(stdout: &str) -> Self {
        SchtasksResult {
            exit_code: 0,
            stdout: stdout.to_string(),
            stderr: String::new(),
        }
    }
    pub fn fail(exit_code: i32, stderr: &str) -> Self {
        SchtasksResult {
            exit_code,
            stdout: String::new(),
            stderr: stderr.to_string(),
        }
    }
}

pub trait SchtasksRunner {
    fn run(&mut self, args: &[&str]) -> SchtasksResult;
}

/// Real `schtasks.exe`, inheriting the process environment.
pub struct ProcessSchtasksRunner;

impl SchtasksRunner for ProcessSchtasksRunner {
    fn run(&mut self, args: &[&str]) -> SchtasksResult {
        match std::process::Command::new("schtasks").args(args).output() {
            Ok(out) => SchtasksResult {
                exit_code: out.status.code().unwrap_or(-1),
                stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            },
            Err(e) => SchtasksResult {
                exit_code: -1,
                stdout: String::new(),
                stderr: e.to_string(),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningProcess {
    pub pid: u32,
    pub command_line: String,
    pub name: Option<String>,
    pub parent_pid: Option<u32>,
    pub created_ms: Option<i64>,
}

/// Process enumeration + termination seam. `list_all` returns `Err` (not an
/// empty vec) when the query fails, so an enumeration blip can never read as
/// "every victim has exited".
pub trait ProcessManager {
    fn list_all(&mut self) -> Result<Vec<RunningProcess>, String>;
    fn kill(&mut self, pid: u32);
}

/// Hide the console window a child spawn would otherwise flash on Windows
/// (`windowsHide: true` in TS).
fn hide_console(cmd: &mut std::process::Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

/// The `Get-CimInstance Win32_Process` query. CIM gives the full CommandLine
/// (`tasklist` does not), which separates the daemon (`... run`) from the CLI
/// invoker (`... restart`), plus ParentProcessId/CreationDate for tree-walking.
/// CreationDate is projected to a round-trip ISO string so the shape does not
/// vary by PowerShell version.
pub const CIM_PROCESS_SCRIPT: &str = "Get-CimInstance Win32_Process | Select-Object ProcessId,ParentProcessId,Name,CommandLine,@{N='Created';E={$_.CreationDate.ToUniversalTime().ToString('o')}} | ConvertTo-Json -Compress";

/// Spawn seam for [`WindowsProcessManager`] so tests can feed CIM JSON.
pub trait ProcessCommandRunner {
    /// Run `program` with `args` hidden; `Ok((exit_code, stdout))`, or `Err`
    /// when the process could not be spawned at all.
    fn run(&mut self, program: &str, args: &[String]) -> Result<(i32, String), String>;
    /// Fire-and-forget hidden spawn (`taskkill`); any failure is swallowed.
    fn spawn_quiet(&mut self, program: &str, args: &[String]);
}

/// Real PowerShell/taskkill spawns, inheriting the process environment.
pub struct SystemProcessCommandRunner;

impl ProcessCommandRunner for SystemProcessCommandRunner {
    fn run(&mut self, program: &str, args: &[String]) -> Result<(i32, String), String> {
        let mut cmd = std::process::Command::new(program);
        cmd.args(args);
        hide_console(&mut cmd);
        let out = cmd.output().map_err(|e| e.to_string())?;
        Ok((
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        ))
    }

    fn spawn_quiet(&mut self, program: &str, args: &[String]) {
        let mut cmd = std::process::Command::new(program);
        cmd.args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        hide_console(&mut cmd);
        // Wait for exit, like `await proc.exited`.
        let _ = cmd.output();
    }
}

/// `Number(v)` for the JSON values the CIM rows carry.
fn js_number(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                Some(0.0)
            } else {
                t.parse::<f64>().ok().filter(|x| x.is_finite())
            }
        }
        Some(Value::Bool(b)) => Some(if *b { 1.0 } else { 0.0 }),
        Some(Value::Null) => Some(0.0),
        _ => None,
    }
}

/// Parse the `ConvertTo-Json -Compress` output of [`CIM_PROCESS_SCRIPT`].
/// Fail-closed: empty output is an error (Win32_Process always contains at
/// least the querying PowerShell), as is malformed JSON.
pub fn parse_cim_processes(stdout: &str) -> Result<Vec<RunningProcess>, String> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Err("powershell produced no output".to_string());
    }
    let parsed: Value =
        serde_json::from_str(trimmed).map_err(|e| format!("malformed JSON: {e}"))?;
    let rows = match parsed {
        Value::Array(rows) => rows,
        other => vec![other],
    };
    let text = |row: &Value, key: &str| -> String {
        match row.get(key) {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) | None => String::new(),
            Some(other) => other.to_string(),
        }
    };
    let mut out = Vec::new();
    for row in rows {
        let pid = js_number(row.get("ProcessId"));
        let Some(pid) = pid.filter(|p| p.is_finite() && *p > 0.0) else {
            continue;
        };
        let parent = js_number(row.get("ParentProcessId")).filter(|p| p.is_finite());
        let created = row
            .get("Created")
            .and_then(Value::as_str)
            .and_then(crate::js::parse_iso);
        out.push(RunningProcess {
            pid: pid as u32,
            command_line: text(&row, "CommandLine"),
            name: Some(text(&row, "Name")),
            parent_pid: parent.map(|p| p as u32),
            created_ms: created.map(|c| c as i64),
        });
    }
    Ok(out)
}

/// Production process manager: `BunProcessManager` ported — CIM enumeration
/// plus best-effort `taskkill /F /PID` (no `/T`: [`daemon_kill_order`] already
/// enumerated the tree minus our own subtree, and `/T` would sweep up the CLI
/// invoker that still has to call `schtasks /Run`).
pub struct WindowsProcessManager<R: ProcessCommandRunner = SystemProcessCommandRunner> {
    runner: R,
}

impl Default for WindowsProcessManager<SystemProcessCommandRunner> {
    fn default() -> Self {
        Self {
            runner: SystemProcessCommandRunner,
        }
    }
}

impl<R: ProcessCommandRunner> WindowsProcessManager<R> {
    pub fn new(runner: R) -> Self {
        Self { runner }
    }
}

impl<R: ProcessCommandRunner> ProcessManager for WindowsProcessManager<R> {
    fn list_all(&mut self) -> Result<Vec<RunningProcess>, String> {
        let args: Vec<String> = [
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            CIM_PROCESS_SCRIPT,
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let (exit_code, stdout) = self
            .runner
            .run("powershell", &args)
            .map_err(|e| format!("could not spawn powershell: {e}"))?;
        if exit_code != 0 {
            return Err(format!("powershell exited {exit_code}"));
        }
        parse_cim_processes(&stdout)
    }

    fn kill(&mut self, pid: u32) {
        let args = vec!["/F".to_string(), "/PID".to_string(), pid.to_string()];
        self.runner.spawn_quiet("taskkill", &args);
    }
}

/// Is this command line the always-on daemon (`phantombot run`)?
pub fn is_daemon_command_line(command_line: &str) -> bool {
    let re = Regex::new(r#"^\s*(?:"[^"]*"|\S+)\s+(.*)$"#).unwrap();
    let first_arg = re
        .captures(command_line)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().trim().to_string())
        .unwrap_or_default();
    let token = first_arg.split_whitespace().next().unwrap_or("");
    token.to_lowercase() == "run"
}

/// Every descendant of `root_pid`, breadth-first, with the creation-time
/// guard against recycled PIDs.
pub fn descendants_of(procs: &[RunningProcess], root_pid: u32) -> Vec<u32> {
    use std::collections::{HashMap, HashSet, VecDeque};
    let mut by_parent: HashMap<u32, Vec<&RunningProcess>> = HashMap::new();
    for p in procs {
        if let Some(pp) = p.parent_pid {
            by_parent.entry(pp).or_default().push(p);
        }
    }
    let created_of: HashMap<u32, Option<i64>> =
        procs.iter().map(|p| (p.pid, p.created_ms)).collect();
    let mut out = Vec::new();
    let mut seen: HashSet<u32> = HashSet::from([root_pid]);
    let mut frontier: VecDeque<u32> = VecDeque::from([root_pid]);
    while let Some(parent) = frontier.pop_front() {
        let parent_created = created_of.get(&parent).copied().flatten();
        if let Some(children) = by_parent.get(&parent) {
            for child in children {
                if seen.contains(&child.pid) {
                    continue;
                }
                if let (Some(pc), Some(cc)) = (parent_created, child.created_ms) {
                    if cc < pc {
                        continue;
                    }
                }
                seen.insert(child.pid);
                out.push(child.pid);
                frontier.push_back(child.pid);
            }
        }
    }
    out
}

fn is_phantombot_image(p: &RunningProcess) -> bool {
    // The same name list the binary-identity gate accepts: the daemon may be
    // running as `phantomyard-ai.exe` (the migrated binary) or through a `.com`
    // launcher, not only the legacy `phantombot.exe`.
    p.name
        .as_deref()
        .map(crate::binary_identity::is_phantombot_exec_name)
        .unwrap_or(false)
}

/// The exact PIDs `stop()`/`restart()` must terminate, root-first, skipping
/// the current process and its descendants.
pub fn daemon_kill_order(procs: &[RunningProcess], self_pid: u32) -> Vec<u32> {
    use std::collections::HashSet;
    let mut protected: HashSet<u32> = HashSet::from([self_pid]);
    for pid in descendants_of(procs, self_pid) {
        protected.insert(pid);
    }
    let mut order: Vec<u32> = Vec::new();
    let mut queued: HashSet<u32> = HashSet::new();
    for p in procs {
        if p.pid == self_pid {
            continue;
        }
        if !is_phantombot_image(p) {
            continue;
        }
        if !is_daemon_command_line(&p.command_line) {
            continue;
        }
        if protected.contains(&p.pid) {
            continue;
        }
        let mut tree = vec![p.pid];
        tree.extend(descendants_of(procs, p.pid));
        for pid in tree {
            if protected.contains(&pid) || queued.contains(&pid) {
                continue;
            }
            queued.insert(pid);
            order.push(pid);
        }
    }
    order
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitDeps {
    pub timeout_ms: u64,
    pub interval_ms: u64,
}

impl Default for WaitDeps {
    fn default() -> Self {
        WaitDeps {
            timeout_ms: 10_000,
            interval_ms: 100,
        }
    }
}

/// Injectable clock/sleep so the wait loop is testable without real delays.
pub trait WaitClock {
    fn now_ms(&mut self) -> u64;
    fn sleep(&mut self, ms: u64);
}

pub struct RealWaitClock;

impl WaitClock for RealWaitClock {
    fn now_ms(&mut self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }
    fn sleep(&mut self, ms: u64) {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitOutcome {
    Gone,
    NotGone {
        reason: WaitFailReason,
        detail: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitFailReason {
    Timeout,
    EnumerationFailed,
}

impl WaitOutcome {
    pub fn gone(&self) -> bool {
        matches!(self, WaitOutcome::Gone)
    }
    fn detail(&self) -> Option<&str> {
        match self {
            WaitOutcome::Gone => None,
            WaitOutcome::NotGone { detail, .. } => Some(detail),
        }
    }
}

/// Block until none of `pids` are running, or the timeout expires. Fails
/// closed when enumeration itself fails.
pub fn wait_for_processes_gone(
    pm: &mut dyn ProcessManager,
    pids: &[u32],
    deps: &WaitDeps,
    clock: &mut dyn WaitClock,
) -> WaitOutcome {
    if pids.is_empty() {
        return WaitOutcome::Gone;
    }
    let target: std::collections::HashSet<u32> = pids.iter().copied().collect();
    let deadline = clock.now_ms().saturating_add(deps.timeout_ms);
    loop {
        let listed = pm.list_all();
        let (alive, enum_error): (Option<Vec<u32>>, Option<String>) = match listed {
            Ok(procs) => {
                let alive = procs
                    .iter()
                    .filter(|p| target.contains(&p.pid))
                    .map(|p| p.pid)
                    .collect();
                (Some(alive), None)
            }
            Err(e) => (None, Some(e)),
        };
        if let Some(alive) = &alive {
            if alive.is_empty() {
                return WaitOutcome::Gone;
            }
        }
        if clock.now_ms() >= deadline {
            if let Some(err) = enum_error {
                log::warn(
                    "taskScheduler: cannot confirm processes exited",
                    &[
                        (
                            "pids",
                            serde_json::Value::from(target.iter().copied().collect::<Vec<_>>()),
                        ),
                        ("error", serde_json::Value::from(err.clone())),
                    ],
                );
                return WaitOutcome::NotGone {
                    reason: WaitFailReason::EnumerationFailed,
                    detail: err,
                };
            }
            let alive = alive.unwrap_or_default();
            log::warn(
                "taskScheduler: processes still alive after kill timeout",
                &[("pids", serde_json::Value::from(alive.clone()))],
            );
            return WaitOutcome::NotGone {
                reason: WaitFailReason::Timeout,
                detail: format!(
                    "still alive after {}ms: {}",
                    deps.timeout_ms,
                    alive
                        .iter()
                        .map(|p| p.to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            };
        }
        clock.sleep(deps.interval_ms);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KillResult {
    pub killed: usize,
    pub confirmed: bool,
    pub detail: Option<String>,
}

/// Kill every stray `phantombot run` daemon and its descendants, skipping the
/// current process and its subtree. Never errors; an enumeration failure is
/// reported as `confirmed: false`.
pub fn kill_daemon_processes(
    pm: &mut dyn ProcessManager,
    self_pid: u32,
    wait_deps: &WaitDeps,
    clock: &mut dyn WaitClock,
) -> KillResult {
    let procs = match pm.list_all() {
        Ok(p) => p,
        Err(e) => {
            log::warn(
                "taskScheduler: cannot enumerate processes; skipping kill",
                &[("error", serde_json::Value::from(e.clone()))],
            );
            return KillResult {
                killed: 0,
                confirmed: false,
                detail: Some(e),
            };
        }
    };
    let victims = daemon_kill_order(&procs, self_pid);
    for pid in &victims {
        pm.kill(*pid);
    }
    let outcome = wait_for_processes_gone(pm, &victims, wait_deps, clock);
    if outcome.gone() {
        KillResult {
            killed: victims.len(),
            confirmed: true,
            detail: None,
        }
    } else {
        KillResult {
            killed: victims.len(),
            confirmed: false,
            detail: outcome.detail().map(str::to_owned),
        }
    }
}

/// Optionally encode `<encoding="UTF-16">` XML as UTF-16LE with a BOM.
fn write_task_xml(path: &Path, xml: &str) -> std::io::Result<()> {
    let mut bytes: Vec<u8> = Vec::with_capacity(2 + xml.len() * 2);
    bytes.push(0xff);
    bytes.push(0xfe);
    for unit in xml.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    std::fs::write(path, bytes)
}

struct TaskSpec {
    name: String,
    label: TaskLabel,
    xml: String,
    logon: TaskLogonWithPassword,
}

fn all_task_specs_in(
    base: &Path,
    home: &Path,
    sid: &str,
    bin_path: &str,
    persona: &str,
    logon: &TaskLogonWithPassword,
) -> Vec<TaskSpec> {
    let mut specs = vec![
        TaskSpec {
            name: task_names(persona).main,
            label: TaskLabel::Phantombot,
            xml: generate_phantombot_task_xml_in(base, home, sid, bin_path, persona, &logon.logon),
            logon: logon.clone(),
        },
        TaskSpec {
            name: task_names(persona).heartbeat,
            label: TaskLabel::Heartbeat,
            xml: generate_heartbeat_task_xml_in(base, home, sid, bin_path, persona, &logon.logon),
            logon: logon.clone(),
        },
        TaskSpec {
            name: task_names(persona).tick,
            label: TaskLabel::Tick,
            xml: generate_tick_task_xml_in(base, home, sid, bin_path, persona, &logon.logon),
            logon: logon.clone(),
        },
    ];
    if logon.logon.mode == TaskLogonMode::Password {
        specs.push(TaskSpec {
            name: task_names(persona).login,
            label: TaskLabel::Login,
            xml: generate_login_fallback_task_xml_in(base, home, sid, bin_path, persona),
            logon: TaskLogonWithPassword {
                logon: TaskLogon::default(),
                password: None,
            },
        });
    }
    specs
}

fn import_task_spec(
    spec: &TaskSpec,
    xml_dir: &Path,
    schtasks: &mut dyn SchtasksRunner,
) -> SchtasksResult {
    let xml_path = xml_dir.join(format!("phantombot-task-{}.xml", spec.label.as_str()));
    let _ = write_task_xml(&xml_path, &spec.xml);
    let xml_path_str = xml_path.display().to_string();
    let mut args: Vec<String> = vec![
        "/Create".into(),
        "/TN".into(),
        spec.name.clone(),
        "/XML".into(),
        xml_path_str,
    ];
    if spec.logon.logon.mode == TaskLogonMode::Password {
        if let (Some(user), Some(pass)) = (&spec.logon.logon.username, &spec.logon.password) {
            args.push("/RU".into());
            args.push(user.clone());
            args.push("/RP".into());
            args.push(pass.clone());
        }
    }
    args.push("/F".into());
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let r = schtasks.run(&refs);
    let _ = std::fs::remove_file(&xml_path);
    r
}

/// The Principal UserId from a task's exported XML.
pub fn task_principal_user_id(xml: &str) -> Option<String> {
    let re =
        Regex::new(r"(?is)<Principals>.*?<Principal\b[^>]*>.*?<UserId>\s*([^<]+?)\s*</UserId>")
            .unwrap();
    re.captures(xml)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum OwnedDeleteOutcome {
    Deleted,
    Absent,
    KeptForeign,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskOwner {
    pub sid: String,
    pub username: Option<String>,
}

fn principal_matches_owner(principal: &str, owner: &TaskOwner) -> bool {
    let p = principal.to_lowercase();
    p == owner.sid.to_lowercase()
        || owner
            .username
            .as_deref()
            .map(|u| p == u.to_lowercase())
            .unwrap_or(false)
}

/// Delete a scheduled task ONLY when its principal provably belongs to this
/// Windows account.
fn delete_task_if_owned(
    schtasks: &mut dyn SchtasksRunner,
    owner: &TaskOwner,
    name: &str,
) -> OwnedDeleteOutcome {
    let q = schtasks.run(&["/Query", "/TN", name, "/XML"]);
    if q.exit_code != 0 {
        return OwnedDeleteOutcome::Absent;
    }
    let Some(principal) = task_principal_user_id(&q.stdout) else {
        return OwnedDeleteOutcome::KeptForeign;
    };
    if !principal_matches_owner(&principal, owner) {
        return OwnedDeleteOutcome::KeptForeign;
    }
    let r = schtasks.run(&["/Delete", "/TN", name, "/F"]);
    if r.exit_code == 0 {
        OwnedDeleteOutcome::Deleted
    } else {
        OwnedDeleteOutcome::Failed
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DeleteLegacyResult {
    pub removed: Vec<String>,
    pub kept_foreign: Vec<String>,
}

pub fn delete_legacy_tasks(
    schtasks: &mut dyn SchtasksRunner,
    keep: &[String],
    owner: &TaskOwner,
) -> DeleteLegacyResult {
    let mut result = DeleteLegacyResult::default();
    for name in LEGACY_TASK_NAMES {
        if keep.iter().any(|k| k == name) {
            continue;
        }
        match delete_task_if_owned(schtasks, owner, name) {
            OwnedDeleteOutcome::Deleted => result.removed.push(name.to_string()),
            OwnedDeleteOutcome::KeptForeign => result.kept_foreign.push(name.to_string()),
            _ => {}
        }
    }
    result
}

pub struct InstallTaskSchedulerOptions<'a> {
    pub bin_path: String,
    pub persona: String,
    pub sid: Option<String>,
    pub account_name: Option<String>,
    pub xml_dir: Option<PathBuf>,
    pub logon: Option<TaskLogonWithPassword>,
    pub schtasks: &'a mut dyn SchtasksRunner,
    pub out: &'a mut dyn FnMut(&str),
    pub err: &'a mut dyn FnMut(&str),
}

pub fn install_phantombot_tasks(opts: InstallTaskSchedulerOptions<'_>) -> bool {
    install_phantombot_tasks_in(&base_dir(), &paths::home(), opts)
}

pub fn install_phantombot_tasks_in(
    base: &Path,
    home: &Path,
    opts: InstallTaskSchedulerOptions<'_>,
) -> bool {
    let sid = opts
        .sid
        .clone()
        .unwrap_or_else(|| current_user_sid().unwrap_or_default());
    let owner = TaskOwner {
        sid: sid.clone(),
        username: Some(
            opts.account_name
                .clone()
                .unwrap_or_else(|| current_user_name().unwrap_or_default()),
        ),
    };
    let xml_dir = opts.xml_dir.clone().unwrap_or_else(std::env::temp_dir);
    let logon = opts.logon.clone().unwrap_or(TaskLogonWithPassword {
        logon: TaskLogon::default(),
        password: None,
    });
    let persona = opts.persona.clone();
    let bin_path = opts.bin_path.clone();

    let prior_schema_version = read_task_logon_record_in(base, &persona).schema_version;
    let _ = write_task_logon_in(base, &persona, &logon.logon, prior_schema_version);

    let r = ensure_tasks_current_in(
        base,
        home,
        EnsureTasksCurrentOptions {
            bin_path: bin_path.clone(),
            persona: Some(persona.clone()),
            sid: Some(sid.clone()),
            xml_dir: Some(xml_dir.clone()),
            force: true,
            logon: Some(logon.clone()),
            schtasks: opts.schtasks,
            patch_action: None,
            account_name: opts.account_name.clone(),
        },
    );

    for name in &r.rewrote {
        (opts.out)(&format!("registered scheduled task: {name}\n"));
    }
    if !r.failed.is_empty() {
        (opts.err)(&format!(
            "could not register scheduled task(s): {}\n",
            r.failed.join(", ")
        ));
        return false;
    }

    let _ = write_task_logon_in(base, &persona, &logon.logon, BOOT_SCHEMA_VERSION);

    let names = task_names(&persona);
    let legacy = delete_legacy_tasks(opts.schtasks, &names.all, &owner);
    for name in &legacy.removed {
        (opts.out)(&format!("removed legacy scheduled task: {name}\n"));
    }
    for name in &legacy.kept_foreign {
        (opts.out)(&format!(
            "left {name} untouched (owned by another Windows account)\n"
        ));
    }

    if logon.logon.mode != TaskLogonMode::Password
        && delete_task_if_owned(opts.schtasks, &owner, &names.login) == OwnedDeleteOutcome::Deleted
    {
        (opts.out)(&format!(
            "removed login-fallback task {} (interactive mode)\n",
            names.login
        ));
    }

    (opts.out)(&if logon.logon.mode == TaskLogonMode::Password {
        format!(
            "registered {} + heartbeat + tick + login-fallback\n",
            names.main
        )
    } else {
        format!("registered {} + heartbeat + tick\n", names.main)
    });

    let started = opts.schtasks.run(&["/Run", "/TN", &names.main]);
    if started.exit_code == 0 {
        (opts.out)(&format!("started {}\n", names.main));
    } else {
        let detail = if started.stderr.trim().is_empty() {
            format!("schtasks /Run exited {}", started.exit_code)
        } else {
            started.stderr.trim().to_string()
        };
        (opts.err)(&format!(
            "warning: could not start {} now ({}); it is registered and will start on its next trigger\n",
            names.main, detail
        ));
    }
    true
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrateReason {
    Migrated,
    NotInstalled,
    Current,
    PasswordUnavailable,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrateBootSchemaResult {
    pub migrated: bool,
    pub reason: MigrateReason,
    pub from: Option<u64>,
    pub to: Option<u64>,
}

pub struct MigrateBootSchemaOptions<'a> {
    pub bin_path: String,
    pub persona: Option<String>,
    pub sid: Option<String>,
    pub xml_dir: Option<PathBuf>,
    pub schtasks: &'a mut dyn SchtasksRunner,
    pub out: &'a mut dyn FnMut(&str),
    pub err: &'a mut dyn FnMut(&str),
    pub read_windows_password: Option<&'a mut dyn FnMut() -> Option<String>>,
}

pub fn migrate_boot_schema_if_needed(
    opts: MigrateBootSchemaOptions<'_>,
) -> MigrateBootSchemaResult {
    migrate_boot_schema_if_needed_in(&base_dir(), &paths::home(), opts)
}

pub fn migrate_boot_schema_if_needed_in(
    base: &Path,
    home: &Path,
    mut opts: MigrateBootSchemaOptions<'_>,
) -> MigrateBootSchemaResult {
    let persona = match opts.persona.clone() {
        Some(p) => p,
        None => match current_persona_name() {
            Ok(p) => p,
            Err(_) => {
                return MigrateBootSchemaResult {
                    migrated: false,
                    reason: MigrateReason::NotInstalled,
                    from: None,
                    to: None,
                }
            }
        },
    };
    let record = read_task_logon_record_in(base, &persona);
    let main = task_names(&persona).main;
    let main_q = opts.schtasks.run(&["/Query", "/TN", &main, "/XML"]);
    if main_q.exit_code != 0 {
        return MigrateBootSchemaResult {
            migrated: false,
            reason: MigrateReason::NotInstalled,
            from: None,
            to: None,
        };
    }
    let from = record.schema_version;
    let to = BOOT_SCHEMA_VERSION;
    if !boot_schema_needs_migration(from) {
        return MigrateBootSchemaResult {
            migrated: false,
            reason: MigrateReason::Current,
            from: Some(from),
            to: Some(to),
        };
    }
    let mut logon = TaskLogonWithPassword {
        logon: record.logon.clone(),
        password: None,
    };
    if logon.logon.mode == TaskLogonMode::Password {
        let pw = opts.read_windows_password.as_mut().and_then(|f| f());
        match pw {
            Some(pw) => logon.password = Some(pw),
            None => {
                log::warn(
                    "taskScheduler: boot-schema migration needs the saved Windows password but none is available — run `phantombot install` to migrate the boot tasks",
                    &[
                        ("persona", serde_json::Value::from(persona.clone())),
                        ("from", serde_json::Value::from(from)),
                        ("to", serde_json::Value::from(to)),
                    ],
                );
                return MigrateBootSchemaResult {
                    migrated: false,
                    reason: MigrateReason::PasswordUnavailable,
                    from: Some(from),
                    to: Some(to),
                };
            }
        }
    }
    let installed = install_phantombot_tasks_in(
        base,
        home,
        InstallTaskSchedulerOptions {
            bin_path: opts.bin_path.clone(),
            persona: persona.clone(),
            sid: opts.sid.clone(),
            account_name: None,
            xml_dir: opts.xml_dir.clone(),
            logon: Some(logon),
            schtasks: opts.schtasks,
            out: opts.out,
            err: opts.err,
        },
    );
    if !installed {
        return MigrateBootSchemaResult {
            migrated: false,
            reason: MigrateReason::Failed,
            from: Some(from),
            to: Some(to),
        };
    }
    log::info(
        "taskScheduler: migrated boot schema",
        &[
            ("persona", serde_json::Value::from(persona)),
            ("from", serde_json::Value::from(from)),
            ("to", serde_json::Value::from(to)),
        ],
    );
    MigrateBootSchemaResult {
        migrated: true,
        reason: MigrateReason::Migrated,
        from: Some(from),
        to: Some(to),
    }
}

pub struct UninstallTaskSchedulerOptions<'a> {
    pub persona: Option<String>,
    pub sid: Option<String>,
    pub account_name: Option<String>,
    pub schtasks: &'a mut dyn SchtasksRunner,
    pub out: &'a mut dyn FnMut(&str),
    pub err: &'a mut dyn FnMut(&str),
}

pub fn uninstall_phantombot_tasks(opts: UninstallTaskSchedulerOptions<'_>) -> bool {
    uninstall_phantombot_tasks_in(&base_dir(), opts)
}

pub fn uninstall_phantombot_tasks_in(base: &Path, opts: UninstallTaskSchedulerOptions<'_>) -> bool {
    let persona = match opts.persona.clone() {
        Some(p) => p,
        None => match current_persona_name() {
            Ok(p) => p,
            Err(_) => return false,
        },
    };
    let owner = TaskOwner {
        sid: opts
            .sid
            .clone()
            .unwrap_or_else(|| current_user_sid().unwrap_or_default()),
        username: Some(
            opts.account_name
                .clone()
                .unwrap_or_else(|| current_user_name().unwrap_or_default()),
        ),
    };
    let names = task_names(&persona);
    let ordered = [
        names.login.clone(),
        names.tick.clone(),
        names.nightly.clone(),
        names.heartbeat.clone(),
        names.main.clone(),
    ];
    let mut legacy_outcomes: Vec<OwnedDeleteOutcome> = Vec::new();
    for name in ordered
        .iter()
        .map(String::as_str)
        .chain(LEGACY_TASK_NAMES.iter().copied())
    {
        let outcome = delete_task_if_owned(opts.schtasks, &owner, name);
        let is_legacy = LEGACY_TASK_NAMES.contains(&name);
        if is_legacy {
            legacy_outcomes.push(outcome.clone());
        }
        match outcome {
            OwnedDeleteOutcome::Deleted => {
                (opts.out)(&format!("removed scheduled task: {name}\n"));
            }
            OwnedDeleteOutcome::KeptForeign => {
                (opts.out)(&format!(
                    "left {name} untouched (owned by another Windows account)\n"
                ));
            }
            OwnedDeleteOutcome::Failed => {
                (opts.out)(&format!("schtasks /Delete {name} failed (continuing)\n"));
            }
            OwnedDeleteOutcome::Absent => {}
        }
    }
    let _ = std::fs::remove_file(base.join(format!("phantombot-launch-{persona}.vbs")));
    if legacy_outcomes
        .iter()
        .all(|o| matches!(o, OwnedDeleteOutcome::Absent | OwnedDeleteOutcome::Deleted))
    {
        let _ = std::fs::remove_file(base.join("phantombot-launch.vbs"));
    }
    let _ = std::fs::remove_file(logon_marker_path_in(base, &persona));
    true
}

fn xml_references_bin(xml: &str, bin_path: &str) -> bool {
    xml.to_lowercase().contains(&bin_path.to_lowercase())
}

/// Patch a registered task's action arguments in place via PowerShell
/// (`Set-ScheduledTask`), preserving the stored credential.
pub struct PatchActionOutcome {
    pub ok: bool,
    pub stderr: Option<String>,
}

pub trait PatchAction {
    fn patch(&mut self, task_name: &str, new_arguments: &str) -> PatchActionOutcome;
}

fn powershell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// The default patcher: shell out to PowerShell `Set-ScheduledTask`.
pub struct ProcessPatchAction;

impl PatchAction for ProcessPatchAction {
    fn patch(&mut self, task_name: &str, new_arguments: &str) -> PatchActionOutcome {
        let leaf = task_name.rsplit('\\').next().unwrap_or(task_name);
        let folder = &task_name[..task_name.len() - leaf.len()];
        let folder = if folder.is_empty() { "\\" } else { folder };
        let script = format!(
            "$t = Get-ScheduledTask -TaskName {} -TaskPath {}; $t.Actions[0].Arguments = {}; Set-ScheduledTask -InputObject $t | Out-Null",
            powershell_single_quote(leaf),
            powershell_single_quote(folder),
            powershell_single_quote(new_arguments)
        );
        let mut cmd = std::process::Command::new("powershell");
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
        hide_console(&mut cmd);
        let out = cmd.output();
        match out {
            Ok(o) => {
                let stderr = String::from_utf8_lossy(&o.stderr).trim().to_string();
                if o.status.success() {
                    PatchActionOutcome {
                        ok: true,
                        stderr: None,
                    }
                } else {
                    let code = o.status.code().unwrap_or(-1);
                    PatchActionOutcome {
                        ok: false,
                        stderr: Some(if stderr.is_empty() {
                            format!("powershell exited {code}")
                        } else {
                            stderr
                        }),
                    }
                }
            }
            Err(e) => PatchActionOutcome {
                ok: false,
                stderr: Some(e.to_string()),
            },
        }
    }
}

pub struct EnsureTasksCurrentOptions<'a> {
    pub bin_path: String,
    pub persona: Option<String>,
    pub sid: Option<String>,
    pub xml_dir: Option<PathBuf>,
    pub force: bool,
    pub logon: Option<TaskLogonWithPassword>,
    pub schtasks: &'a mut dyn SchtasksRunner,
    pub patch_action: Option<&'a mut dyn PatchAction>,
    pub account_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EnsureTasksCurrentResult {
    pub rewrote: Vec<String>,
    pub failed: Vec<String>,
}

fn spec_args_for_label(label: TaskLabel) -> Vec<&'static str> {
    match label {
        TaskLabel::Phantombot | TaskLabel::Login => vec!["run", "--if-not-running"],
        TaskLabel::Heartbeat => vec!["heartbeat"],
        TaskLabel::Tick => vec!["tick"],
    }
}

/// Personas whose scheduled tasks are registered on this host: the scoped
/// logon marker (`windows-logon-<persona>.json`) or the launcher script
/// (`phantombot-launch-<persona>.vbs`) in `base`. Sorted, deduplicated.
pub fn personas_with_tasks_in(base: &Path) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let Ok(entries) = std::fs::read_dir(base) else {
        return out;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        for (prefix, suffix) in [("windows-logon-", ".json"), ("phantombot-launch-", ".vbs")] {
            let persona = name
                .strip_prefix(prefix)
                .and_then(|rest| rest.strip_suffix(suffix))
                .filter(|p| !p.is_empty());
            if let Some(persona) = persona {
                out.push(persona.to_string());
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Point every persona's scheduled tasks at `new_bin` (item 15 point 4: the
/// first run installs `phantomyard-ai` and retires the old program the tasks
/// were registered with). Interactive tasks are re-imported; password-mode
/// tasks are patched through `patch_action` (the default PowerShell patch
/// when `None`), because their saved credentials are not available here.
/// Returns the task names that could not be updated — the old path stays a
/// hard link to the installed binary, so those tasks keep working.
#[allow(clippy::too_many_arguments)]
pub fn move_tasks_to_bin_in(
    base: &Path,
    home: &Path,
    personas: &[String],
    new_bin: &str,
    sid: Option<&str>,
    xml_dir: Option<PathBuf>,
    patch_action: Option<&mut dyn PatchAction>,
    schtasks: &mut dyn SchtasksRunner,
) -> Vec<String> {
    let mut default_patch = ProcessPatchAction;
    let patch_action: &mut dyn PatchAction = match patch_action {
        Some(p) => p,
        None => &mut default_patch,
    };
    let mut failed = Vec::new();
    for persona in personas {
        if !any_task_registered(persona, schtasks) {
            continue;
        }
        failed.extend(move_persona_tasks(
            base,
            home,
            persona,
            new_bin,
            sid,
            xml_dir.clone(),
            patch_action,
            schtasks,
        ));
    }
    failed
}

/// Whether any of the persona's four tasks exists. The move only repoints an
/// installed service: `ensure_tasks_current_in` also creates missing tasks, so
/// without this check a host that never ran `phantombot install` would get one.
fn any_task_registered(persona: &str, schtasks: &mut dyn SchtasksRunner) -> bool {
    let names = task_names(persona);
    [names.main, names.login, names.heartbeat, names.tick]
        .iter()
        .any(|n| schtasks.run(&["/Query", "/TN", n, "/XML"]).exit_code == 0)
}

/// One persona's share of [`move_tasks_to_bin_in`]; a separate function so the
/// `&mut dyn PatchAction` is reborrowed for each persona's options.
#[allow(clippy::too_many_arguments)]
fn move_persona_tasks(
    base: &Path,
    home: &Path,
    persona: &str,
    new_bin: &str,
    sid: Option<&str>,
    xml_dir: Option<PathBuf>,
    patch_action: &mut dyn PatchAction,
    schtasks: &mut dyn SchtasksRunner,
) -> Vec<String> {
    let r = ensure_tasks_current_in(
        base,
        home,
        EnsureTasksCurrentOptions {
            bin_path: new_bin.to_string(),
            persona: Some(persona.to_string()),
            sid: sid.map(str::to_string),
            xml_dir,
            force: false,
            logon: None,
            schtasks,
            patch_action: Some(patch_action),
            account_name: None,
        },
    );
    r.failed
}

pub fn ensure_tasks_current(opts: EnsureTasksCurrentOptions<'_>) -> EnsureTasksCurrentResult {
    ensure_tasks_current_in(&base_dir(), &paths::home(), opts)
}

pub fn ensure_tasks_current_in(
    base: &Path,
    home: &Path,
    mut opts: EnsureTasksCurrentOptions<'_>,
) -> EnsureTasksCurrentResult {
    let sid = opts
        .sid
        .clone()
        .unwrap_or_else(|| current_user_sid().unwrap_or_default());
    let xml_dir = opts.xml_dir.clone().unwrap_or_else(std::env::temp_dir);
    let persona = match opts.persona.clone() {
        Some(p) => p,
        None => match current_persona_name() {
            Ok(p) => p,
            Err(_) => return EnsureTasksCurrentResult::default(),
        },
    };
    let logon = opts.logon.clone().unwrap_or_else(|| {
        if opts.force {
            TaskLogonWithPassword {
                logon: TaskLogon::default(),
                password: None,
            }
        } else {
            TaskLogonWithPassword {
                logon: read_task_logon_record_in(base, &persona).logon,
                password: None,
            }
        }
    });
    let mut rewrote = Vec::new();
    let mut failed = Vec::new();
    let mut ensured_dirs = false;

    let launcher_present = base
        .join(format!("phantombot-launch-{persona}.vbs"))
        .exists();

    let mut default_patch = ProcessPatchAction;
    let specs = all_task_specs_in(base, home, &sid, &opts.bin_path, &persona, &logon);

    for spec in &specs {
        let q = opts.schtasks.run(&["/Query", "/TN", &spec.name, "/XML"]);
        let registered = q.exit_code == 0;
        let current =
            registered && xml_references_bin(&q.stdout, &opts.bin_path) && launcher_present;
        if current && !opts.force {
            continue;
        }
        if spec.logon.logon.mode == TaskLogonMode::Password && spec.logon.password.is_none() {
            if !registered {
                failed.push(spec.name.clone());
                log::warn(
                    "taskScheduler: password-mode task missing; re-run `phantombot install` to restore it",
                    &[("task", serde_json::Value::from(spec.name.clone()))],
                );
                continue;
            }
            if opts.force {
                failed.push(spec.name.clone());
                continue;
            }
            if !launcher_present {
                let _ = std::fs::create_dir_all(base.join("logs"));
                let _ = write_launcher_vbs_in(base, &persona);
            }
            let (out_log, err_log) = task_log_paths_in(&base.join("logs"), spec.label);
            let launcher = base.join(format!("phantombot-launch-{persona}.vbs"));
            let args = spec_args_for_label(spec.label);
            let new_args = build_launcher_arguments(
                &opts.bin_path,
                &args,
                &out_log,
                &err_log,
                &launcher.display().to_string(),
            );
            let patcher: &mut dyn PatchAction = match opts.patch_action.as_mut() {
                Some(p) => *p,
                None => &mut default_patch,
            };
            let pr = patcher.patch(&spec.name, &new_args);
            if pr.ok {
                rewrote.push(spec.name.clone());
            } else {
                failed.push(spec.name.clone());
                log::warn(
                    "taskScheduler: could not patch password-mode task",
                    &[
                        ("task", serde_json::Value::from(spec.name.clone())),
                        (
                            "error",
                            serde_json::Value::from(pr.stderr.unwrap_or_default()),
                        ),
                    ],
                );
            }
            continue;
        }
        if !ensured_dirs {
            let _ = std::fs::create_dir_all(base.join("logs"));
            let _ = std::fs::create_dir_all(&xml_dir);
            let _ = write_launcher_vbs_in(base, &persona);
            ensured_dirs = true;
        }
        let r = import_task_spec(spec, &xml_dir, opts.schtasks);
        if r.exit_code == 0 {
            rewrote.push(spec.name.clone());
        } else {
            failed.push(spec.name.clone());
            let detail = if !r.stderr.trim().is_empty() {
                r.stderr.trim().to_string()
            } else {
                r.stdout.trim().to_string()
            };
            log::warn(
                "taskScheduler: could not register task",
                &[
                    ("task", serde_json::Value::from(spec.name.clone())),
                    ("exitCode", serde_json::Value::from(r.exit_code)),
                    ("stderr", serde_json::Value::from(detail)),
                ],
            );
        }
    }

    let retired = task_names(&persona).nightly;
    let owner = TaskOwner {
        sid,
        username: Some(
            opts.account_name
                .clone()
                .unwrap_or_else(|| current_user_name().unwrap_or_default()),
        ),
    };
    if delete_task_if_owned(opts.schtasks, &owner, &retired) == OwnedDeleteOutcome::Deleted {
        log::info(
            "taskScheduler: removed retired nightly task",
            &[("task", serde_json::Value::from(retired))],
        );
    }

    EnsureTasksCurrentResult { rewrote, failed }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceControlResult {
    pub ok: bool,
    pub stderr: Option<String>,
}

pub struct EnsureUnitResult {
    pub rerendered: bool,
    pub backup_path: Option<PathBuf>,
}

/// The Windows analogue of the launchd/systemd service control surfaces.
pub trait TaskSchedulerServiceControl {
    fn is_active(&mut self) -> bool;
    fn start(&mut self) -> ServiceControlResult;
    fn stop(&mut self) -> ServiceControlResult;
    fn restart(&mut self) -> ServiceControlResult;
    fn rerender_unit_if_stale(&mut self) -> EnsureUnitResult;
}

/// Default Task Scheduler control backed by real `schtasks`.
pub struct DefaultTaskSchedulerServiceControl {
    pub runner: Box<dyn SchtasksRunner>,
    pub process_manager: Box<dyn ProcessManager>,
    pub self_pid: u32,
    pub wait_deps: WaitDeps,
    pub persona: Option<String>,
    /// True when `runner` is the real `schtasks.exe` (not a fake/test).
    pub real_runner: bool,
}

impl DefaultTaskSchedulerServiceControl {
    /// `defaultTaskSchedulerServiceControl()`: the real `schtasks` runner, the
    /// Windows process manager, this process's pid, the default wait deps and
    /// the current persona (resolved per call).
    pub fn production() -> Self {
        DefaultTaskSchedulerServiceControl {
            runner: Box::new(ProcessSchtasksRunner),
            process_manager: Box::new(WindowsProcessManager::default()),
            self_pid: std::process::id(),
            wait_deps: WaitDeps::default(),
            persona: None,
            real_runner: true,
        }
    }

    fn main_task(&mut self) -> Result<String, String> {
        // Lazy fallback: `unwrap_or` would evaluate current_persona_name()
        // eagerly and fail the whole call when the config cannot be loaded,
        // even though an explicit persona was supplied (the TS `??` is lazy).
        let persona = match self.persona.clone() {
            Some(p) => p,
            None => current_persona_name()?,
        };
        Ok(task_names(&persona).main)
    }

    fn use_scheduler_run(&mut self) -> bool {
        if !(cfg!(windows) && self.real_runner) {
            return true;
        }
        let Ok(persona) = self.persona.clone().map_or_else(current_persona_name, Ok) else {
            return true;
        };
        read_task_logon(&persona).mode == TaskLogonMode::Password
    }

    fn launch_daemon_directly(&self) -> Result<(), String> {
        let (out, err) = task_log_paths(TaskLabel::Phantombot);
        let exe = std::env::current_exe()
            .ok()
            .and_then(|p| p.to_str().map(str::to_owned))
            .unwrap_or_default();
        let cwd = std::env::current_dir()
            .ok()
            .and_then(|p| p.to_str().map(str::to_owned))
            .unwrap_or_default();
        let script = format!(
            "$p = Start-Process -FilePath {} -ArgumentList @('run') -WorkingDirectory {} -WindowStyle Hidden -RedirectStandardOutput {} -RedirectStandardError {} -PassThru ; if ($null -eq $p) {{ exit 1 }}",
            powershell_single_quote(&exe),
            powershell_single_quote(&cwd),
            powershell_single_quote(&out),
            powershell_single_quote(&err),
        );
        let mut cmd = std::process::Command::new("powershell");
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
        hide_console(&mut cmd);
        let out = cmd.output().map_err(|e| e.to_string())?;
        if out.status.success() {
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            Err(if stderr.is_empty() {
                format!("powershell exited {}", out.status.code().unwrap_or(-1))
            } else {
                stderr
            })
        }
    }
}

impl TaskSchedulerServiceControl for DefaultTaskSchedulerServiceControl {
    fn is_active(&mut self) -> bool {
        let Ok(main) = self.main_task() else {
            return false;
        };
        let r = self.runner.run(&["/Query", "/TN", &main]);
        r.exit_code == 0
    }

    fn start(&mut self) -> ServiceControlResult {
        let Ok(main) = self.main_task() else {
            return ServiceControlResult {
                ok: false,
                stderr: Some("could not resolve persona".to_string()),
            };
        };
        self.runner.run(&["/Change", "/TN", &main, "/ENABLE"]);
        if self.use_scheduler_run() {
            let r = self.runner.run(&["/Run", "/TN", &main]);
            return if r.exit_code == 0 {
                ServiceControlResult {
                    ok: true,
                    stderr: None,
                }
            } else {
                let stderr = if r.stderr.trim().is_empty() {
                    format!("exit {}", r.exit_code)
                } else {
                    r.stderr.trim().to_string()
                };
                ServiceControlResult {
                    ok: false,
                    stderr: Some(stderr),
                }
            };
        }
        match self.launch_daemon_directly() {
            Ok(()) => ServiceControlResult {
                ok: true,
                stderr: None,
            },
            Err(e) => ServiceControlResult {
                ok: false,
                stderr: Some(format!("could not launch daemon: {e}")),
            },
        }
    }

    fn stop(&mut self) -> ServiceControlResult {
        let Ok(main) = self.main_task() else {
            return ServiceControlResult {
                ok: false,
                stderr: Some("could not resolve persona".to_string()),
            };
        };
        let r = self.runner.run(&["/Change", "/TN", &main, "/DISABLE"]);
        self.runner.run(&["/End", "/TN", &main]);
        let mut clock = RealWaitClock;
        let kill = kill_daemon_processes(
            self.process_manager.as_mut(),
            self.self_pid,
            &self.wait_deps,
            &mut clock,
        );
        if r.exit_code != 0 {
            let stderr = if r.stderr.trim().is_empty() {
                format!("exit {}", r.exit_code)
            } else {
                r.stderr.trim().to_string()
            };
            return ServiceControlResult {
                ok: false,
                stderr: Some(stderr),
            };
        }
        if !kill.confirmed {
            return ServiceControlResult {
                ok: false,
                stderr: Some(format!(
                    "could not confirm the daemon stopped: {}",
                    kill.detail.as_deref().unwrap_or("unknown")
                )),
            };
        }
        ServiceControlResult {
            ok: true,
            stderr: None,
        }
    }

    fn restart(&mut self) -> ServiceControlResult {
        let Ok(main) = self.main_task() else {
            return ServiceControlResult {
                ok: false,
                stderr: Some("could not resolve persona".to_string()),
            };
        };
        self.runner.run(&["/Change", "/TN", &main, "/ENABLE"]);
        self.runner.run(&["/End", "/TN", &main]);
        let mut clock = RealWaitClock;
        let kill = kill_daemon_processes(
            self.process_manager.as_mut(),
            self.self_pid,
            &self.wait_deps,
            &mut clock,
        );
        if !kill.confirmed {
            let detail = kill.detail.as_deref().unwrap_or("unknown");
            log::warn(
                "taskScheduler: skipping /Run — old daemon not confirmed gone",
                &[("detail", serde_json::Value::from(detail.to_string()))],
            );
            return ServiceControlResult {
                ok: false,
                stderr: Some(format!(
                    "could not confirm the old daemon exited ({detail}); skipped /Run — the keep-alive trigger will relaunch within 60s"
                )),
            };
        }
        if self.use_scheduler_run() {
            let r = self.runner.run(&["/Run", "/TN", &main]);
            return if r.exit_code == 0 {
                ServiceControlResult {
                    ok: true,
                    stderr: None,
                }
            } else {
                let stderr = if r.stderr.trim().is_empty() {
                    format!("exit {}", r.exit_code)
                } else {
                    r.stderr.trim().to_string()
                };
                ServiceControlResult {
                    ok: false,
                    stderr: Some(stderr),
                }
            };
        }
        match self.launch_daemon_directly() {
            Ok(()) => ServiceControlResult {
                ok: true,
                stderr: None,
            },
            Err(e) => ServiceControlResult {
                ok: false,
                stderr: Some(format!("could not launch daemon: {e}")),
            },
        }
    }

    fn rerender_unit_if_stale(&mut self) -> EnsureUnitResult {
        let Some(bin_path) = std::env::current_exe()
            .ok()
            .and_then(|p| p.to_str().map(str::to_owned))
        else {
            return EnsureUnitResult {
                rerendered: false,
                backup_path: None,
            };
        };
        if !crate::binary_identity::is_phantombot_binary(&bin_path) {
            return EnsureUnitResult {
                rerendered: false,
                backup_path: None,
            };
        }
        let Ok(main) = self.main_task() else {
            return EnsureUnitResult {
                rerendered: false,
                backup_path: None,
            };
        };
        let installed = self.runner.run(&["/Query", "/TN", &main]);
        if installed.exit_code != 0 {
            return EnsureUnitResult {
                rerendered: false,
                backup_path: None,
            };
        }
        let Ok(sid) = current_user_sid() else {
            return EnsureUnitResult {
                rerendered: false,
                backup_path: None,
            };
        };
        let persona = self.persona.clone().or_else(|| current_persona_name().ok());
        let r = ensure_tasks_current(EnsureTasksCurrentOptions {
            bin_path,
            persona,
            sid: Some(sid),
            xml_dir: None,
            force: false,
            logon: None,
            schtasks: self.runner.as_mut(),
            patch_action: None,
            account_name: None,
        });
        EnsureUnitResult {
            rerendered: !r.rewrote.is_empty(),
            backup_path: None,
        }
    }
}

pub trait RelaunchSpawn {
    fn spawn(&mut self, argv: &[String]) -> ServiceControlResult;
}

pub struct ProcessRelaunchSpawn;

impl RelaunchSpawn for ProcessRelaunchSpawn {
    fn spawn(&mut self, argv: &[String]) -> ServiceControlResult {
        let mut cmd = std::process::Command::new(&argv[0]);
        cmd.args(&argv[1..]);
        hide_console(&mut cmd);
        match cmd.output() {
            Ok(o) => {
                let stderr = String::from_utf8_lossy(&o.stderr).trim().to_string();
                if o.status.success() {
                    ServiceControlResult {
                        ok: true,
                        stderr: None,
                    }
                } else {
                    let code = o.status.code().unwrap_or(-1);
                    ServiceControlResult {
                        ok: false,
                        stderr: Some(if stderr.is_empty() {
                            format!("powershell exited {code}")
                        } else {
                            stderr
                        }),
                    }
                }
            }
            Err(e) => ServiceControlResult {
                ok: false,
                stderr: Some(e.to_string()),
            },
        }
    }
}

pub struct ScheduleWindowsRelaunchOpts<'a> {
    pub self_pid: Option<u32>,
    pub grace_seconds: Option<u64>,
    pub bin_path: Option<String>,
    pub persona: Option<String>,
    pub spawn_impl: Option<&'a mut dyn RelaunchSpawn>,
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn utf16le_base64(s: &str) -> String {
    let bytes: Vec<u8> = s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    base64_encode(&bytes)
}

/// Build the relaunch PowerShell command for the given parameters (the
/// deferred, self-detached relaunch).
pub fn schedule_windows_relaunch(opts: ScheduleWindowsRelaunchOpts<'_>) -> ServiceControlResult {
    schedule_windows_relaunch_in(&base_dir(), opts)
}

pub fn schedule_windows_relaunch_in(
    base: &Path,
    opts: ScheduleWindowsRelaunchOpts<'_>,
) -> ServiceControlResult {
    let self_pid = opts.self_pid.unwrap_or_else(std::process::id);
    let grace_seconds = opts.grace_seconds.unwrap_or(30);
    let bin_path = opts.bin_path.clone().unwrap_or_else(|| {
        std::env::current_exe()
            .ok()
            .and_then(|p| p.to_str().map(str::to_owned))
            .unwrap_or_default()
    });
    let (out, err) = task_log_paths_in(&base.join("logs"), TaskLabel::Phantombot);
    let persona = match opts.persona.clone() {
        Some(p) => p,
        None => match current_persona_name() {
            Ok(p) => p,
            Err(_) => "default".to_string(),
        },
    };
    let password_mode =
        read_task_logon_record_in(base, &persona).logon.mode == TaskLogonMode::Password;
    let wait_for_exit = format!(
        "Wait-Process -Id {self_pid} -Timeout {grace_seconds} -ErrorAction SilentlyContinue;"
    );
    let watcher = if password_mode {
        format!(
            "{wait_for_exit} schtasks /Run /TN \"{}\"",
            task_names(&persona).main
        )
    } else {
        let cwd = std::env::current_dir()
            .ok()
            .and_then(|p| p.to_str().map(str::to_owned))
            .unwrap_or_default();
        format!(
            "{wait_for_exit} Start-Process -FilePath {} -ArgumentList @('run') -WorkingDirectory {} -WindowStyle Hidden -RedirectStandardOutput {} -RedirectStandardError {}",
            powershell_single_quote(&bin_path),
            powershell_single_quote(&cwd),
            powershell_single_quote(&out),
            powershell_single_quote(&err),
        )
    };
    let encoded = utf16le_base64(&watcher);
    let detach = format!(
        "Start-Process powershell -ArgumentList @('-NoProfile','-NonInteractive','-EncodedCommand','{encoded}') -WindowStyle Hidden"
    );
    let argv = vec![
        "powershell".to_string(),
        "-NoProfile".to_string(),
        "-NonInteractive".to_string(),
        "-Command".to_string(),
        detach,
    ];
    match opts.spawn_impl {
        Some(spawn) => spawn.spawn(&argv),
        None => ProcessRelaunchSpawn.spawn(&argv),
    }
}

/// Absolute path of the always-on task's stdout log (used for hint output).
pub fn task_scheduler_logs_hint() -> String {
    task_log_paths(TaskLabel::Phantombot).0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    struct FakeSchtasks {
        calls: Vec<Vec<String>>,
        responses: std::collections::VecDeque<SchtasksResult>,
        /// When set, /Create calls reply with this result instead of the queue.
        on_create: Option<SchtasksResult>,
        /// Provide XML for /Query /TN … /XML keyed by task name.
        query_xml: std::collections::HashMap<String, String>,
    }

    impl FakeSchtasks {
        fn new() -> Self {
            FakeSchtasks {
                calls: Vec::new(),
                responses: std::collections::VecDeque::new(),
                on_create: None,
                query_xml: std::collections::HashMap::new(),
            }
        }
        fn push(&mut self, r: SchtasksResult) {
            self.responses.push_back(r);
        }
    }

    impl SchtasksRunner for FakeSchtasks {
        fn run(&mut self, args: &[&str]) -> SchtasksResult {
            self.calls
                .push(args.iter().map(|s| s.to_string()).collect());
            if args.first() == Some(&"/Query") && args.last() == Some(&"/XML") {
                if let Some(tn) = args.get(
                    args.iter()
                        .position(|a| *a == "/TN")
                        .map(|i| i + 1)
                        .unwrap_or(usize::MAX),
                ) {
                    if let Some(xml) = self.query_xml.get(*tn) {
                        return SchtasksResult::ok(xml);
                    }
                }
                return self
                    .responses
                    .pop_front()
                    .unwrap_or_else(|| SchtasksResult::fail(1, "not found"));
            }
            if args.first() == Some(&"/Create") {
                if let Some(r) = &self.on_create {
                    return r.clone();
                }
            }
            self.responses
                .pop_front()
                .unwrap_or_else(|| SchtasksResult::ok(""))
        }
    }

    struct TempBase {
        _tmp: tempfile::TempDir,
        base: PathBuf,
        home: PathBuf,
    }

    fn temp_base() -> TempBase {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("phantombot");
        std::fs::create_dir_all(&base).unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        TempBase {
            _tmp: tmp,
            base,
            home,
        }
    }

    fn sip() -> std::cell::RefCell<String> {
        std::cell::RefCell::new(String::new())
    }

    #[test]
    fn task_names_are_persona_scoped_and_all_omits_login_and_nightly() {
        let n = task_names("omar");
        assert_eq!(n.main, "\\Phantombot\\phantombot-omar");
        assert_eq!(n.heartbeat, "\\Phantombot\\heartbeat-omar");
        assert_eq!(n.nightly, "\\Phantombot\\nightly-omar");
        assert_eq!(n.tick, "\\Phantombot\\tick-omar");
        assert_eq!(n.login, "\\Phantombot\\login-omar");
        assert_eq!(
            n.all,
            vec![
                "\\Phantombot\\phantombot-omar",
                "\\Phantombot\\heartbeat-omar",
                "\\Phantombot\\tick-omar",
            ]
        );
    }

    #[test]
    fn boot_schema_migration_compares_the_stamped_version() {
        assert!(!boot_schema_needs_migration(BOOT_SCHEMA_VERSION));
        assert!(boot_schema_needs_migration(0));
        assert!(boot_schema_needs_migration(2));
    }

    #[test]
    fn logon_marker_round_trips_and_writes_the_ts_key_order() {
        let t = temp_base();
        let logon = TaskLogon {
            mode: TaskLogonMode::Password,
            username: Some("PC\\omar".to_string()),
        };
        write_task_logon_in(&t.base, "omar", &logon, 1).unwrap();
        let raw = std::fs::read_to_string(t.base.join("windows-logon-omar.json")).unwrap();
        assert_eq!(
            raw,
            "{\n  \"mode\": \"password\",\n  \"username\": \"PC\\\\omar\",\n  \"schemaVersion\": 1\n}"
        );
        let rec = read_task_logon_record_in(&t.base, "omar");
        assert_eq!(rec.logon, logon);
        assert_eq!(rec.schema_version, 1);
    }

    #[test]
    fn writes_the_interactive_marker_without_a_username() {
        let t = temp_base();
        write_task_logon_in(&t.base, "omar", &TaskLogon::default(), 0).unwrap();
        let raw = std::fs::read_to_string(t.base.join("windows-logon-omar.json")).unwrap();
        assert_eq!(
            raw,
            "{\n  \"mode\": \"interactive\",\n  \"schemaVersion\": 0\n}"
        );
    }

    #[test]
    fn missing_or_corrupt_markers_default_to_interactive_zero() {
        let t = temp_base();
        let rec = read_task_logon_record_in(&t.base, "omar");
        assert_eq!(rec.logon.mode, TaskLogonMode::Interactive);
        assert_eq!(rec.schema_version, 0);
        std::fs::write(t.base.join("windows-logon-omar.json"), "not json").unwrap();
        let rec = read_task_logon_record_in(&t.base, "omar");
        assert_eq!(rec.schema_version, 0);
    }

    #[test]
    fn scoped_marker_wins_over_the_legacy_shared_one() {
        let t = temp_base();
        let legacy = TaskLogon {
            mode: TaskLogonMode::Password,
            username: Some("PC\\old".into()),
        };
        std::fs::write(
            legacy_logon_marker_path_in(&t.base),
            logon_marker_json(&legacy, 0),
        )
        .unwrap();
        let scoped = TaskLogon {
            mode: TaskLogonMode::Interactive,
            username: None,
        };
        write_task_logon_in(&t.base, "omar", &scoped, 1).unwrap();
        let rec = read_task_logon_record_in(&t.base, "omar");
        assert_eq!(rec.logon, scoped);
        assert_eq!(rec.schema_version, 1);
        // A persona with no scoped marker falls back to the legacy one.
        let other = read_task_logon_record_in(&t.base, "kai");
        assert_eq!(other.logon, legacy);
    }

    #[test]
    fn launcher_arguments_quote_every_token() {
        let args = build_launcher_arguments(
            "C:\\bin\\phantombot.exe",
            &["run", "--if-not-running"],
            "C:\\data\\out.log",
            "C:\\data\\err.log",
            "C:\\data\\phantombot-launch-omar.vbs",
        );
        assert_eq!(
            args,
            "//B \"C:\\data\\phantombot-launch-omar.vbs\" \"C:\\bin\\phantombot.exe\" \"run --if-not-running\" \"C:\\data\\out.log\" \"C:\\data\\err.log\""
        );
    }

    #[test]
    fn launcher_vbs_is_crlf_and_ascii_only() {
        assert!(LAUNCHER_VBS.contains("\r\n"));
        assert!(LAUNCHER_VBS.is_ascii());
        assert!(LAUNCHER_VBS.contains("sh.Run cmd, 0, True"));
    }

    #[test]
    fn task_log_paths_are_label_scoped() {
        let t = temp_base();
        let (out, err) = task_log_paths_in(&t.base.join("logs"), TaskLabel::Heartbeat);
        assert!(out.ends_with("heartbeat.out.log"));
        assert!(err.ends_with("heartbeat.err.log"));
    }

    #[test]
    fn generates_the_always_on_task_xml_with_triggers_and_restart() {
        let t = temp_base();
        let xml = generate_phantombot_task_xml_in(
            &t.base,
            &t.home,
            "S-1-5-21-1-2-3-1001",
            "C:\\bin\\phantombot.exe",
            "omar",
            &TaskLogon::default(),
        );
        assert!(
            xml.starts_with("<?xml version=\"1.0\" encoding=\"UTF-16\"?>\n<Task version=\"1.2\"")
        );
        assert!(xml.contains("<URI>\\Phantombot\\phantombot-omar</URI>"));
        assert!(xml.contains("phantombot always-on agent (phantombot run) [omar]"));
        assert!(xml.contains("<LogonTrigger>"));
        assert!(!xml.contains("<BootTrigger>"));
        assert!(xml.contains("<Interval>PT1M</Interval>"));
        assert!(xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(xml.contains("<RestartOnFailure>"));
        assert!(xml.contains("<Command>wscript.exe</Command>"));
        assert!(xml.contains("<LogonType>InteractiveToken</LogonType>"));
        assert!(xml.contains("run --if-not-running"));
        let expected_launcher = t
            .base
            .join("phantombot-launch-omar.vbs")
            .display()
            .to_string();
        assert!(xml.contains(&format!(
            "<Arguments>//B \"{expected_launcher}\" \"C:\\bin\\phantombot.exe\" \"run --if-not-running\" \""
        )));
    }

    #[test]
    fn password_mode_adds_a_boot_trigger_and_password_principal() {
        let t = temp_base();
        let logon = TaskLogon {
            mode: TaskLogonMode::Password,
            username: Some("PC\\omar".into()),
        };
        let xml = generate_phantombot_task_xml_in(
            &t.base,
            &t.home,
            "S-1-5-21-1",
            "C:\\bin\\phantombot.exe",
            "omar",
            &logon,
        );
        assert!(xml.contains("<BootTrigger>"));
        assert!(xml.contains("<UserId>PC\\omar</UserId>"));
        assert!(xml.contains("<LogonType>Password</LogonType>"));
        // The LogonTrigger still carries the SID.
        assert!(xml.contains(
            "<LogonTrigger>\n      <Enabled>true</Enabled>\n      <UserId>S-1-5-21-1</UserId>"
        ));
    }

    #[test]
    fn login_fallback_task_is_always_interactive() {
        let t = temp_base();
        let xml = generate_login_fallback_task_xml_in(
            &t.base,
            &t.home,
            "S-1-5-21-1",
            "C:\\bin\\phantombot.exe",
            "omar",
        );
        assert!(xml.contains("<URI>\\Phantombot\\login-omar</URI>"));
        assert!(xml.contains("<LogonType>InteractiveToken</LogonType>"));
        assert!(!xml.contains("<BootTrigger>"));
        assert!(xml.contains("<RestartOnFailure>"));
        assert!(xml.contains("run --if-not-running"));
    }

    #[test]
    fn heartbeat_task_runs_per_persona_every_30_minutes() {
        let t = temp_base();
        let xml = generate_heartbeat_task_xml_in(
            &t.base,
            &t.home,
            "S-1",
            "C:\\bin\\phantombot.exe",
            "kai",
            &TaskLogon::default(),
        );
        assert!(xml.contains("<URI>\\Phantombot\\heartbeat-kai</URI>"));
        assert!(xml.contains("<Interval>PT30M</Interval>"));
        assert!(xml.contains("heartbeat --persona kai"));
        assert!(xml.contains("<ExecutionTimeLimit>PT1H</ExecutionTimeLimit>"));
        assert!(!xml.contains("<RestartOnFailure>"));
    }

    #[test]
    fn tick_task_fires_every_minute() {
        let t = temp_base();
        let xml = generate_tick_task_xml_in(
            &t.base,
            &t.home,
            "S-1",
            "C:\\bin\\phantombot.exe",
            "kai",
            &TaskLogon::default(),
        );
        assert!(xml.contains("<URI>\\Phantombot\\tick-kai</URI>"));
        assert!(xml.contains("<Interval>PT1M</Interval>"));
        assert!(xml.contains("\"tick\""));
    }

    #[test]
    fn xml_escapes_ampersand_and_angle_brackets_but_keeps_quotes() {
        assert_eq!(
            xml_escape("a & b < c > d \"q\""),
            "a &amp; b &lt; c &gt; d \"q\""
        );
    }

    #[test]
    fn daemon_command_line_matches_only_run_variants() {
        assert!(is_daemon_command_line("\"C:\\bin\\phantombot.exe\" run"));
        assert!(is_daemon_command_line(
            "C:\\bin\\phantombot.exe RUN --if-not-running"
        ));
        assert!(!is_daemon_command_line("C:\\bin\\phantombot.exe restart"));
        assert!(!is_daemon_command_line("C:\\bin\\phantombot.exe stop"));
        assert!(!is_daemon_command_line(""));
        assert!(!is_daemon_command_line("run"));
    }

    fn p(
        pid: u32,
        ppid: Option<u32>,
        name: &str,
        cmd: &str,
        created: Option<i64>,
    ) -> RunningProcess {
        RunningProcess {
            pid,
            command_line: cmd.to_string(),
            name: Some(name.to_string()),
            parent_pid: ppid,
            created_ms: created,
        }
    }

    #[test]
    fn descendants_are_breadth_first_and_skip_recycled_parents() {
        let procs = vec![
            p(10, None, "phantombot.exe", "run", Some(100)),
            p(11, Some(10), "claude.exe", "", Some(200)),
            p(12, Some(10), "node.exe", "", Some(150)),
            p(13, Some(11), "cmd.exe", "", Some(300)),
            // Created BEFORE its claimed parent 10 → recycled PID, rejected.
            p(14, Some(10), "old.exe", "", Some(50)),
        ];
        let d = descendants_of(&procs, 10);
        assert_eq!(d, vec![11, 12, 13]);
    }

    #[test]
    fn descendants_follow_edges_when_timestamps_are_missing() {
        let procs = vec![p(1, None, "x", "", None), p(2, Some(1), "y", "", None)];
        assert_eq!(descendants_of(&procs, 1), vec![2]);
    }

    #[test]
    fn kill_order_takes_daemons_and_children_but_protects_our_subtree() {
        let procs = vec![
            p(5, None, "phantombot.exe", "phantombot.exe run", Some(100)),
            p(6, Some(5), "claude.exe", "claude", Some(110)),
            // Our own CLI invoker is a child of the daemon (agent shell).
            p(
                20,
                Some(6),
                "phantombot.exe",
                "phantombot.exe restart",
                Some(120),
            ),
            p(21, Some(20), "powershell.exe", "powershell", Some(130)),
            p(30, None, "explorer.exe", "explorer", Some(1)),
        ];
        let order = daemon_kill_order(&procs, 20);
        assert_eq!(order, vec![5, 6]);
    }

    #[test]
    fn kill_order_finds_a_daemon_started_as_phantomyard_ai_or_the_com_launcher() {
        // After the migration the daemon runs as the installed binary or
        // through a console launcher: `stop`/`restart` must still find it.
        let procs = vec![
            p(
                5,
                None,
                "phantomyard-ai.exe",
                "phantomyard-ai.exe run",
                Some(100),
            ),
            p(
                6,
                None,
                "phantomyard-ai.com",
                "phantomyard-ai.com run",
                Some(110),
            ),
            p(7, None, "phantombot.com", "phantombot.com run", Some(120)),
            p(8, None, "notepad.exe", "notepad", Some(130)),
        ];
        assert_eq!(daemon_kill_order(&procs, 99), vec![5, 6, 7]);
    }

    #[test]
    fn kill_order_ignores_non_daemon_phantombot_tasks() {
        let procs = vec![
            p(5, None, "phantombot.exe", "phantombot.exe stop", Some(100)),
            p(6, None, "other.exe", "phantombot.exe run", Some(100)),
        ];
        assert!(daemon_kill_order(&procs, 99).is_empty());
    }

    struct FakeProcManager {
        lists: RefCell<std::collections::VecDeque<Result<Vec<RunningProcess>, String>>>,
        kills: RefCell<Vec<u32>>,
    }

    impl FakeProcManager {
        fn new(lists: Vec<Result<Vec<RunningProcess>, String>>) -> Self {
            FakeProcManager {
                lists: RefCell::new(lists.into()),
                kills: RefCell::new(Vec::new()),
            }
        }
    }

    impl ProcessManager for FakeProcManager {
        fn list_all(&mut self) -> Result<Vec<RunningProcess>, String> {
            self.lists
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| Ok(Vec::new()))
        }
        fn kill(&mut self, pid: u32) {
            self.kills.borrow_mut().push(pid);
        }
    }

    struct FakeClock {
        now: u64,
        slept: Vec<u64>,
    }
    impl WaitClock for FakeClock {
        fn now_ms(&mut self) -> u64 {
            self.now
        }
        fn sleep(&mut self, ms: u64) {
            self.slept.push(ms);
            self.now += ms;
        }
    }

    #[test]
    fn wait_gone_when_no_pids() {
        let mut pm = FakeProcManager::new(Vec::new());
        let mut clock = FakeClock {
            now: 0,
            slept: vec![],
        };
        assert_eq!(
            wait_for_processes_gone(&mut pm, &[], &WaitDeps::default(), &mut clock),
            WaitOutcome::Gone
        );
    }

    #[test]
    fn wait_polls_until_the_pids_disappear() {
        let alive = vec![p(7, None, "phantombot.exe", "run", None)];
        let mut pm = FakeProcManager::new(vec![Ok(alive), Ok(vec![])]);
        let mut clock = FakeClock {
            now: 0,
            slept: vec![],
        };
        let deps = WaitDeps {
            timeout_ms: 1000,
            interval_ms: 100,
        };
        assert_eq!(
            wait_for_processes_gone(&mut pm, &[7], &deps, &mut clock),
            WaitOutcome::Gone
        );
        assert_eq!(clock.slept, vec![100]);
    }

    #[test]
    fn wait_fails_closed_on_enumeration_failure_until_timeout() {
        let mut pm = FakeProcManager::new(vec![
            Err("powershell gone".into()),
            Err("powershell gone".into()),
        ]);
        let mut clock = FakeClock {
            now: 0,
            slept: vec![],
        };
        let deps = WaitDeps {
            timeout_ms: 50,
            interval_ms: 100,
        };
        let out = wait_for_processes_gone(&mut pm, &[7], &deps, &mut clock);
        match out {
            WaitOutcome::NotGone { reason, detail } => {
                assert_eq!(reason, WaitFailReason::EnumerationFailed);
                assert!(detail.contains("powershell gone"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn wait_reports_timeout_when_pids_survive() {
        let alive = vec![p(7, None, "phantombot.exe", "run", None)];
        let mut pm = FakeProcManager::new(vec![Ok(alive.clone()), Ok(alive)]);
        let mut clock = FakeClock {
            now: 0,
            slept: vec![],
        };
        let deps = WaitDeps {
            timeout_ms: 50,
            interval_ms: 100,
        };
        let out = wait_for_processes_gone(&mut pm, &[7], &deps, &mut clock);
        match out {
            WaitOutcome::NotGone { reason, detail } => {
                assert_eq!(reason, WaitFailReason::Timeout);
                assert_eq!(detail, "still alive after 50ms: 7");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn kill_daemon_processes_reports_unconfirmed_on_enumeration_error() {
        let mut pm = FakeProcManager::new(vec![Err("cim broke".into())]);
        let mut clock = FakeClock {
            now: 0,
            slept: vec![],
        };
        let r = kill_daemon_processes(&mut pm, 99, &WaitDeps::default(), &mut clock);
        assert_eq!(r.killed, 0);
        assert!(!r.confirmed);
        assert_eq!(r.detail.as_deref(), Some("cim broke"));
    }

    #[test]
    fn kill_daemon_processes_kills_the_tree_and_confirms() {
        let procs = vec![
            p(5, None, "phantombot.exe", "phantombot.exe run", Some(1)),
            p(6, Some(5), "claude.exe", "claude", Some(2)),
        ];
        let mut pm = FakeProcManager::new(vec![Ok(procs), Ok(vec![])]);
        let mut clock = FakeClock {
            now: 0,
            slept: vec![],
        };
        let r = kill_daemon_processes(&mut pm, 99, &WaitDeps::default(), &mut clock);
        assert_eq!(r.killed, 2);
        assert!(r.confirmed);
        assert_eq!(*pm.kills.borrow(), vec![5, 6]);
    }

    #[test]
    fn principal_user_id_reads_the_sid_and_is_case_insensitive() {
        let xml = "<Task><principals><Principal id=\"Author\"><UserId> S-1-5-21-1-2-3-1008 </UserId></Principal></principals></Task>";
        assert_eq!(
            task_principal_user_id(xml).as_deref(),
            Some("S-1-5-21-1-2-3-1008")
        );
        assert_eq!(task_principal_user_id("<Task/>"), None);
    }

    #[test]
    fn principal_matches_sid_or_account_name_case_insensitively() {
        let owner = TaskOwner {
            sid: "S-1-5-21-1".into(),
            username: Some("PC\\Omar".into()),
        };
        assert!(principal_matches_owner("s-1-5-21-1", &owner));
        assert!(principal_matches_owner("pc\\omar", &owner));
        assert!(!principal_matches_owner("PC\\kai", &owner));
    }

    #[test]
    fn delete_task_if_owned_only_deletes_matching_principals() {
        let mut fake = FakeSchtasks::new();
        // 1) foreign principal → kept
        fake.push(SchtasksResult::ok(
            "<Principals><Principal><UserId>S-1-5-21-OTHER</UserId></Principal></Principals>",
        ));
        let owner = TaskOwner {
            sid: "S-1-5-21-ME".into(),
            username: Some("PC\\me".into()),
        };
        assert_eq!(
            delete_task_if_owned(&mut fake, &owner, "\\Phantombot\\x"),
            OwnedDeleteOutcome::KeptForeign
        );
        assert!(!fake.calls.iter().any(|c| c[0] == "/Delete"));
    }

    #[test]
    fn delete_task_if_owned_is_absent_when_query_fails() {
        let mut fake = FakeSchtasks::new();
        fake.push(SchtasksResult::fail(1, "cannot find"));
        let owner = TaskOwner {
            sid: "S".into(),
            username: None,
        };
        assert_eq!(
            delete_task_if_owned(&mut fake, &owner, "\\Phantombot\\x"),
            OwnedDeleteOutcome::Absent
        );
    }

    #[test]
    fn delete_task_if_owned_deletes_and_reports_failure() {
        let owner = TaskOwner {
            sid: "S-1".into(),
            username: None,
        };
        let mut fake = FakeSchtasks::new();
        fake.push(SchtasksResult::ok(
            "<Principals><Principal><UserId>S-1</UserId></Principal></Principals>",
        ));
        fake.push(SchtasksResult::ok(""));
        assert_eq!(
            delete_task_if_owned(&mut fake, &owner, "\\Phantombot\\x"),
            OwnedDeleteOutcome::Deleted
        );
        let mut fake = FakeSchtasks::new();
        fake.push(SchtasksResult::ok(
            "<Principals><Principal><UserId>S-1</UserId></Principal></Principals>",
        ));
        fake.push(SchtasksResult::fail(5, "denied"));
        assert_eq!(
            delete_task_if_owned(&mut fake, &owner, "\\Phantombot\\x"),
            OwnedDeleteOutcome::Failed
        );
    }

    #[test]
    fn delete_legacy_tasks_skips_kept_names() {
        let mut fake = FakeSchtasks::new();
        for _ in 0..LEGACY_TASK_NAMES.len() {
            fake.push(SchtasksResult::fail(1, "missing"));
        }
        let owner = TaskOwner {
            sid: "S".into(),
            username: None,
        };
        let r = delete_legacy_tasks(&mut fake, &["\\Phantombot\\tick".to_string()], &owner);
        assert!(r.removed.is_empty());
        assert!(r.kept_foreign.is_empty());
        assert_eq!(fake.calls.len(), LEGACY_TASK_NAMES.len() - 1);
    }

    #[test]
    fn xml_references_bin_compares_case_folded() {
        assert!(xml_references_bin(
            "<Arguments>\"C:\\Bin\\Phantombot.EXE\" run</Arguments>",
            "c:\\bin\\phantombot.exe"
        ));
        assert!(!xml_references_bin(
            "<Arguments>\"C:\\old.exe\"</Arguments>",
            "c:\\new.exe"
        ));
    }

    #[test]
    fn base64_matches_rfc4648_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn utf16le_base64_encodes_ascii_with_nul_bytes() {
        assert_eq!(utf16le_base64("A"), "QQA=");
    }

    #[test]
    fn write_task_xml_encodes_utf16le_with_a_bom() {
        let t = temp_base();
        let path = t.base.join("task.xml");
        write_task_xml(&path, "<Task/>").unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(&bytes[..2], &[0xff, 0xfe]);
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(String::from_utf16(&units).unwrap(), "<Task/>");
    }

    #[test]
    fn install_writes_markers_tasks_and_starts_the_daemon() {
        let t = temp_base();
        let mut fake = FakeSchtasks::new();
        // ensure_tasks_current: 3 /Query (missing), 3 /Create ok; then /Run;
        // retired nightly delete: /Query missing.
        // Order: query, then import per spec.
        for _ in 0..3 {
            fake.push(SchtasksResult::fail(1, "not found")); // /Query
            fake.push(SchtasksResult::ok("")); // /Create
        }
        fake.push(SchtasksResult::ok("")); // /Run
        fake.push(SchtasksResult::fail(1, "missing")); // nightly delete query
        let out = sip();
        let err = sip();
        let mut out_fn = |s: &str| out.borrow_mut().push_str(s);
        let mut err_fn = |s: &str| err.borrow_mut().push_str(s);
        let ok = install_phantombot_tasks_in(
            &t.base,
            &t.home,
            InstallTaskSchedulerOptions {
                bin_path: "C:\\bin\\phantombot.exe".into(),
                persona: "omar".into(),
                sid: Some("S-1-5-21-1".into()),
                account_name: Some("PC\\omar".into()),
                xml_dir: Some(t.base.join("xml")),
                logon: Some(TaskLogonWithPassword {
                    logon: TaskLogon {
                        mode: TaskLogonMode::Interactive,
                        username: None,
                    },
                    password: None,
                }),
                schtasks: &mut fake,
                out: &mut out_fn,
                err: &mut err_fn,
            },
        );
        assert!(ok);
        let out_text = out.borrow().clone();
        assert!(out_text.contains("registered scheduled task: \\Phantombot\\phantombot-omar\n"));
        assert!(out_text.contains("registered \\Phantombot\\phantombot-omar + heartbeat + tick\n"));
        assert!(out_text.contains("started \\Phantombot\\phantombot-omar\n"));
        assert!(t.base.join("windows-logon-omar.json").exists());
        assert!(t.base.join("phantombot-launch-omar.vbs").exists());
        assert_eq!(
            read_task_logon_record_in(&t.base, "omar").schema_version,
            BOOT_SCHEMA_VERSION
        );
        // /Run is issued after registration.
        assert!(fake
            .calls
            .iter()
            .any(|c| c[0] == "/Run" && c[2] == "\\Phantombot\\phantombot-omar"));
    }

    #[test]
    fn install_leaves_the_schema_marker_prior_when_a_task_fails_to_register() {
        let t = temp_base();
        write_task_logon_in(&t.base, "omar", &TaskLogon::default(), 0).unwrap();
        let mut fake = FakeSchtasks::new();
        fake.on_create = Some(SchtasksResult::fail(1, "access denied"));
        for _ in 0..3 {
            fake.push(SchtasksResult::fail(1, "not found"));
        }
        let out = sip();
        let err = sip();
        let mut out_fn = |s: &str| out.borrow_mut().push_str(s);
        let mut err_fn = |s: &str| err.borrow_mut().push_str(s);
        let ok = install_phantombot_tasks_in(
            &t.base,
            &t.home,
            InstallTaskSchedulerOptions {
                bin_path: "C:\\bin\\phantombot.exe".into(),
                persona: "omar".into(),
                sid: Some("S-1".into()),
                account_name: Some("PC\\omar".into()),
                xml_dir: Some(t.base.join("xml")),
                logon: None,
                schtasks: &mut fake,
                out: &mut out_fn,
                err: &mut err_fn,
            },
        );
        assert!(!ok);
        assert!(err
            .borrow()
            .contains("could not register scheduled task(s):"));
        assert_eq!(
            read_task_logon_record_in(&t.base, "omar").schema_version,
            0,
            "schema marker must stay at the prior version for the retry"
        );
    }

    #[test]
    fn uninstall_deletes_owned_tasks_and_the_launcher() {
        let t = temp_base();
        std::fs::write(t.base.join("phantombot-launch-omar.vbs"), LAUNCHER_VBS).unwrap();
        write_task_logon_in(&t.base, "omar", &TaskLogon::default(), 1).unwrap();
        let mut fake = FakeSchtasks::new();
        for _ in 0..9 {
            // 5 persona names + 4 legacy: query fails (absent)
            fake.push(SchtasksResult::fail(1, "not found"));
        }
        let out = sip();
        let err = sip();
        let mut out_fn = |s: &str| out.borrow_mut().push_str(s);
        let mut err_fn = |s: &str| err.borrow_mut().push_str(s);
        let ok = uninstall_phantombot_tasks_in(
            &t.base,
            UninstallTaskSchedulerOptions {
                persona: Some("omar".into()),
                sid: Some("S-1".into()),
                account_name: Some("PC\\omar".into()),
                schtasks: &mut fake,
                out: &mut out_fn,
                err: &mut err_fn,
            },
        );
        assert!(ok);
        assert!(!t.base.join("phantombot-launch-omar.vbs").exists());
        assert!(!t.base.join("windows-logon-omar.json").exists());
        assert_eq!(fake.calls.len(), 9);
    }

    #[test]
    fn ensure_tasks_current_reimports_stale_and_keeps_current_tasks() {
        let t = temp_base();
        std::fs::write(t.base.join("phantombot-launch-omar.vbs"), LAUNCHER_VBS).unwrap();
        let mut fake = FakeSchtasks::new();
        let names = task_names("omar");
        // main: current XML → skipped
        fake.query_xml.insert(
            names.main.clone(),
            "<Arguments>\"c:\\bin\\phantombot.exe\" run</Arguments>".to_string(),
        );
        // heartbeat/tick: missing → reimport
        for _ in 0..2 {
            fake.push(SchtasksResult::fail(1, "not found"));
            fake.push(SchtasksResult::ok("")); // create
        }
        // retired nightly: absent
        fake.push(SchtasksResult::fail(1, "not found"));
        let r = ensure_tasks_current_in(
            &t.base,
            &t.home,
            EnsureTasksCurrentOptions {
                bin_path: "C:\\bin\\phantombot.exe".into(),
                persona: Some("omar".into()),
                sid: Some("S-1".into()),
                xml_dir: Some(t.base.join("xml")),
                force: false,
                logon: Some(TaskLogonWithPassword {
                    logon: TaskLogon::default(),
                    password: None,
                }),
                schtasks: &mut fake,
                patch_action: None,
                account_name: Some("PC\\omar".into()),
            },
        );
        assert_eq!(r.rewrote, vec![names.heartbeat.clone(), names.tick.clone()]);
        assert!(r.failed.is_empty());
        // The current main task was not re-imported.
        assert!(!fake
            .calls
            .iter()
            .any(|c| c[0] == "/Create" && c[2] == names.main));
    }

    #[test]
    fn ensure_tasks_current_reimports_when_the_launcher_is_missing() {
        let t = temp_base();
        let mut fake = FakeSchtasks::new();
        let names = task_names("omar");
        for n in names.all.iter() {
            fake.query_xml.insert(
                n.clone(),
                "<Arguments>c:\\bin\\phantombot.exe run</Arguments>".into(),
            );
        }
        for _ in 0..3 {
            fake.push(SchtasksResult::ok("")); // create
        }
        fake.push(SchtasksResult::fail(1, "not found")); // nightly
        let r = ensure_tasks_current_in(
            &t.base,
            &t.home,
            EnsureTasksCurrentOptions {
                bin_path: "C:\\bin\\phantombot.exe".into(),
                persona: Some("omar".into()),
                sid: Some("S-1".into()),
                xml_dir: Some(t.base.join("xml")),
                force: false,
                logon: Some(TaskLogonWithPassword {
                    logon: TaskLogon::default(),
                    password: None,
                }),
                schtasks: &mut fake,
                patch_action: None,
                account_name: Some("PC\\omar".into()),
            },
        );
        assert_eq!(r.rewrote.len(), 3);
        assert!(t.base.join("phantombot-launch-omar.vbs").exists());
    }

    struct FakePatchAction {
        result_ok: bool,
        patched: Vec<(String, String)>,
    }
    impl PatchAction for FakePatchAction {
        fn patch(&mut self, task_name: &str, new_arguments: &str) -> PatchActionOutcome {
            self.patched
                .push((task_name.to_string(), new_arguments.to_string()));
            PatchActionOutcome {
                ok: self.result_ok,
                stderr: if self.result_ok {
                    None
                } else {
                    Some("patch failed".into())
                },
            }
        }
    }

    #[test]
    fn password_mode_heal_patches_actions_without_a_password() {
        let t = temp_base();
        std::fs::write(t.base.join("phantombot-launch-omar.vbs"), LAUNCHER_VBS).unwrap();
        let names = task_names("omar");
        let mut fake = FakeSchtasks::new();
        // main: registered but stale XML; login fallback: its own interactive spec.
        fake.query_xml.insert(
            names.main.clone(),
            "<Arguments>\"C:\\old\\phantombot.exe\" run</Arguments>".into(),
        );
        for n in [&names.heartbeat, &names.tick] {
            fake.query_xml.insert(
                n.clone(),
                "<Arguments>C:\\bin\\phantombot.exe run</Arguments>".into(),
            );
        }
        // login fallback query → missing, so force a patch? It is interactive,
        // so it would reimport. Keep it registered+current instead.
        fake.query_xml.insert(
            names.login.clone(),
            "<Arguments>C:\\bin\\phantombot.exe run</Arguments>".into(),
        );
        fake.push(SchtasksResult::fail(1, "not found")); // nightly
        let mut patch = FakePatchAction {
            result_ok: true,
            patched: Vec::new(),
        };
        let r = ensure_tasks_current_in(
            &t.base,
            &t.home,
            EnsureTasksCurrentOptions {
                bin_path: "C:\\bin\\phantombot.exe".into(),
                persona: Some("omar".into()),
                sid: Some("S-1".into()),
                xml_dir: Some(t.base.join("xml")),
                force: false,
                logon: Some(TaskLogonWithPassword {
                    logon: TaskLogon {
                        mode: TaskLogonMode::Password,
                        username: Some("PC\\omar".into()),
                    },
                    password: None,
                }),
                schtasks: &mut fake,
                patch_action: Some(&mut patch),
                account_name: Some("PC\\omar".into()),
            },
        );
        // The stale password-mode main task is patched, not re-imported.
        assert_eq!(r.rewrote, vec![names.main.clone()]);
        assert_eq!(patch.patched.len(), 1);
        assert_eq!(patch.patched[0].0, names.main);
        assert!(patch.patched[0].1.contains("//B"));
        assert!(!fake.calls.iter().any(|c| c[0] == "/Create"));
    }

    #[test]
    fn personas_with_tasks_reads_the_logon_markers_and_launch_scripts() {
        let t = temp_base();
        write_task_logon_in(&t.base, "omar", &TaskLogon::default(), BOOT_SCHEMA_VERSION).unwrap();
        std::fs::write(t.base.join("phantombot-launch-kai.vbs"), LAUNCHER_VBS).unwrap();
        // The legacy shared marker names no persona.
        std::fs::write(t.base.join("windows-logon.json"), "{}").unwrap();
        std::fs::write(t.base.join("unrelated.txt"), "x").unwrap();
        assert_eq!(
            personas_with_tasks_in(&t.base),
            vec!["kai".to_string(), "omar".to_string()]
        );
        assert!(personas_with_tasks_in(&t.home).is_empty());
    }

    #[test]
    fn move_tasks_to_bin_points_all_four_tasks_of_a_password_persona_at_the_install() {
        // Item 15 point 4: a tick fires first after the update, no `run` yet.
        // The tasks were registered with the old program path; after the
        // first run they must all name the installed binary.
        let t = temp_base();
        let old_bin = "C:\\Programs\\phantombot\\phantombot.exe";
        let new_bin = "C:\\Phantomyard Desktop\\phantomyard-ai.exe";
        let logon = TaskLogon {
            mode: TaskLogonMode::Password,
            username: Some("PC\\omar".into()),
        };
        write_task_logon_in(&t.base, "omar", &logon, BOOT_SCHEMA_VERSION).unwrap();
        let names = task_names("omar");
        let mut fake = FakeSchtasks::new();
        for n in [&names.main, &names.heartbeat, &names.tick, &names.login] {
            fake.query_xml.insert(
                n.clone(),
                format!("<Arguments>\"{old_bin}\" run --if-not-running</Arguments>"),
            );
        }
        fake.push(SchtasksResult::ok("")); // the interactive login fallback re-import
        let mut patch = FakePatchAction {
            result_ok: true,
            patched: Vec::new(),
        };
        let failed = move_tasks_to_bin_in(
            &t.base,
            &t.home,
            &["omar".to_string()],
            new_bin,
            Some("S-1"),
            Some(t.base.join("xml")),
            Some(&mut patch),
            &mut fake,
        );
        assert!(failed.is_empty(), "{failed:?}");
        // The three password-mode tasks are patched to name the install (their
        // saved credentials are not available here, so they are not re-imported).
        assert_eq!(patch.patched.len(), 3);
        for (name, args) in &patch.patched {
            assert!(args.contains(new_bin), "{name}: {args}");
            assert!(!args.contains(old_bin), "{name}: {args}");
        }
        for n in [&names.main, &names.heartbeat, &names.tick] {
            assert!(
                patch.patched.iter().any(|(name, _)| name == n),
                "{n} not patched: {:?}",
                patch.patched
            );
        }
        // The login fallback is interactive: re-imported for the install.
        let login_created = fake
            .calls
            .iter()
            .any(|c| c[0] == "/Create" && c[2] == names.login);
        assert!(login_created);
    }

    #[test]
    fn move_tasks_to_bin_registers_nothing_for_a_persona_without_tasks() {
        let t = temp_base();
        let mut fake = FakeSchtasks::new();
        let failed = move_tasks_to_bin_in(
            &t.base,
            &t.home,
            &["phantom".to_string()],
            "C:\\Phantomyard Desktop\\phantomyard-ai.exe",
            Some("S-1"),
            Some(t.base.join("xml")),
            None,
            &mut fake,
        );
        assert!(failed.is_empty(), "{failed:?}");
        assert!(
            !fake.calls.iter().any(|c| c[0] == "/Create"),
            "{:?}",
            fake.calls
        );
    }

    #[test]
    fn a_password_task_that_cannot_be_patched_is_reported_failed() {
        let t = temp_base();
        let old_bin = "C:\\Programs\\phantombot\\phantombot.exe";
        let new_bin = "C:\\Phantomyard Desktop\\phantomyard-ai.exe";
        let logon = TaskLogon {
            mode: TaskLogonMode::Password,
            username: Some("PC\\omar".into()),
        };
        write_task_logon_in(&t.base, "omar", &logon, BOOT_SCHEMA_VERSION).unwrap();
        let names = task_names("omar");
        let mut fake = FakeSchtasks::new();
        for n in [&names.main, &names.heartbeat, &names.tick, &names.login] {
            fake.query_xml.insert(
                n.clone(),
                format!("<Arguments>\"{old_bin}\" run --if-not-running</Arguments>"),
            );
        }
        fake.push(SchtasksResult::ok(""));
        let mut patch = FakePatchAction {
            result_ok: false,
            patched: Vec::new(),
        };
        let failed = move_tasks_to_bin_in(
            &t.base,
            &t.home,
            &["omar".to_string()],
            new_bin,
            Some("S-1"),
            Some(t.base.join("xml")),
            Some(&mut patch),
            &mut fake,
        );
        assert_eq!(failed.len(), 3, "{failed:?}");
        assert!(failed.contains(&names.main));
        assert!(failed.contains(&names.heartbeat));
        assert!(failed.contains(&names.tick));
    }

    #[test]
    fn password_mode_missing_task_is_reported_failed_without_a_password() {
        let t = temp_base();
        let mut fake = FakeSchtasks::new();
        for _ in 0..5 {
            fake.push(SchtasksResult::fail(1, "missing"));
        }
        let mut patch = FakePatchAction {
            result_ok: true,
            patched: Vec::new(),
        };
        let r = ensure_tasks_current_in(
            &t.base,
            &t.home,
            EnsureTasksCurrentOptions {
                bin_path: "C:\\bin\\phantombot.exe".into(),
                persona: Some("omar".into()),
                sid: Some("S-1".into()),
                xml_dir: Some(t.base.join("xml")),
                force: false,
                logon: Some(TaskLogonWithPassword {
                    logon: TaskLogon {
                        mode: TaskLogonMode::Password,
                        username: Some("PC\\omar".into()),
                    },
                    password: None,
                }),
                schtasks: &mut fake,
                patch_action: Some(&mut patch),
                account_name: Some("PC\\omar".into()),
            },
        );
        assert!(r.rewrote.is_empty());
        assert!(r.failed.contains(&task_names("omar").main));
        assert!(patch.patched.is_empty());
    }

    #[test]
    fn migrate_skips_when_tasks_are_not_installed() {
        let t = temp_base();
        let mut fake = FakeSchtasks::new();
        fake.push(SchtasksResult::fail(1, "not found"));
        let out = sip();
        let err = sip();
        let mut out_fn = |s: &str| out.borrow_mut().push_str(s);
        let mut err_fn = |s: &str| err.borrow_mut().push_str(s);
        let r = migrate_boot_schema_if_needed_in(
            &t.base,
            &t.home,
            MigrateBootSchemaOptions {
                bin_path: "C:\\bin\\phantombot.exe".into(),
                persona: Some("omar".into()),
                sid: Some("S-1".into()),
                xml_dir: Some(t.base.join("xml")),
                schtasks: &mut fake,
                out: &mut out_fn,
                err: &mut err_fn,
                read_windows_password: None,
            },
        );
        assert!(!r.migrated);
        assert_eq!(r.reason, MigrateReason::NotInstalled);
    }

    #[test]
    fn migrate_reports_current_when_the_schema_matches() {
        let t = temp_base();
        write_task_logon_in(&t.base, "omar", &TaskLogon::default(), BOOT_SCHEMA_VERSION).unwrap();
        let mut fake = FakeSchtasks::new();
        fake.push(SchtasksResult::ok("<Task/>"));
        let out = sip();
        let err = sip();
        let mut out_fn = |s: &str| out.borrow_mut().push_str(s);
        let mut err_fn = |s: &str| err.borrow_mut().push_str(s);
        let r = migrate_boot_schema_if_needed_in(
            &t.base,
            &t.home,
            MigrateBootSchemaOptions {
                bin_path: "C:\\bin\\phantombot.exe".into(),
                persona: Some("omar".into()),
                sid: Some("S-1".into()),
                xml_dir: Some(t.base.join("xml")),
                schtasks: &mut fake,
                out: &mut out_fn,
                err: &mut err_fn,
                read_windows_password: None,
            },
        );
        assert!(!r.migrated);
        assert_eq!(r.reason, MigrateReason::Current);
    }

    #[test]
    fn migrate_requires_the_saved_password_for_a_password_install() {
        let t = temp_base();
        let logon = TaskLogon {
            mode: TaskLogonMode::Password,
            username: Some("PC\\omar".into()),
        };
        write_task_logon_in(&t.base, "omar", &logon, 0).unwrap();
        let mut fake = FakeSchtasks::new();
        fake.push(SchtasksResult::ok("<Task/>"));
        let out = sip();
        let err = sip();
        let mut out_fn = |s: &str| out.borrow_mut().push_str(s);
        let mut err_fn = |s: &str| err.borrow_mut().push_str(s);
        let r = migrate_boot_schema_if_needed_in(
            &t.base,
            &t.home,
            MigrateBootSchemaOptions {
                bin_path: "C:\\bin\\phantombot.exe".into(),
                persona: Some("omar".into()),
                sid: Some("S-1".into()),
                xml_dir: Some(t.base.join("xml")),
                schtasks: &mut fake,
                out: &mut out_fn,
                err: &mut err_fn,
                read_windows_password: None,
            },
        );
        assert!(!r.migrated);
        assert_eq!(r.reason, MigrateReason::PasswordUnavailable);
    }

    #[test]
    fn migrate_reinstalls_when_the_schema_is_stale() {
        let t = temp_base();
        write_task_logon_in(&t.base, "omar", &TaskLogon::default(), 0).unwrap();
        let mut fake = FakeSchtasks::new();
        fake.push(SchtasksResult::ok("<Task/>")); // main query for migration
                                                  // ensure_tasks_current inside install: 3 specs → query missing + create
        for _ in 0..3 {
            fake.push(SchtasksResult::fail(1, "not found"));
            fake.push(SchtasksResult::ok(""));
        }
        fake.push(SchtasksResult::ok("")); // /Run
        fake.push(SchtasksResult::fail(1, "missing")); // nightly
        let out = sip();
        let err = sip();
        let mut out_fn = |s: &str| out.borrow_mut().push_str(s);
        let mut err_fn = |s: &str| err.borrow_mut().push_str(s);
        let r = migrate_boot_schema_if_needed_in(
            &t.base,
            &t.home,
            MigrateBootSchemaOptions {
                bin_path: "C:\\bin\\phantombot.exe".into(),
                persona: Some("omar".into()),
                sid: Some("S-1".into()),
                xml_dir: Some(t.base.join("xml")),
                schtasks: &mut fake,
                out: &mut out_fn,
                err: &mut err_fn,
                read_windows_password: None,
            },
        );
        assert!(r.migrated);
        assert_eq!(r.reason, MigrateReason::Migrated);
        assert_eq!(r.from, Some(0));
        assert_eq!(r.to, Some(BOOT_SCHEMA_VERSION));
        assert_eq!(
            read_task_logon_record_in(&t.base, "omar").schema_version,
            BOOT_SCHEMA_VERSION
        );
    }

    struct FakeSpawn {
        argv: Vec<String>,
    }
    impl RelaunchSpawn for FakeSpawn {
        fn spawn(&mut self, argv: &[String]) -> ServiceControlResult {
            self.argv = argv.to_vec();
            ServiceControlResult {
                ok: true,
                stderr: None,
            }
        }
    }

    #[test]
    fn relaunch_watcher_waits_for_our_pid_and_launches_the_swapped_binary() {
        let t = temp_base();
        let mut spawn = FakeSpawn { argv: vec![] };
        let r = schedule_windows_relaunch_in(
            &t.base,
            ScheduleWindowsRelaunchOpts {
                self_pid: Some(4242),
                grace_seconds: Some(30),
                bin_path: Some("C:\\bin\\phantombot.exe".into()),
                persona: Some("omar".into()),
                spawn_impl: Some(&mut spawn),
            },
        );
        assert!(r.ok);
        assert_eq!(spawn.argv[0], "powershell");
        let detach = spawn.argv.last().unwrap();
        assert!(detach.contains("Start-Process powershell"));
        assert!(detach.contains("-EncodedCommand"));
        // Decode the base64 UTF-16LE watcher to confirm its contents.
        let encoded = detach
            .split("'-EncodedCommand','")
            .nth(1)
            .unwrap()
            .split('\'')
            .next()
            .unwrap();
        let bytes = base64_decode(encoded);
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let watcher = String::from_utf16(&units).unwrap();
        assert!(watcher.contains("Wait-Process -Id 4242 -Timeout 30"));
        assert!(watcher.contains("Start-Process -FilePath 'C:\\bin\\phantombot.exe'"));
        assert!(watcher.contains("phantombot.exe") || watcher.contains("phantombot-log"));
    }

    #[test]
    fn relaunch_in_password_mode_uses_schtasks_run() {
        let t = temp_base();
        let logon = TaskLogon {
            mode: TaskLogonMode::Password,
            username: Some("PC\\omar".into()),
        };
        write_task_logon_in(&t.base, "omar", &logon, 1).unwrap();
        let mut spawn = FakeSpawn { argv: vec![] };
        schedule_windows_relaunch_in(
            &t.base,
            ScheduleWindowsRelaunchOpts {
                self_pid: Some(7),
                grace_seconds: None,
                bin_path: None,
                persona: Some("omar".into()),
                spawn_impl: Some(&mut spawn),
            },
        );
        let detach = spawn.argv.last().unwrap().clone();
        let encoded = detach
            .split("'-EncodedCommand','")
            .nth(1)
            .unwrap()
            .split('\'')
            .next()
            .unwrap();
        let bytes = base64_decode(encoded);
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let watcher = String::from_utf16(&units).unwrap();
        assert!(watcher.contains("Wait-Process -Id 7 -Timeout 30"));
        assert!(watcher.contains("schtasks /Run /TN \"\\Phantombot\\phantombot-omar\""));
    }

    fn base64_decode(s: &str) -> Vec<u8> {
        let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let idx = |c: u8| alphabet.iter().position(|&a| a == c).map(|i| i as u32);
        let bytes: Vec<u8> = s.bytes().filter(|b| *b != b'=').collect();
        let mut out = Vec::new();
        let mut buf: u32 = 0;
        let mut bits = 0;
        for b in bytes {
            let Some(v) = idx(b) else { continue };
            buf = (buf << 6) | v;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push(((buf >> bits) & 0xff) as u8);
            }
        }
        out
    }

    #[test]
    fn logs_hint_points_at_the_always_on_task_log() {
        let hint = task_scheduler_logs_hint();
        assert!(hint.ends_with("phantombot.out.log"));
    }

    #[test]
    fn service_control_active_is_true_when_the_task_exists() {
        struct FakeRunner {
            result: SchtasksResult,
        }
        impl SchtasksRunner for FakeRunner {
            fn run(&mut self, _args: &[&str]) -> SchtasksResult {
                self.result.clone()
            }
        }
        struct NoProcs;
        impl ProcessManager for NoProcs {
            fn list_all(&mut self) -> Result<Vec<RunningProcess>, String> {
                Ok(vec![])
            }
            fn kill(&mut self, _pid: u32) {}
        }
        let mut ctl = DefaultTaskSchedulerServiceControl {
            runner: Box::new(FakeRunner {
                result: SchtasksResult::ok(""),
            }),
            process_manager: Box::new(NoProcs),
            self_pid: 1,
            wait_deps: WaitDeps::default(),
            persona: Some("omar".into()),
            real_runner: false,
        };
        assert!(ctl.is_active());
        let mut ctl = DefaultTaskSchedulerServiceControl {
            runner: Box::new(FakeRunner {
                result: SchtasksResult::fail(1, "no task"),
            }),
            process_manager: Box::new(NoProcs),
            self_pid: 1,
            wait_deps: WaitDeps::default(),
            persona: Some("omar".into()),
            real_runner: false,
        };
        assert!(!ctl.is_active());
    }

    struct FakeCimRunner {
        run_result: Result<(i32, String), String>,
        calls: Vec<(String, Vec<String>)>,
        quiet: Vec<(String, Vec<String>)>,
    }

    impl FakeCimRunner {
        fn ok(stdout: &str) -> Self {
            FakeCimRunner {
                run_result: Ok((0, stdout.to_string())),
                calls: Vec::new(),
                quiet: Vec::new(),
            }
        }
    }

    impl ProcessCommandRunner for FakeCimRunner {
        fn run(&mut self, program: &str, args: &[String]) -> Result<(i32, String), String> {
            self.calls.push((program.to_string(), args.to_vec()));
            self.run_result.clone()
        }
        fn spawn_quiet(&mut self, program: &str, args: &[String]) {
            self.quiet.push((program.to_string(), args.to_vec()));
        }
    }

    #[test]
    fn cim_manager_parses_a_single_object_and_maps_fields() {
        // ConvertTo-Json emits a bare object (not an array) for one row.
        let json = r#"{"ProcessId":4242,"ParentProcessId":4,"Name":"phantombot.exe","CommandLine":"C:\\Program Files\\phantombot.exe run","Created":"2026-12-22T01:02:03.456Z"}"#;
        let procs = parse_cim_processes(json).unwrap();
        assert_eq!(procs.len(), 1);
        let p = &procs[0];
        assert_eq!(p.pid, 4242);
        assert_eq!(p.parent_pid, Some(4));
        assert_eq!(p.name.as_deref(), Some("phantombot.exe"));
        assert_eq!(p.command_line, "C:\\Program Files\\phantombot.exe run");
        assert_eq!(
            p.created_ms,
            crate::js::parse_iso("2026-12-22T01:02:03.456Z").map(|c| c as i64)
        );
    }

    #[test]
    fn cim_manager_skips_rows_without_a_positive_pid_and_nulls() {
        let json = r#"[{"ProcessId":null,"Name":"x"},{"ProcessId":0},{"ProcessId":"77","ParentProcessId":null,"Name":null,"CommandLine":null,"Created":null}]"#;
        let procs = parse_cim_processes(json).unwrap();
        assert_eq!(procs.len(), 1);
        assert_eq!(procs[0].pid, 77);
        // TS: `Number(null)` is 0 and passes Number.isFinite, so a null
        // ParentProcessId maps to 0 (an absent key stays None).
        assert_eq!(procs[0].parent_pid, Some(0));
        assert_eq!(procs[0].name.as_deref(), Some(""));
        assert_eq!(procs[0].command_line, "");
        assert_eq!(procs[0].created_ms, None);
    }

    #[test]
    fn cim_manager_fails_closed_on_empty_or_malformed_output() {
        assert_eq!(
            parse_cim_processes("  \n").unwrap_err(),
            "powershell produced no output"
        );
        assert!(parse_cim_processes("not json")
            .unwrap_err()
            .starts_with("malformed JSON:"));
    }

    #[test]
    fn cim_manager_maps_spawn_and_exit_failures_to_errors() {
        let mut pm = WindowsProcessManager::new(FakeCimRunner {
            run_result: Err("ENOENT".to_string()),
            calls: Vec::new(),
            quiet: Vec::new(),
        });
        assert_eq!(
            pm.list_all().unwrap_err(),
            "could not spawn powershell: ENOENT"
        );

        let mut pm = WindowsProcessManager::new(FakeCimRunner {
            run_result: Ok((3, String::new())),
            calls: Vec::new(),
            quiet: Vec::new(),
        });
        assert_eq!(pm.list_all().unwrap_err(), "powershell exited 3");
    }

    #[test]
    fn cim_manager_queries_cim_and_kills_with_plain_taskkill() {
        let mut pm = WindowsProcessManager::new(FakeCimRunner::ok("[]"));
        assert!(pm.list_all().unwrap().is_empty());
        assert_eq!(pm.runner.calls.len(), 1);
        let (program, args) = &pm.runner.calls[0];
        assert_eq!(program, "powershell");
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        assert_eq!(
            arg_refs,
            vec![
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                CIM_PROCESS_SCRIPT
            ]
        );
        assert!(CIM_PROCESS_SCRIPT.starts_with("Get-CimInstance Win32_Process"));

        pm.kill(4242);
        assert_eq!(
            pm.runner.quiet,
            vec![(
                "taskkill".to_string(),
                vec!["/F".to_string(), "/PID".to_string(), "4242".to_string()]
            )]
        );
    }

    struct EchoRunner;
    impl SchtasksRunner for EchoRunner {
        fn run(&mut self, _args: &[&str]) -> SchtasksResult {
            SchtasksResult::ok("")
        }
    }

    #[test]
    fn cim_manager_satisfies_the_service_control_process_manager_field() {
        // The production manager must fit DefaultTaskSchedulerServiceControl's
        // `Box<dyn ProcessManager>` field (the gap Robbie flagged).
        let ctl = DefaultTaskSchedulerServiceControl {
            runner: Box::new(EchoRunner),
            process_manager: Box::new(WindowsProcessManager::default()),
            self_pid: 1,
            wait_deps: WaitDeps::default(),
            persona: Some("omar".into()),
            real_runner: false,
        };
        assert_eq!(ctl.persona.as_deref(), Some("omar"));
    }

    // Keep Rc available if a test needs shared capture later.
    #[allow(dead_code)]
    fn _rc_type_hint() -> Option<Rc<()>> {
        None
    }
}

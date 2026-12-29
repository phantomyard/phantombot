//! Scan (`app/host/desktop/localPersonas/scan.ts`): finds the phantombot
//! personas installed on this PC and adds the principal's npub to one's
//! allowlist, through the installed phantombot's own non-interactive CLI
//! (phantombot >= 1.1.475):
//!
//! ```text
//! phantombot phantomchat --list --json
//! phantombot phantomchat --persona <p> --allow <npub> --json
//! phantombot restart              (the daemon reads the list on start)
//! phantombot __phantom_settings   (a phantom's models, >= 1.1.570)
//! ```
//!
//! The app never opens a persona directory itself, so the nsec stays where
//! phantombot keeps it. This is a different phantombot from the bundled engine
//! (that one lives under the app's data dir and has its own personas).

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, LazyLock},
    time::Duration,
};

use futures_util::{future::BoxFuture, FutureExt};
use regex::Regex;
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

use super::{call_result_value, CallError};
use crate::js;

const RUN_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_OUTPUT_BYTES: u64 = 1024 * 1024;

/// The first phantombot with `phantomchat --list/--allow --json` (#760).
pub const MIN_PHANTOMBOT: [u64; 3] = [1, 1, 475];

/// The first phantombot with `__phantom_settings`.
pub const MIN_SETTINGS: [u64; 3] = [1, 1, 570];

static PERSONA: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$").unwrap());
static NPUB: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^npub1[02-9ac-hj-np-z]{58}$").unwrap());
static VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([0-9]+)\.([0-9]+)\.([0-9]+)").unwrap());

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Runs `binary args` to the end.
///
/// What it is given on stdin may hold a key, which an argument never does.
pub type Runner =
    Arc<dyn Fn(&Path, &[&str], Option<String>) -> BoxFuture<'static, RunOutput> + Send + Sync>;

type ScanResult = Result<Value, CallError>;

/// Where the phantombot installers put the binary, then PATH.
pub fn phantombot_candidates(
    env: &dyn Fn(&str) -> Option<String>,
    windows: bool,
    home: &Path,
) -> Vec<PathBuf> {
    let exe = if windows {
        "phantombot.exe"
    } else {
        "phantombot"
    };
    let set = |name: &str| env(name).filter(|value| !value.is_empty());
    let mut out: Vec<PathBuf> = Vec::new();
    if let Some(dir) = set("PHANTOMBOT_INSTALL_DIR") {
        out.push(Path::new(&dir).join(exe));
    }
    if windows {
        if let Some(dir) = set("LOCALAPPDATA") {
            out.push(
                Path::new(&dir)
                    .join("Programs")
                    .join("phantombot")
                    .join(exe),
            );
        }
    } else {
        // A GUI launch often has no ~/.local/bin on PATH.
        out.push(home.join(".local").join("bin").join(exe));
        out.push("/usr/local/bin/phantombot".into());
        out.push("/opt/homebrew/bin/phantombot".into());
    }
    let path = env("PATH").or_else(|| env("Path")).unwrap_or_default();
    let delimiter = if windows { ';' } else { ':' };
    for dir in path.split(delimiter).filter(|dir| !dir.is_empty()) {
        out.push(Path::new(dir).join(exe));
    }
    let mut seen = std::collections::HashSet::new();
    out.retain(|path| seen.insert(path.clone()));
    out
}

/// The phantombot installed on this PC, if any.
pub fn installed_phantombot() -> Option<PathBuf> {
    phantombot_candidates(
        &|name| std::env::var(name).ok(),
        cfg!(windows),
        &crate::paths::home(),
    )
    .into_iter()
    .find(|path| path.exists())
}

/// The real [`Runner`]: 60 seconds and 1 MiB per stream, then the command
/// counts as failed.
pub fn default_runner() -> Runner {
    Arc::new(|binary, args, input| {
        let mut command = tokio::process::Command::new(binary);
        command
            .args(args)
            .stdin(match input {
                Some(_) => Stdio::piped(),
                None => Stdio::null(),
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        run(command, input, RUN_TIMEOUT).boxed()
    })
}

async fn run(
    mut command: tokio::process::Command,
    input: Option<String>,
    limit: Duration,
) -> RunOutput {
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return RunOutput {
                code: 1,
                stderr: error.to_string(),
                ..RunOutput::default()
            }
        }
    };
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let (out, err) = (child.stdout.take(), child.stderr.take());
    let stdin = child.stdin.take();
    let give = async {
        if let (Some(mut stdin), Some(input)) = (stdin, input) {
            // A command that does not read it says why itself.
            let _ = stdin.write_all(input.as_bytes()).await;
        }
    };
    let finished = tokio::time::timeout(limit, async {
        let (out_fits, err_fits, ()) =
            tokio::join!(read_all(out, &mut stdout), read_all(err, &mut stderr), give);
        let status = child.wait().await;
        (out_fits && err_fits)
            .then(|| status.ok()?.code())
            .flatten()
    })
    .await;
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    RunOutput {
        code: finished.ok().flatten().unwrap_or(1),
        stdout: text(&stdout),
        stderr: text(&stderr),
    }
}

/// Whether the whole stream fitted. The pipe closes on return, so a command
/// that writes past the limit ends instead of blocking.
async fn read_all(stream: Option<impl AsyncRead + Unpin>, into: &mut Vec<u8>) -> bool {
    let Some(stream) = stream else {
        return true;
    };
    let mut limited = stream.take(MAX_OUTPUT_BYTES + 1);
    let _ = limited.read_to_end(into).await;
    into.len() as u64 <= MAX_OUTPUT_BYTES
}

fn failed(message: impl Into<String>) -> CallError {
    CallError::new("failed", message)
}

fn installed(binary: Option<&Path>) -> Result<&Path, CallError> {
    binary.ok_or_else(|| CallError::new("not_installed", "phantombot is not installed on this PC"))
}

/// The last three lines of what a command said, or `or` when it said nothing.
fn tail(text: &str, or: &str) -> String {
    let lines: Vec<&str> = js::trim(text).split('\n').collect();
    let last = lines[lines.len().saturating_sub(3)..].join("\n");
    if last.is_empty() {
        return or.to_owned();
    }
    last.chars().take(400).collect()
}

/// The JSON on a command's last line.
fn last_line(stdout: &str) -> Option<Value> {
    serde_json::from_str(js::trim(stdout).rsplit('\n').next()?).ok()
}

pub fn parse_version(text: &str) -> Option<[u64; 3]> {
    let found = VERSION.captures(text)?;
    let part = |i: usize| found[i].parse().ok();
    Some([part(1)?, part(2)?, part(3)?])
}

fn dotted(version: [u64; 3]) -> String {
    version.map(|part| part.to_string()).join(".")
}

/// An older phantombot ignores the flags it does not know and would run its
/// interactive setup instead, so the version is checked before anything else.
async fn check_version(
    binary: &Path,
    run: &Runner,
    least: [u64; 3],
    what: &str,
) -> Result<(), CallError> {
    let res = run(binary, &["--version"], None).await;
    let version = parse_version(&res.stdout)
        .filter(|_| res.code == 0)
        .ok_or_else(|| failed(tail(&res.stderr, "phantombot did not report its version")))?;
    if version < least {
        return Err(CallError::new(
            "outdated",
            format!(
                "Update phantombot to {} or later to {what} (this PC has {})",
                dotted(least),
                dotted(version)
            ),
        ));
    }
    Ok(())
}

async fn list(binary: Option<&Path>, own_npub: &str, run: &Runner) -> ScanResult {
    let binary = installed(binary)?;
    check_version(binary, run, MIN_PHANTOMBOT, "use Scan").await?;
    let res = run(binary, &["phantomchat", "--list", "--json"], None).await;
    let rows = last_line(&res.stdout).filter(|_| res.code == 0);
    let Some(Value::Array(rows)) = rows else {
        return Err(failed(tail(
            &res.stderr,
            "phantombot did not list its personas",
        )));
    };
    Ok(rows
        .iter()
        .filter_map(|row| {
            let persona = row["persona"].as_str().filter(|p| PERSONA.is_match(p))?;
            let allowed = row["allowedNpubs"].as_array();
            Some(json!({
                "persona": persona,
                "npub": row["npub"].as_str().filter(|npub| NPUB.is_match(npub)),
                "phantomchat": row["phantomchat"] == true,
                "allowed": allowed.is_some_and(|npubs| npubs.iter().any(|npub| npub == own_npub)),
            }))
        })
        .collect())
}

/// `{ok, value: [{persona, npub, phantomchat, allowed}]}`.
pub async fn list_local_personas(binary: Option<&Path>, own_npub: &str, run: &Runner) -> Value {
    call_result_value(list(binary, own_npub, run).await)
}

/// Allows `own_npub` on `persona`, then restarts the installed phantombot so
/// the running daemon answers it. Returns the persona's npub (minted by
/// phantombot when the persona had none) for the new contact.
pub async fn allow_on_local_persona(
    binary: Option<&Path>,
    persona: &str,
    own_npub: &str,
    run: &Runner,
) -> Value {
    call_result_value(allow(binary, persona, own_npub, run).await)
}

async fn allow(binary: Option<&Path>, persona: &str, own_npub: &str, run: &Runner) -> ScanResult {
    let binary = installed(binary)?;
    if !PERSONA.is_match(persona) {
        return Err(failed("not a persona name"));
    }
    if !NPUB.is_match(own_npub) {
        return Err(failed("not an npub"));
    }
    check_version(binary, run, MIN_PHANTOMBOT, "use Scan").await?;
    let args = [
        "phantomchat",
        "--persona",
        persona,
        "--allow",
        own_npub,
        "--json",
    ];
    let res = run(binary, &args, None).await;
    if res.code != 0 {
        let exited = format!("phantombot exited {}", res.code);
        return Err(failed(tail(&res.stderr, &exited)));
    }
    let added = !last_line(&res.stdout).is_some_and(|reply| reply["added"] == false);
    // The allow reply carries OUR npub; the persona's comes from a fresh list.
    let listed = list(Some(binary), own_npub, run).await.unwrap_or_default();
    let npub = listed
        .as_array()
        .into_iter()
        .flatten()
        .find(|row| row["persona"] == persona)
        .and_then(|row| row["npub"].as_str())
        .ok_or_else(|| failed("phantombot did not report the persona's npub"))?;
    let mut value = json!({"npub": npub, "added": added, "restarted": false});
    if added {
        restart(binary, run, &mut value).await;
    }
    Ok(value)
}

/// Runs `__phantom_settings <action> <persona>` with `input` on stdin.
/// A save restarts the installed phantombot, so its running channels answer on
/// the new models: `{restarted, restartError?}`.
pub async fn phantom_settings(
    binary: Option<&Path>,
    action: &str,
    persona: &str,
    input: Option<&Value>,
    run: &Runner,
) -> ScanResult {
    let binary = installed(binary)?;
    if !PERSONA.is_match(persona) {
        return Err(failed("not a persona name"));
    }
    check_version(binary, run, MIN_SETTINGS, "change its models here").await?;
    let args = [
        crate::engine::settings::SETTINGS_SUBCOMMAND,
        action,
        persona,
    ];
    let res = run(binary, &args, input.map(Value::to_string)).await;
    let exited = format!("phantombot exited {}", res.code);
    let answer = last_line(&res.stdout)
        .filter(|answer| res.code == 0 && answer["ok"].is_boolean())
        .ok_or_else(|| failed(tail(&res.stderr, &exited)))?;
    if answer["ok"] == false {
        let text = |key: &str| answer["error"][key].as_str().unwrap_or("failed");
        return Err(CallError::new(text("code"), text("message")));
    }
    if action != "save" {
        return Ok(answer["value"].clone());
    }
    let mut value = json!({"restarted": false});
    restart(binary, run, &mut value).await;
    Ok(value)
}

async fn restart(binary: &Path, run: &Runner, value: &mut Value) {
    let restart = run(binary, &["restart"], None).await;
    if restart.code == 0 {
        value["restarted"] = true.into();
    } else {
        let exited = format!("restart exited {}", restart.code);
        value["restartError"] = tail(&restart.stderr, &exited).into();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn me() -> String {
        format!("npub1{}", "q".repeat(58))
    }

    fn bot() -> String {
        format!("npub1{}", "p".repeat(58))
    }

    type Calls = Arc<Mutex<Vec<String>>>;

    fn fake(version: &str, overrides: &[(String, RunOutput)]) -> (Runner, Calls) {
        let calls = Calls::default();
        let (log, version, overrides) = (calls.clone(), version.to_owned(), overrides.to_vec());
        let runner: Runner = Arc::new(move |_, args, _| {
            let key = args.join(" ");
            log.lock().unwrap().push(key.clone());
            let ok = |stdout: String| RunOutput {
                stdout,
                ..RunOutput::default()
            };
            let canned = overrides.iter().find(|(name, _)| *name == key);
            let output = match (canned, key.as_str()) {
                (Some((_, output)), _) => output.clone(),
                (_, "--version") => ok(format!("{version}\n")),
                (_, "phantomchat --list --json") => ok(json!([
                    {"persona": "robbie", "npub": bot(), "phantomchat": true, "allowedNpubs": [me()]},
                    {"persona": "lena", "npub": null, "phantomchat": false, "allowedNpubs": []},
                    {"persona": "../evil", "npub": bot(), "phantomchat": true, "allowedNpubs": []},
                ])
                .to_string()),
                (_, "restart") => ok(String::new()),
                (_, key) if key.contains("--allow") => {
                    ok(json!({"persona": args[2], "npub": me(), "added": true}).to_string())
                }
                _ => RunOutput { code: 2, stderr: "unexpected".into(), ..RunOutput::default() },
            };
            std::future::ready(output).boxed()
        });
        (runner, calls)
    }

    const CURRENT: &str = "[log] 1.1.475";
    const BIN: &str = "/bin/phantombot";

    async fn listed(run: &Runner) -> Value {
        list_local_personas(Some(Path::new(BIN)), &me(), run).await
    }

    async fn allowed(persona: &str, npub: &str, run: &Runner) -> Value {
        allow_on_local_persona(Some(Path::new(BIN)), persona, npub, run).await
    }

    #[test]
    fn looks_in_the_installer_dirs_before_path() {
        let unix = |name: &str| (name == "PATH").then(|| "/usr/bin:/usr/local/bin".to_owned());
        assert_eq!(
            phantombot_candidates(&unix, false, Path::new("/home/a")),
            [
                "/home/a/.local/bin/phantombot",
                "/usr/local/bin/phantombot",
                "/opt/homebrew/bin/phantombot",
                "/usr/bin/phantombot",
            ]
            .map(PathBuf::from)
        );
        let windows = |name: &str| match name {
            "LOCALAPPDATA" => Some("C:\\L".to_owned()),
            "Path" => Some("C:\\A;C:\\B".to_owned()),
            _ => None,
        };
        let found = phantombot_candidates(&windows, true, Path::new("C:\\U"));
        assert!(found[0].to_string_lossy().contains("Programs"));
        assert_eq!(found.len(), 3);
        let chosen = |name: &str| (name == "PHANTOMBOT_INSTALL_DIR").then(|| "/opt/x".to_owned());
        assert_eq!(
            phantombot_candidates(&chosen, false, Path::new("/h"))[0],
            Path::new("/opt/x/phantombot")
        );
    }

    #[test]
    fn compares_versions() {
        assert_eq!(parse_version("[log] 1.1.473"), Some([1, 1, 473]));
        assert_eq!(parse_version("dev"), None);
        assert!([1, 1, 475] >= MIN_PHANTOMBOT);
        assert!([1, 2, 0] >= MIN_PHANTOMBOT);
        assert!([1, 1, 474] < MIN_PHANTOMBOT);
    }

    #[tokio::test]
    async fn refuses_an_older_phantombot_before_running_any_phantomchat_command() {
        let (run, calls) = fake("[log] 1.1.473", &[]);
        let res = listed(&run).await;
        assert_eq!(res["error"]["code"], "outdated");
        assert_eq!(
            res["error"]["message"],
            "Update phantombot to 1.1.475 or later to use Scan (this PC has 1.1.473)"
        );
        assert_eq!(*calls.lock().unwrap(), ["--version"]);
        let res = allowed("robbie", &me(), &run).await;
        assert_eq!(res["error"]["code"], "outdated");
        assert_eq!(*calls.lock().unwrap(), ["--version", "--version"]);
    }

    #[tokio::test]
    async fn lists_personas_marks_the_ones_already_allowing_me_drops_bad_names() {
        let (run, _) = fake(CURRENT, &[]);
        assert_eq!(
            listed(&run).await,
            json!({"ok": true, "value": [
                {"persona": "robbie", "npub": bot(), "phantomchat": true, "allowed": true},
                {"persona": "lena", "npub": null, "phantomchat": false, "allowed": false},
            ]})
        );
        let missing = list_local_personas(None, &me(), &run).await;
        assert_eq!(missing["error"]["code"], "not_installed");
    }

    #[tokio::test]
    async fn a_list_that_fails_or_is_not_json_says_why() {
        let key = "phantomchat --list --json".to_owned();
        let output = |code, stdout: &str, stderr: &str| RunOutput {
            code,
            stdout: stdout.into(),
            stderr: stderr.into(),
        };
        for (reply, message) in [
            (output(1, "[]", "a\nb\nc\nd\n"), "b\nc\nd"),
            (
                output(0, "nope", ""),
                "phantombot did not list its personas",
            ),
        ] {
            let (run, _) = fake(CURRENT, &[(key.clone(), reply)]);
            assert_eq!(
                listed(&run).await,
                json!({"ok": false, "error": {"code": "failed", "message": message}})
            );
        }
    }

    #[tokio::test]
    async fn allows_restarts_and_returns_the_persona_npub() {
        let (run, calls) = fake(CURRENT, &[]);
        assert_eq!(
            allowed("robbie", &me(), &run).await,
            json!({"ok": true, "value": {"npub": bot(), "added": true, "restarted": true}})
        );
        let calls = calls.lock().unwrap();
        let allow = format!("phantomchat --persona robbie --allow {} --json", me());
        assert!(calls.contains(&allow));
        assert_eq!(calls.last().unwrap(), "restart");
    }

    #[tokio::test]
    async fn skips_the_restart_when_already_allowed_and_reports_a_failed_restart() {
        let allow = format!("phantomchat --persona robbie --allow {} --json", me());
        let already = RunOutput {
            stdout: json!({"added": false}).to_string(),
            ..RunOutput::default()
        };
        let (run, calls) = fake(CURRENT, &[(allow, already)]);
        assert_eq!(
            allowed("robbie", &me(), &run).await,
            json!({"ok": true, "value": {"npub": bot(), "added": false, "restarted": false}})
        );
        assert!(!calls.lock().unwrap().contains(&"restart".to_owned()));

        for (stderr, says) in [
            ("no service installed", "no service installed"),
            ("", "restart exited 1"),
        ] {
            let broken = RunOutput {
                code: 1,
                stderr: stderr.into(),
                ..RunOutput::default()
            };
            let (run, _) = fake(CURRENT, &[("restart".into(), broken)]);
            assert_eq!(
                allowed("robbie", &me(), &run).await["value"],
                json!({"npub": bot(), "added": true, "restarted": false, "restartError": says})
            );
        }
    }

    #[tokio::test]
    async fn refuses_a_bad_persona_name_or_npub_without_running_phantombot() {
        let (run, calls) = fake(CURRENT, &[]);
        assert_eq!(allowed("../x", &me(), &run).await["ok"], false);
        assert_eq!(allowed("robbie", "nsec1zzz", &run).await["ok"], false);
        assert!(calls.lock().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_real_runner_reports_output_exit_code_and_a_missing_binary() {
        let run = default_runner();
        assert_eq!(
            run(
                Path::new("/bin/sh"),
                &["-c", "read x; echo $x; echo err >&2; exit 3"],
                Some("out\n".into())
            )
            .await,
            RunOutput {
                code: 3,
                stdout: "out\n".into(),
                stderr: "err\n".into()
            }
        );
        assert_eq!(
            run(Path::new("/nonexistent/phantombot"), &[], None)
                .await
                .code,
            1
        );
        let flood = "head -c 3000000 /dev/zero";
        assert_eq!(
            run(Path::new("/bin/sh"), &["-c", flood], None).await.code,
            1
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_command_past_its_time_fails_with_what_it_said_so_far() {
        let mut command = tokio::process::Command::new("/bin/sh");
        command
            .args(["-c", "echo stuck >&2; exec sleep 30"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let output = run(command, None, Duration::from_millis(500)).await;
        assert_eq!((output.code, output.stderr.as_str()), (1, "stuck\n"));
    }
}
